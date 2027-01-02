use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use ephemera_api::{
    SubscriptionError, SubscriptionStatus,
    encoding::{ArchivalProfile, EncodingEdit, EncodingStatus, RecordingEncodeState},
};
use ephemerad::{
    archive::{ArchiveWriter, FinalizeOptions, ebml::verify_mkv_file},
    recording::{
        AudioTrack, BroadcastId, Fragment, FragmentId, Interval, Journal, NextEncodeJob, Quality,
        Recording, Recovery, Source, SourceFragment, Video, finish_recording,
        inspect_encoding_recording,
    },
};
use reqwest::Client;
use serde_json::json;
use tempfile::tempdir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::oneshot,
    time::sleep,
};

use super::{
    Encoding, Policy,
    pipeline::{archive_config, profile_video_args},
};
use crate::{
    kick::{self, Broadcast, capture::Selection},
    storage::{Policy as StoragePolicy, Storage},
    subscriptions,
};

const START_UTC: i64 = 1_800_000_000_000_000;
const SEC: i64 = 1_000_000;

fn sample_video(width: u32, height: u32, fps: u32) -> Video {
    Video {
        codec: "h264".into(),
        width,
        height,
        fps_num: fps,
        fps_den: 1,
    }
}

fn sample_fragment(seq: u64, first_pts: i64, quality: Quality, needs_preroll: bool) -> Fragment {
    let source = Source::Live("b1".into());
    Fragment {
        id: FragmentId {
            source: source.clone(),
            rendition: "320x180-25-1".into(),
            discontinuity: 0,
            sequence: seq,
        },
        video: sample_video(320, 180, 25),
        audio: vec![AudioTrack {
            source,
            id: "audio-main".into(),
            language: Some("en".into()),
            role: "main".into(),
            codec: "aac".into(),
            channels: 2,
            sample_rate: 48_000,
        }],
        quality,
        needs_preroll,
        first_pts,
        first_dts: Some(first_pts),
        ticks_per_second: 90_000,
    }
}

/// Generate `count` consecutive 2-second MPEG-TS segments (B-frame H.264 + stereo AAC)
/// plus optional 1-second separate-playlist Spanish commentary segments.
fn generate_hls_fixture(
    dir: &Path,
    count: usize,
    with_separate_audio: bool,
) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let total_sec = count * 2;
    let out = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=s=160x96:r=25:d={total_sec}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=f=440:r=48000:d={total_sec},pan=stereo|c0=c0|c1=c0"),
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-metadata:s:a:0",
            "language=eng",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads",
            "1",
            "-g",
            "50",
            "-sc_threshold",
            "0",
            "-bf",
            "2",
            "-c:a",
            "aac",
            "-f",
            "segment",
            "-segment_time",
            "2",
            "-segment_format",
            "mpegts",
            dir.join("v-%d.ts").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let videos: Vec<Vec<u8>> = (0..count)
        .map(|i| fs::read(dir.join(format!("v-{i}.ts"))).unwrap())
        .collect();

    let mut sidecars = Vec::new();
    if with_separate_audio {
        let a_count = total_sec;
        let a_out = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=f=660:r=48000:d={total_sec}"),
                "-c:a",
                "aac",
                "-f",
                "segment",
                "-segment_time",
                "1",
                "-segment_format",
                "mpegts",
                dir.join("es-%d.ts").to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            a_out.status.success(),
            "{}",
            String::from_utf8_lossy(&a_out.stderr)
        );
        for i in 0..a_count {
            sidecars.push(fs::read(dir.join(format!("es-{i}.ts"))).unwrap());
        }
    }
    (videos, sidecars)
}

#[derive(Clone)]
struct LiveOrigin {
    port: u16,
    visible_segments: Arc<AtomicUsize>,
    total_segments: usize,
    offline: Arc<AtomicBool>,
    client: Client,
}

impl LiveOrigin {
    async fn start(videos: Vec<Vec<u8>>, sidecars: Vec<Vec<u8>>, initial_visible: usize) -> Self {
        let total_segments = videos.len();
        let visible_segments = Arc::new(AtomicUsize::new(initial_visible));
        let offline = Arc::new(AtomicBool::new(false));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let vis = visible_segments.clone();
        let off = offline.clone();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let videos = videos.clone();
                let sidecars = sidecars.clone();
                let count = vis.load(Ordering::SeqCst).min(videos.len());
                let is_offline = off.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(socket);
                    let mut req = String::new();
                    while !req.ends_with("\r\n\r\n") {
                        if reader.read_line(&mut req).await.unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    let raw_path = req
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/");
                    let parts: Vec<&str> = raw_path.trim_start_matches('/').split('/').collect();
                    let (status, body): (u16, Vec<u8>) = match parts.as_slice() {
                        [_, "master.m3u8"] => {
                            let mut m = String::from(
                                "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"mix\",NAME=\"main\",LANGUAGE=\"en\",DEFAULT=YES\n",
                            );
                            if !sidecars.is_empty() {
                                m.push_str(
                                    "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"mix\",NAME=\"commentary\",LANGUAGE=\"es\",DEFAULT=NO,URI=\"es.m3u8\"\n",
                                );
                            }
                            m.push_str(
                                "#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=160x96,FRAME-RATE=25,AUDIO=\"mix\"\nvideo.m3u8\n",
                            );
                            (200, m.into_bytes())
                        }
                        [_, "video.m3u8"] => {
                            let mut p = String::from(
                                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PROGRAM-DATE-TIME:2026-06-01T00:00:00Z\n",
                            );
                            for i in 0..count {
                                p.push_str(&format!("#EXTINF:2.000,\nv-{i}.ts\n"));
                            }
                            if is_offline || count == videos.len() {
                                p.push_str("#EXT-X-ENDLIST\n");
                            }
                            (200, p.into_bytes())
                        }
                        [_, "es.m3u8"] if !sidecars.is_empty() => {
                            let a_count = (count * 2).min(sidecars.len());
                            let mut p = String::from(
                                "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PROGRAM-DATE-TIME:2026-06-01T00:00:00Z\n",
                            );
                            for i in 0..a_count {
                                p.push_str(&format!("#EXTINF:1.000,\nes-{i}.ts\n"));
                            }
                            if is_offline || a_count == sidecars.len() {
                                p.push_str("#EXT-X-ENDLIST\n");
                            }
                            (200, p.into_bytes())
                        }
                        [_, seg] if seg.starts_with("v-") && seg.ends_with(".ts") => {
                            let idx: usize = seg[2..seg.len() - 3].parse().unwrap();
                            if idx < count {
                                (200, videos[idx].clone())
                            } else {
                                (404, Vec::new())
                            }
                        }
                        [_, seg] if seg.starts_with("es-") && seg.ends_with(".ts") => {
                            let idx: usize = seg[3..seg.len() - 3].parse().unwrap();
                            if idx < count * 2 && idx < sidecars.len() {
                                (200, sidecars[idx].clone())
                            } else {
                                (404, Vec::new())
                            }
                        }
                        _ => (404, Vec::new()),
                    };
                    let header = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let mut sock = reader.into_inner();
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        Self {
            port,
            visible_segments,
            total_segments,
            offline,
            client: Client::builder().no_proxy().build().unwrap(),
        }
    }
}

impl subscriptions::Feed for LiveOrigin {
    async fn discover(&self, channel: &str) -> Result<Option<Broadcast>, SubscriptionError> {
        if self.offline.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let info = json!({
            "slug": channel,
            "id": 77,
            "livestream": {
                "is_live": true,
                "vod_id": format!("bcast-{channel}"),
                "start_time": "2026-06-01 00:00:00"
            },
            "playback_url": format!("http://127.0.0.1:{}/{channel}/master.m3u8", self.port)
        });
        kick::broadcast(&info, channel).map_err(|_| SubscriptionError::Platform)
    }

    async fn check_media(&self, live: &Broadcast) -> Result<Option<Selection>, SubscriptionError> {
        if self.offline.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let _ = self.total_segments;
        live.check_media(&self.client)
            .await
            .map(Some)
            .map_err(|_| SubscriptionError::Media)
    }
}

async fn wait_until<F>(timeout_dur: Duration, desc: &str, mut cond: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout_dur;
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        sleep(Duration::from_millis(40)).await;
    }
    assert!(cond(), "timed out waiting for {desc}");
}

async fn get_json<T: serde::de::DeserializeOwned>(http: &Client, url: String) -> T {
    let bytes = http.get(url).send().await.unwrap().bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn post_json<B: serde::Serialize>(http: &Client, url: String, body: &B) -> reqwest::Response {
    http.post(url)
        .header("content-type", "application/json")
        .body(serde_json::to_vec(body).unwrap())
        .send()
        .await
        .unwrap()
}

async fn patch_json<B: serde::Serialize>(
    http: &Client,
    url: String,
    body: &B,
) -> reqwest::Response {
    http.patch(url)
        .header("content-type", "application/json")
        .body(serde_json::to_vec(body).unwrap())
        .send()
        .await
        .unwrap()
}

#[test]
fn policy_validation_and_svtav1_parallelism_flags() {
    let dir = tempdir().unwrap();
    let storage = Storage::fixture(dir.path());

    for bad in [
        Policy {
            max_workers: 0,
            ..Policy::default()
        },
        Policy {
            max_workers: 17,
            ..Policy::default()
        },
        Policy {
            target_job_seconds: 1,
            ..Policy::default()
        },
        Policy {
            target_job_seconds: 3601,
            ..Policy::default()
        },
        Policy {
            nice: -1,
            ..Policy::default()
        },
        Policy {
            nice: 20,
            ..Policy::default()
        },
        Policy {
            profiles: BTreeMap::from([("UpperCase".into(), ArchivalProfile::Fast)]),
            ..Policy::default()
        },
        Policy {
            profiles: BTreeMap::from([("../escape".into(), ArchivalProfile::Fast)]),
            ..Policy::default()
        },
    ] {
        assert!(Encoding::new(storage.clone(), bad).is_err());
    }

    let v60 = sample_video(1920, 1080, 60);
    let b1 = profile_video_args(ArchivalProfile::Balanced, &v60, 1).unwrap();
    assert!(b1.windows(2).any(|w| w == ["-g", "120"]));
    assert!(b1.windows(2).any(|w| w == ["-preset", "8"]));
    assert!(b1.windows(2).any(|w| w == ["-crf", "44"]));
    assert!(b1.windows(2).any(|w| w == ["-svtav1-params", "mbr=5000"]));

    let b3 = profile_video_args(ArchivalProfile::Balanced, &v60, 3).unwrap();
    assert!(
        b3.windows(2)
            .any(|w| w == ["-svtav1-params", "mbr=5000:lp=3"])
    );

    let f2 = profile_video_args(ArchivalProfile::Fast, &sample_video(1920, 1080, 30), 2).unwrap();
    assert!(f2.windows(2).any(|w| w == ["-g", "60"]));
    assert!(f2.windows(2).any(|w| w == ["-preset", "9"]));
    assert!(
        f2.windows(2)
            .any(|w| w == ["-svtav1-params", "mbr=5000:lp=3"])
    );

    let q1 = profile_video_args(ArchivalProfile::Quality, &sample_video(160, 96, 25), 1).unwrap();
    assert!(q1.windows(2).any(|w| w == ["-g", "50"]));
    assert!(q1.windows(2).any(|w| w == ["-svtav1-params", "tune=0"]));
    assert!(profile_video_args(ArchivalProfile::Off, &v60, 1).is_err());
}

#[test]
fn planner_groups_random_access_boundaries_holds_gaps_and_degraded_and_skips_irrecoverable() {
    let dir = tempdir().unwrap();
    let rec_dir = dir.path().join("kick/b1");
    let expected = BroadcastId {
        platform: "kick".into(),
        id: "b1".into(),
    };
    let mut journal = Journal::create(
        &rec_dir,
        Recording {
            broadcast: expected.clone(),
            platform_start_utc_us: START_UTC,
            capture_start_utc_us: START_UTC,
        },
    )
    .unwrap();
    journal.observe_channel("streamer").unwrap();
    journal
        .observe_window("video", None, "main", Some(0..300 * SEC))
        .unwrap();

    // Save 59 two-second keyframe segments (118 s < 120 s default target).
    for i in 0..59u64 {
        let start = i as i64 * 2 * SEC;
        journal
            .save_source(
                start..start + 2 * SEC,
                SourceFragment::Video(sample_fragment(
                    i,
                    i as i64 * 180_000,
                    Quality::Source,
                    false,
                )),
                b"dummy-ts-bytes",
            )
            .unwrap();
    }
    let plan = inspect_encoding_recording(&rec_dir, &expected, 120 * SEC).unwrap();
    assert_eq!(plan.pending_media_us, 118 * SEC as u64);
    assert_eq!(plan.next, NextEncodeJob::WaitingForBoundary);

    // Segment 59 (118..120 s) arrives, and segment 60 (120..122 s) has `needs_preroll = true`!
    // The planner must NOT cut at 120 s because segment 60 cannot start independently.
    journal
        .save_source(
            118 * SEC..120 * SEC,
            SourceFragment::Video(sample_fragment(59, 59 * 180_000, Quality::Source, false)),
            b"dummy-ts-bytes",
        )
        .unwrap();
    journal
        .save_source(
            120 * SEC..122 * SEC,
            SourceFragment::Video(sample_fragment(60, 60 * 180_000, Quality::Source, true)),
            b"dummy-ts-bytes",
        )
        .unwrap();
    let plan = inspect_encoding_recording(&rec_dir, &expected, 120 * SEC).unwrap();
    assert_eq!(plan.next, NextEncodeJob::WaitingForBoundary);

    // Segment 61 (122..124 s) arrives with `needs_preroll = false` -> cuts cleanly at 0..122 s!
    journal
        .save_source(
            122 * SEC..124 * SEC,
            SourceFragment::Video(sample_fragment(61, 61 * 180_000, Quality::Source, false)),
            b"dummy-ts-bytes",
        )
        .unwrap();
    let plan = inspect_encoding_recording(&rec_dir, &expected, 120 * SEC).unwrap();
    let NextEncodeJob::Ready(job0) = plan.next else {
        panic!(
            "expected Ready job at 122 s random-access boundary, got {:?}",
            plan.next
        );
    };
    assert_eq!(job0.job_spec.source_span_us, 0..122 * SEC);
    assert_eq!(job0.video_files.len(), 61);
    assert_eq!(
        job0.audio_lookahead_file.as_ref().unwrap().span,
        122 * SEC..124 * SEC
    );
    assert_eq!(job0.pts_window, 0..61 * 180_000);
    assert!(!job0.job_spec.allow_gap_before);

    // Test HeldDegraded and HeldAtGap and Irrecoverable skip on a second recording.
    let rec2 = dir.path().join("kick/b2");
    let exp2 = BroadcastId {
        platform: "kick".into(),
        id: "b2".into(),
    };
    let mut j2 = Journal::create(
        &rec2,
        Recording {
            broadcast: exp2.clone(),
            platform_start_utc_us: START_UTC,
            capture_start_utc_us: START_UTC,
        },
    )
    .unwrap();
    j2.observe_window("video", None, "main", Some(0..20 * SEC))
        .unwrap();
    j2.save_source(
        0..2 * SEC,
        SourceFragment::Video(sample_fragment(0, 0, Quality::Degraded, false)),
        b"degraded",
    )
    .unwrap();
    assert_eq!(
        inspect_encoding_recording(&rec2, &exp2, 2 * SEC)
            .unwrap()
            .next,
        NextEncodeJob::HeldDegraded
    );

    // Recording 3: permanent Irrecoverable gap at 0..2s followed by verified 2..6s.
    let rec3 = dir.path().join("kick/b3");
    let exp3 = BroadcastId {
        platform: "kick".into(),
        id: "b3".into(),
    };
    let mut j3 = Journal::create(
        &rec3,
        Recording {
            broadcast: exp3.clone(),
            platform_start_utc_us: START_UTC,
            capture_start_utc_us: START_UTC,
        },
    )
    .unwrap();
    j3.observe_window("video", None, "main", Some(0..20 * SEC))
        .unwrap();
    j3.insert(&Interval {
        broadcast_us: 0..2 * SEC,
        fragment: None,
        recovery: Recovery::Irrecoverable,
    })
    .unwrap();
    j3.save_source(
        2 * SEC..4 * SEC,
        SourceFragment::Video(sample_fragment(1, 180_000, Quality::Source, false)),
        b"ok1",
    )
    .unwrap();
    j3.insert(&Interval {
        broadcast_us: 4 * SEC..6 * SEC,
        fragment: None,
        recovery: Recovery::Irrecoverable,
    })
    .unwrap();
    let p3 = inspect_encoding_recording(&rec3, &exp3, 120 * SEC).unwrap();
    let NextEncodeJob::Ready(island) = p3.next else {
        panic!("expected closed island before Irrecoverable gap to be Ready");
    };
    assert_eq!(island.job_spec.source_span_us, 2 * SEC..4 * SEC);
    assert!(island.audio_lookahead_file.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn progressive_encode_alongside_live_capture_with_multi_audio_and_no_intermediate_files() {
    let dir = tempdir().unwrap();
    let media_dir = dir.path().join("fixture");
    fs::create_dir_all(&media_dir).unwrap();
    let (videos, sidecars) = generate_hls_fixture(&media_dir, 4, true);

    // Start live with 3 segments (6 s); with `target_job_seconds = 2`, jobs 0 (0..2 s)
    // and 1 (2..4 s) must encode WHILE live capture is still active on segment 2 (4..6 s)!
    let origin = LiveOrigin::start(videos, sidecars, 3).await;
    let archive_root = dir.path().join("archive");
    fs::create_dir_all(&archive_root).unwrap();
    let storage = Storage::fixture(&archive_root);
    let encoding = Encoding::new(
        storage.clone(),
        Policy {
            default_profile: ArchivalProfile::Fast,
            target_job_seconds: 2,
            max_workers: 1,
            nice: 10,
            ..Policy::default()
        },
    )
    .unwrap();

    let (stop_tx, stop_rx) = oneshot::channel();
    let (app, manage) = subscriptions::open_with_encoding(
        storage.clone(),
        encoding.clone(),
        origin.clone(),
        stop_rx,
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let manager = tokio::spawn(manage);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = Client::builder().no_proxy().build().unwrap();

    let create = post_json(
        &http,
        format!("http://{addr}/subscriptions"),
        &json!({"url": "https://kick.com/livechan"}),
    )
    .await;
    assert_eq!(create.status(), 201);

    // Wait for at least 2 progressive encode jobs (0..4 s) to commit while capture is still LIVE!
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if encoding
            .status()
            .ok()
            .is_some_and(|s| s.completed_jobs >= 2 && s.encoded_media_us >= 4_000_000)
        {
            break;
        }
        sleep(Duration::from_millis(40)).await;
    }
    let cur_status = encoding.status().unwrap();
    let cur_sub: ephemera_api::Subscription =
        get_json(&http, format!("http://{addr}/subscriptions/kick/livechan")).await;
    assert!(
        cur_status.completed_jobs >= 2 && cur_status.encoded_media_us >= 4_000_000,
        "expected >=2 jobs while live, got encoding={cur_status:#?} sub={cur_sub:#?}"
    );

    let sub: ephemera_api::Subscription =
        get_json(&http, format!("http://{addr}/subscriptions/kick/livechan")).await;
    assert_eq!(sub.status, SubscriptionStatus::Live);

    // Verify source DVR playback works concurrently alongside active encoding.
    let pb = http
        .post(format!(
            "http://{addr}/recordings/kick/bcast-livechan/playback"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(pb.status(), 201);

    // Release final segment 3 (6..8 s) and end broadcast.
    origin.visible_segments.store(4, Ordering::SeqCst);
    wait_until(Duration::from_secs(15), "4th segment captured", || {
        encoding.status().ok().is_some_and(|s| {
            s.completed_jobs >= 3
                || s.recordings.first().is_some_and(|r| {
                    r.committed_end_us == Some(6 * SEC) && r.pending_media_us >= 2_000_000
                })
        })
    })
    .await;
    origin.offline.store(true, Ordering::SeqCst);

    // Wait for monitor's next poll to observe offline and encoding to drain final tail (0..8 s = 4 jobs).
    wait_until(
        Duration::from_secs(35),
        "final job drained after offline",
        || {
            encoding.status().ok().is_some_and(|s| {
                s.completed_jobs == 4
                    && s.pending_media_us == 0
                    && s.pending_hours == 0.0
                    && s.failed_jobs == 0
            })
        },
    )
    .await;

    let status: EncodingStatus = get_json(&http, format!("http://{addr}/encoding")).await;
    assert_eq!(status.completed_jobs, 4);
    assert_eq!(status.encoded_media_us, 8_000_000);
    assert!(status.realtime_factor.unwrap() > 0.0);
    assert!(status.encoded_bytes_written > 0);
    assert_eq!(status.recordings.len(), 1);
    assert_eq!(status.recordings[0].state, RecordingEncodeState::Idle);
    assert_eq!(status.recordings[0].committed_end_us, Some(8 * SEC));

    let _ = stop_tx.send(());
    manager.await.unwrap();
    server.abort();

    // Verify zero intermediate files and intact originals (`source/*.ts` + `archive.mkv` + `journal.sqlite3` only).
    let rec_dir = archive_root.join("kick/bcast-livechan");
    let mut top_entries: Vec<String> = fs::read_dir(&rec_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    top_entries.sort();
    assert_eq!(
        top_entries,
        vec!["archive.mkv", "journal.sqlite3", "source"]
    );

    let source_count = fs::read_dir(rec_dir.join("source")).unwrap().count();
    assert_eq!(
        source_count,
        4 + 8,
        "all 4 video and 8 separate audio .ts originals must be kept"
    );

    // Finalize and verify container validity, all 200 AV1 frames, and both audio tracks!
    let expected = BroadcastId {
        platform: "kick".into(),
        id: "bcast-livechan".into(),
    };
    let mut journal = Journal::open_archive(&rec_dir, &expected).unwrap();
    let mut writer = ArchiveWriter::open(&mut journal, archive_config()).unwrap();
    writer
        .finalize(&mut journal, &FinalizeOptions::default())
        .unwrap();
    drop(writer);

    let mkv_path = rec_dir.join("archive.mkv");
    verify_mkv_file(&mut fs::File::open(&mkv_path).unwrap()).unwrap();

    let v_frames = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "frame=pts",
            "-of",
            "csv=p=0",
            mkv_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(v_frames.status.success());
    let pts: Vec<i64> = std::str::from_utf8(&v_frames.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.trim().parse().unwrap())
        .collect();
    assert_eq!(
        pts.len(),
        200,
        "expected 200 continuous AV1 frames across 4 jobs"
    );
    assert_eq!(pts[0], 0);
    assert_eq!(*pts.last().unwrap(), 199 * 40);

    for track_idx in [0, 1] {
        let pcm = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-xerror",
                "-i",
                mkv_path.to_str().unwrap(),
                "-map",
                &format!("0:a:{track_idx}"),
                "-f",
                "s16le",
                "-",
            ])
            .output()
            .unwrap();
        assert!(
            pcm.status.success(),
            "audio track {track_idx} decode failed: {}",
            String::from_utf8_lossy(&pcm.stderr)
        );
        // 8 seconds at 48 kHz (within ±1 AAC frame = 1024 samples).
        let samples = pcm.stdout.len() / if track_idx == 0 { 4 } else { 2 };
        assert!(
            samples.abs_diff(8 * 48_000) <= 2048,
            "unexpected sample count {samples} on track {track_idx}"
        );
    }
}

fn seed_completed_recording(
    archive_root: &Path,
    id: &str,
    channel: &str,
    videos: &[Vec<u8>],
) -> PathBuf {
    let rec_dir = archive_root.join("kick").join(id);
    let expected = BroadcastId {
        platform: "kick".into(),
        id: id.into(),
    };
    let mut journal = Journal::create(
        &rec_dir,
        Recording {
            broadcast: expected.clone(),
            platform_start_utc_us: START_UTC,
            capture_start_utc_us: START_UTC,
        },
    )
    .unwrap();
    journal.observe_channel(channel).unwrap();
    let end_us = videos.len() as i64 * 2 * SEC;
    journal
        .observe_window("video", None, "main", Some(0..end_us))
        .unwrap();

    for (i, ts_bytes) in videos.iter().enumerate() {
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-f",
                "mpegts",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts,dts",
                "-of",
                "csv=p=0",
                "pipe:0",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                c.stdin.take().unwrap().write_all(ts_bytes)?;
                c.wait_with_output()
            })
            .unwrap();
        let text = String::from_utf8_lossy(&probe.stdout);
        let first_line = text.lines().next().unwrap();
        let mut cols = first_line.split(',');
        let first_pts: i64 = cols.next().unwrap().trim().parse().unwrap();
        let first_dts: Option<i64> = cols.next().and_then(|s| s.trim().parse().ok());

        let source = Source::Live(id.into());
        let frag = Fragment {
            id: FragmentId {
                source: source.clone(),
                rendition: "160x96-25-1".into(),
                discontinuity: 0,
                sequence: i as u64,
            },
            video: sample_video(160, 96, 25),
            audio: vec![AudioTrack {
                source,
                id: "audio-main".into(),
                language: Some("en".into()),
                role: "main".into(),
                codec: "aac".into(),
                channels: 2,
                sample_rate: 48_000,
            }],
            quality: Quality::Source,
            needs_preroll: false,
            first_pts,
            first_dts,
            ticks_per_second: 90_000,
        };
        let start = i as i64 * 2 * SEC;
        journal
            .save_source(
                start..start + 2 * SEC,
                SourceFragment::Video(frag),
                ts_bytes,
            )
            .unwrap();
    }
    drop(journal);
    finish_recording(&rec_dir, &expected, START_UTC + end_us).unwrap();
    rec_dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn per_channel_profiles_pause_concurrency_backpressure_and_low_priority() {
    let dir = tempdir().unwrap();
    let media_dir = dir.path().join("fixture");
    fs::create_dir_all(&media_dir).unwrap();
    let (videos, _) = generate_hls_fixture(&media_dir, 2, false);

    let archive_root = dir.path().join("archive");
    fs::create_dir_all(&archive_root).unwrap();
    let alpha_dir = seed_completed_recording(&archive_root, "rec-alpha", "alpha", &videos);
    let beta_dir = seed_completed_recording(&archive_root, "rec-beta", "beta", &videos);
    let gamma_dir = seed_completed_recording(&archive_root, "rec-gamma", "gamma", &videos);

    let storage = Storage::fixture(&archive_root);
    let encoding = Encoding::new(
        storage.clone(),
        Policy {
            default_profile: ArchivalProfile::Balanced,
            profiles: BTreeMap::from([
                ("alpha".into(), ArchivalProfile::Fast),
                ("gamma".into(), ArchivalProfile::Off),
            ]),
            max_workers: 1,
            target_job_seconds: 2,
            nice: 11,
            paused: true,
        },
    )
    .unwrap();

    let origin = LiveOrigin::start(videos.clone(), Vec::new(), 0).await;
    origin.offline.store(true, Ordering::SeqCst);
    let (stop_tx, stop_rx) = oneshot::channel();
    let (app, manage) =
        subscriptions::open_with_encoding(storage.clone(), encoding.clone(), origin, stop_rx)
            .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let manager = tokio::spawn(manage);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = Client::builder().no_proxy().build().unwrap();

    // 1. Verify initial paused state & `pending_hours` excluding `gamma` (`Off`).
    let initial: EncodingStatus = get_json(&http, format!("http://{addr}/encoding")).await;
    assert!(initial.paused);
    assert_eq!(initial.completed_jobs, 0);
    // alpha (4s) + beta (4s) = 8s pending; gamma is `Off` (0s pending).
    assert_eq!(initial.pending_media_us, 8_000_000);
    assert!((initial.pending_hours - (8.0 / 3600.0)).abs() < 1e-6);

    // 2. Reject invalid `PATCH /encoding` edits with 400.
    for bad in [
        json!({"max_workers": 0}),
        json!({"max_workers": 32}),
        json!({"channel_profiles": {"BadSlug": "fast"}}),
    ] {
        let resp = patch_json(&http, format!("http://{addr}/encoding"), &bad).await;
        assert_eq!(resp.status(), 400);
    }

    // 3. Install backpressure + child-nice inspection hook, then unpause with `max_workers = 1`.
    let gate_entered = Arc::new(AtomicBool::new(false));
    let release_gate = Arc::new(AtomicBool::new(false));
    let observed_max_workers = Arc::new(AtomicUsize::new(0));
    let observed_nice = Arc::new(Mutex::new(None::<i64>));
    {
        let entered = gate_entered.clone();
        let release = release_gate.clone();
        let enc_ref = encoding.clone();
        let max_w = observed_max_workers.clone();
        let nice_out = observed_nice.clone();
        encoding.set_read_hook(Some(Arc::new(move |_bytes| {
            let active_now = enc_ref.status().map(|s| s.active_workers).unwrap_or(0);
            max_w.fetch_max(active_now, Ordering::SeqCst);
            if nice_out.lock().unwrap().is_none() {
                // Inspect child ffmpeg niceness from /proc.
                let my_pid = std::process::id().to_string();
                if let Ok(entries) = fs::read_dir("/proc") {
                    for entry in entries.flatten() {
                        if let Ok(stat) = fs::read_to_string(entry.path().join("stat"))
                            && stat.contains("(ffmpeg)")
                            && let Some(rparen) = stat.rfind(')')
                        {
                            let fields: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
                            // fields[1] is ppid, fields[16] is nice (field 19 overall).
                            if fields.get(1) == Some(&my_pid.as_str())
                                && let Some(n) = fields.get(16).and_then(|v| v.parse::<i64>().ok())
                            {
                                *nice_out.lock().unwrap() = Some(n);
                                break;
                            }
                        }
                    }
                }
            }
            if !entered.swap(true, Ordering::SeqCst) {
                let start = Instant::now();
                while !release.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
        })));
    }

    let resumed = patch_json(
        &http,
        format!("http://{addr}/encoding"),
        &EncodingEdit {
            paused: Some(false),
            ..EncodingEdit::default()
        },
    )
    .await;
    assert_eq!(resumed.status(), 200);

    // Wait until FFmpeg has emitted bytes and is blocked on our backpressure consumer gate!
    wait_until(
        Duration::from_secs(15),
        "backpressure consumer gate",
        || gate_entered.load(Ordering::SeqCst),
    )
    .await;
    // Hold backpressure briefly so pipe buffers back up cleanly without dropping frames.
    sleep(Duration::from_millis(250)).await;
    let mid: EncodingStatus = get_json(&http, format!("http://{addr}/encoding")).await;
    assert_eq!(mid.active_workers, 1);

    let parent_nice = i64::from(rustix::process::getpriority_process(None).unwrap_or(0));
    if let Some(child_nice) = *observed_nice.lock().unwrap() {
        assert!(
            child_nice > parent_nice,
            "expected child nice ({child_nice}) > parent nice ({parent_nice})"
        );
    }

    // Release gate and let all 4 jobs (2 on alpha + 2 on beta) finish round-robin.
    release_gate.store(true, Ordering::SeqCst);
    wait_until(
        Duration::from_secs(30),
        "alpha and beta jobs complete",
        || {
            encoding
                .status()
                .ok()
                .is_some_and(|s| s.completed_jobs == 4 && s.pending_media_us == 0)
        },
    )
    .await;
    assert_eq!(observed_max_workers.load(Ordering::SeqCst), 1);
    assert!(alpha_dir.join("archive.mkv").is_file());
    assert!(beta_dir.join("archive.mkv").is_file());
    assert!(
        !gamma_dir.join("archive.mkv").exists(),
        "channel with profile=off must remain source-only"
    );

    let _ = stop_tx.send(());
    manager.await.unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn encoder_failure_retries_disk_pressure_and_crash_recovery_keep_capture_alive() {
    let dir = tempdir().unwrap();
    let media_dir = dir.path().join("fixture");
    fs::create_dir_all(&media_dir).unwrap();
    let (videos, _) = generate_hls_fixture(&media_dir, 3, false);

    // 1. Pre-seed a crashed recording with uncommitted tail bytes beyond Job 0's checkpoint
    // to verify startup recovery truncates the torn tail and finishes remaining jobs.
    let archive_root = dir.path().join("archive");
    fs::create_dir_all(&archive_root).unwrap();
    let crashed_dir = seed_completed_recording(&archive_root, "crashed-rec", "crashed", &videos);
    {
        // Encode Job 0 (0..2 s) cleanly, then append 4096 corrupt uncommitted tail bytes.
        let one_job_storage = Storage::fixture(&archive_root);
        let one_enc = Encoding::new(
            one_job_storage,
            Policy {
                default_profile: ArchivalProfile::Fast,
                target_job_seconds: 2,
                paused: true,
                ..Policy::default()
            },
        )
        .unwrap();
        let exp = BroadcastId {
            platform: "kick".into(),
            id: "crashed-rec".into(),
        };
        let plan = inspect_encoding_recording(&crashed_dir, &exp, 2 * SEC).unwrap();
        let NextEncodeJob::Ready(planned) = plan.next else {
            panic!("expected ready job 0");
        };
        let outcome = super::pipeline::execute_job(
            &crashed_dir,
            &exp,
            &planned,
            ArchivalProfile::Fast,
            1,
            0,
            Path::new("ffmpeg"),
            super::pipeline::JobCancel::new(),
            None,
        );
        assert!(matches!(
            outcome,
            super::pipeline::JobOutcome::Committed { .. }
        ));
        drop(one_enc);

        let mkv = crashed_dir.join("archive.mkv");
        let clean_len = mkv.metadata().unwrap().len();
        assert!(clean_len > 0);
        let mut f = OpenOptions::new().append(true).open(&mkv).unwrap();
        f.write_all(&vec![0xAB; 4096]).unwrap();
        f.sync_all().unwrap();
        assert_eq!(mkv.metadata().unwrap().len(), clean_len + 4096);
    }

    // 2. Create a failing mock FFmpeg binary to inject encoder failures while live capture runs!
    let bad_ffmpeg = dir.path().join("bad-ffmpeg.sh");
    fs::write(
        &bad_ffmpeg,
        "#!/bin/sh\necho 'simulated encoder crash on /secret/host/path' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&bad_ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

    // 3. Also test disk-pressure deferral first using a controllable free-space gauge!
    let free_bytes = Arc::new(AtomicUsize::new(4_300_000_000));
    let mut storage = Storage::new(
        archive_root.clone(),
        StoragePolicy {
            minimum_free_bytes: 500_000_000,
            forecast_minutes: 60, // 3.6 GB forecast per live stream -> 4.1 GB needed for capture
            ..StoragePolicy::default()
        },
    )
    .unwrap();
    {
        let gauge = free_bytes.clone();
        Arc::get_mut(&mut storage).unwrap().free =
            Some(Box::new(move || gauge.load(Ordering::SeqCst) as u64));
    }
    // Note: `crashed-rec` is already offline; set free_bytes tight enough after live stream admits
    // (`500 MB + 3.6 GB = 4.1 GB` needed for capture; `4.101 GB` leaves only 1 MB < 4 MB encode reserve!).

    let encoding = Encoding::new(
        storage.clone(),
        Policy {
            default_profile: ArchivalProfile::Fast,
            profiles: BTreeMap::from([("crashed".into(), ArchivalProfile::Off)]),
            target_job_seconds: 2,
            max_workers: 2,
            ..Policy::default()
        },
    )
    .unwrap();
    encoding.set_ffmpeg_bin(&bad_ffmpeg);
    encoding.set_retry_timing(Duration::from_millis(120), 10);

    let origin = LiveOrigin::start(videos.clone(), Vec::new(), 2).await;
    let (stop_tx, stop_rx) = oneshot::channel();
    let (app, manage) = subscriptions::open_with_encoding(
        storage.clone(),
        encoding.clone(),
        origin.clone(),
        stop_rx,
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let manager = tokio::spawn(manage);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = Client::builder().no_proxy().build().unwrap();

    // Startup scan must have immediately recovered `crashed-rec`'s +4096 uncommitted tail bytes!
    wait_until(
        Duration::from_secs(5),
        "startup torn-tail recovery on crashed-rec",
        || {
            let exp = BroadcastId {
                platform: "kick".into(),
                id: "crashed-rec".into(),
            };
            inspect_encoding_recording(&crashed_dir, &exp, 2 * SEC)
                .ok()
                .is_some_and(|p| !p.needs_recovery && p.committed_jobs == 1)
        },
    )
    .await;

    // Start live capture on `resilient`.
    let resp = post_json(
        &http,
        format!("http://{addr}/subscriptions"),
        &json!({"url": "https://kick.com/resilient"}),
    )
    .await;
    assert_eq!(resp.status(), 201);

    // Wait for encoder failure + retry attempts while verifying live capture stays healthy!
    wait_until(
        Duration::from_secs(15),
        "encoder failure and retry recorded while capture runs",
        || {
            encoding
                .status()
                .ok()
                .is_some_and(|s| s.failed_jobs >= 2 && s.retried_jobs >= 1)
        },
    )
    .await;

    let failing_status = encoding.status().unwrap();
    let rec_row = failing_status
        .recordings
        .iter()
        .find(|r| r.broadcast_id == "bcast-resilient")
        .unwrap();
    let err_text = rec_row.last_error.as_deref().unwrap_or("");
    assert!(
        !err_text.contains("/secret/host/path"),
        "sanitized error leaked raw filesystem path: {err_text}"
    );

    // Live capture must keep advancing to segment 3 (4..6 s) without interruption!
    origin.visible_segments.store(3, Ordering::SeqCst);
    wait_until(
        Duration::from_secs(15),
        "live capture reaches 3rd segment despite encoder failures",
        || {
            let path = archive_root.join("kick/bcast-resilient/source");
            fs::read_dir(path).map_or(0, Iterator::count) == 3
        },
    )
    .await;

    // Drop free space to 4.101 GB (just above 4.100 GB live forecast floor, below +4 MiB encode reserve)
    // and switch to working `ffmpeg`: encoding must defer with `paused_low_space = true`!
    free_bytes.store(4_101_000_000, Ordering::SeqCst);
    encoding.set_ffmpeg_bin("ffmpeg");
    wait_until(Duration::from_secs(5), "low disk space deferral", || {
        encoding.status().ok().is_some_and(|s| s.paused_low_space)
    })
    .await;
    assert_eq!(
        storage.status().unwrap().interruptions.len(),
        0,
        "encode deferral must never interrupt live capture"
    );

    // Restore abundant disk space, re-enable `crashed` channel, and end live stream -> both recordings finish!
    free_bytes.store(50_000_000_000, Ordering::SeqCst);
    origin.offline.store(true, Ordering::SeqCst);
    let patch_resp = patch_json(
        &http,
        format!("http://{addr}/encoding"),
        &json!({"channel_profiles": {"crashed": "fast"}}),
    )
    .await;
    assert_eq!(patch_resp.status(), 200);

    wait_until(
        Duration::from_secs(35),
        "both crashed-rec and bcast-resilient drain completely",
        || {
            encoding.status().ok().is_some_and(|s| {
                !s.paused_low_space
                    && s.pending_media_us == 0
                    && s.recordings
                        .iter()
                        .all(|r| r.committed_end_us == Some(6 * SEC) && r.committed_jobs == 3)
            })
        },
    )
    .await;

    let _ = stop_tx.send(());
    manager.await.unwrap();
    server.abort();

    // Verify both recovered Matroska archives finalize cleanly and pass `verify_mkv_file`.
    for id in ["crashed-rec", "bcast-resilient"] {
        let rdir = archive_root.join("kick").join(id);
        let exp = BroadcastId {
            platform: "kick".into(),
            id: id.into(),
        };
        let mut j = Journal::open_archive(&rdir, &exp).unwrap();
        let mut w = ArchiveWriter::open(&mut j, archive_config()).unwrap();
        w.finalize(&mut j, &FinalizeOptions::default()).unwrap();
        drop(w);
        verify_mkv_file(&mut fs::File::open(rdir.join("archive.mkv")).unwrap()).unwrap();
    }
}

#[test]
fn cancelling_a_running_job_stops_promptly_and_leaves_it_retryable() {
    let dir = tempdir().unwrap();
    let media_dir = dir.path().join("fixture");
    fs::create_dir_all(&media_dir).unwrap();
    let (videos, _) = generate_hls_fixture(&media_dir, 2, false);
    let archive_root = dir.path().join("archive");
    fs::create_dir_all(&archive_root).unwrap();
    let rec_dir = seed_completed_recording(&archive_root, "cancel-rec", "canceller", &videos);
    let exp = BroadcastId {
        platform: "kick".into(),
        id: "cancel-rec".into(),
    };
    let plan = inspect_encoding_recording(&rec_dir, &exp, 4 * SEC).unwrap();
    let NextEncodeJob::Ready(planned) = plan.next.clone() else {
        panic!("expected ready job");
    };

    // Cancel between two reads, as `PATCH /encoding {"paused": true}` does.
    let cancel = super::pipeline::JobCancel::new();
    let hook_cancel = cancel.clone();
    let (done, finished) = std::sync::mpsc::channel();
    let (job_dir, job_exp) = (rec_dir.clone(), exp.clone());
    std::thread::spawn(move || {
        let outcome = super::pipeline::execute_job(
            &job_dir,
            &job_exp,
            &planned,
            ArchivalProfile::Fast,
            1,
            0,
            Path::new("ffmpeg"),
            cancel,
            Some(Arc::new(move |_| hook_cancel.cancel())),
        );
        let _ = done.send(outcome);
    });
    let outcome = finished
        .recv_timeout(Duration::from_secs(15))
        .expect("a cancelled job must not keep retrying its read");
    assert!(matches!(outcome, super::pipeline::JobOutcome::Cancelled));
    assert_eq!(
        inspect_encoding_recording(&rec_dir, &exp, 4 * SEC)
            .unwrap()
            .next,
        plan.next
    );
}

#[test]
fn interrupted_encodes_are_retried_without_marking_clean_footage_degraded() {
    let dir = tempdir().unwrap();
    let media_dir = dir.path().join("fixture");
    fs::create_dir_all(&media_dir).unwrap();
    let (videos, _) = generate_hls_fixture(&media_dir, 5, false);
    let archive_root = dir.path().join("archive");
    fs::create_dir_all(&archive_root).unwrap();
    let rec_dir = seed_completed_recording(&archive_root, "flaky-rec", "flaky", &videos);
    let exp = BroadcastId {
        platform: "kick".into(),
        id: "flaky-rec".into(),
    };
    let plan = inspect_encoding_recording(&rec_dir, &exp, 10 * SEC).unwrap();
    let NextEncodeJob::Ready(planned) = plan.next.clone() else {
        panic!("expected ready job");
    };
    let run = |bin: &Path| {
        super::pipeline::execute_job(
            &rec_dir,
            &exp,
            &planned,
            ArchivalProfile::Fast,
            1,
            0,
            bin,
            super::pipeline::JobCancel::new(),
            None,
        )
    };
    let assert_retryable = |case: &str, outcome| {
        match outcome {
            super::pipeline::JobOutcome::RetryableFailure(_) => {}
            super::pipeline::JobOutcome::MarkedDegraded(msg) => {
                panic!("{case}: clean footage marked degraded: {msg}")
            }
            _ => panic!("{case}: expected a retryable failure"),
        }
        assert_eq!(
            inspect_encoding_recording(&rec_dir, &exp, 10 * SEC)
                .unwrap()
                .next,
            plan.next,
            "{case}: the same job must stay ready"
        );
    };

    // Either process can die after passing on a clean but short stream.
    for (case, encoder, demuxer) in [
        (
            "killed demuxer",
            "exec ffmpeg \"$@\"",
            "ffmpeg \"$@\" | head -c 90000; kill -9 $$",
        ),
        (
            "killed encoder",
            "head -c 90000 | ffmpeg \"$@\"; kill -9 $$",
            "exec ffmpeg \"$@\"",
        ),
    ] {
        let bin = dir.path().join(case.replace(' ', "-"));
        fs::write(
            &bin,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n*libsvtav1*) {encoder} ;;\n*) {demuxer} ;;\nesac\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        assert_retryable(case, run(&bin));
    }

    let source = rec_dir
        .join("source")
        .join(planned.video_files[2].file_name().unwrap());
    let hidden = dir.path().join("hidden.ts");
    fs::rename(&source, &hidden).unwrap();
    assert_retryable("unreadable source", run(Path::new("ffmpeg")));
    fs::rename(&hidden, &source).unwrap();

    assert!(matches!(
        run(Path::new("ffmpeg")),
        super::pipeline::JobOutcome::Committed { .. }
    ));
}

#[test]
fn mid_recording_profile_switch_preserves_av1_codec_private_compatibility() {
    let dir = tempdir().unwrap();
    let media_dir = dir.path().join("fixture");
    fs::create_dir_all(&media_dir).unwrap();
    let (videos, _) = generate_hls_fixture(&media_dir, 2, false);

    let archive_root = dir.path().join("archive");
    fs::create_dir_all(&archive_root).unwrap();
    let rec_dir = seed_completed_recording(&archive_root, "switch-rec", "switcher", &videos);
    let exp = BroadcastId {
        platform: "kick".into(),
        id: "switch-rec".into(),
    };

    // Job 0 (0..2 s) commits under `Balanced` (Preset 8).
    let plan0 = inspect_encoding_recording(&rec_dir, &exp, 2 * SEC).unwrap();
    let NextEncodeJob::Ready(planned0) = plan0.next else {
        panic!("expected ready job 0");
    };
    let out0 = super::pipeline::execute_job(
        &rec_dir,
        &exp,
        &planned0,
        ArchivalProfile::Balanced,
        1,
        0,
        Path::new("ffmpeg"),
        super::pipeline::JobCancel::new(),
        None,
    );
    assert!(matches!(
        out0,
        super::pipeline::JobOutcome::Committed { .. }
    ));

    // Switch channel profile to `Fast` (Preset 9) for Job 1 (2..4 s) on the same MKV!
    let plan1 = inspect_encoding_recording(&rec_dir, &exp, 2 * SEC).unwrap();
    let NextEncodeJob::Ready(planned1) = plan1.next else {
        panic!("expected ready job 1");
    };
    let out1 = super::pipeline::execute_job(
        &rec_dir,
        &exp,
        &planned1,
        ArchivalProfile::Fast,
        2,
        0,
        Path::new("ffmpeg"),
        super::pipeline::JobCancel::new(),
        None,
    );
    match out1 {
        super::pipeline::JobOutcome::Committed { .. } => {}
        other => panic!(
            "expected mid-recording profile switch to commit cleanly, got {}",
            match other {
                super::pipeline::JobOutcome::PermanentFailure(msg) =>
                    format!("PermanentFailure({msg})"),
                super::pipeline::JobOutcome::RetryableFailure(msg) =>
                    format!("RetryableFailure({msg})"),
                super::pipeline::JobOutcome::Cancelled => "Cancelled".into(),
                _ => "Committed".into(),
            }
        ),
    }

    let mut j = Journal::open_archive(&rec_dir, &exp).unwrap();
    let mut w = ArchiveWriter::open(&mut j, archive_config()).unwrap();
    w.finalize(&mut j, &FinalizeOptions::default()).unwrap();
    drop(w);
    verify_mkv_file(&mut fs::File::open(rec_dir.join("archive.mkv")).unwrap()).unwrap();
}

/// Generate 5 x 2-second 60 fps segments (10.0 s = 600 nominal frames) with one
/// dropped interior frame in segment 2 (`4.500 s`, yielding 119 frames in segment 2
/// and 599 of 600 frames total).
fn generate_599_of_600_fixture(dir: &Path) -> Vec<Vec<u8>> {
    let out = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x96:r=60:d=10",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=10,pan=stereo|c0=c0|c1=c0",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-vf",
            "select='not(eq(n\\,270))'",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads",
            "1",
            "-force_key_frames",
            "expr:gte(t,n_forced*2)",
            "-sc_threshold",
            "0",
            "-bf",
            "0",
            "-c:a",
            "aac",
            "-f",
            "segment",
            "-segment_time",
            "2",
            "-segment_format",
            "mpegts",
            dir.join("drop-%d.ts").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    (0..5)
        .map(|i| fs::read(dir.join(format!("drop-{i}.ts"))).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn missing_single_frame_marks_degraded_and_holds_archive_frontier_for_repair() {
    let dir = tempdir().unwrap();
    let media_dir = dir.path().join("fixture");
    fs::create_dir_all(&media_dir).unwrap();
    let segments = generate_599_of_600_fixture(&media_dir);

    let archive_root = dir.path().join("archive");
    fs::create_dir_all(&archive_root).unwrap();

    // Path B (pre-seeded `Quality::Source` on all 5 segments = 599 of 600 frames):
    // ArchiveWriter must reject the 599/600 job, mark ONLY segment 2 (`4..6 s`)
    // `Quality::Degraded` in the journal, commit the clean 0..4 s prefix, and hold
    // at 4.0 s in `HeldDegraded`!
    let legacy_dir = archive_root.join("kick/legacy-599");
    let legacy_exp = BroadcastId {
        platform: "kick".into(),
        id: "legacy-599".into(),
    };
    {
        let mut journal = Journal::create(
            &legacy_dir,
            Recording {
                broadcast: legacy_exp.clone(),
                platform_start_utc_us: START_UTC,
                capture_start_utc_us: START_UTC,
            },
        )
        .unwrap();
        journal.observe_channel("legacy").unwrap();
        journal
            .observe_window("video", None, "main", Some(0..10 * SEC))
            .unwrap();
        for (i, ts_bytes) in segments.iter().enumerate() {
            let probe = Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "mpegts",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "packet=pts,dts",
                    "-of",
                    "csv=p=0",
                    "pipe:0",
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut c| {
                    c.stdin.take().unwrap().write_all(ts_bytes)?;
                    c.wait_with_output()
                })
                .unwrap();
            let text = String::from_utf8_lossy(&probe.stdout);
            let mut cols = text.lines().next().unwrap().split(',');
            let first_pts: i64 = cols.next().unwrap().trim().parse().unwrap();
            let first_dts: Option<i64> = cols.next().and_then(|s| s.trim().parse().ok());
            let source = Source::Live("legacy-599".into());
            let frag = Fragment {
                id: FragmentId {
                    source: source.clone(),
                    rendition: "160x96-60-1".into(),
                    discontinuity: 0,
                    sequence: i as u64,
                },
                video: sample_video(160, 96, 60),
                audio: vec![AudioTrack {
                    source,
                    id: "audio-main".into(),
                    language: Some("en".into()),
                    role: "main".into(),
                    codec: "aac".into(),
                    channels: 2,
                    sample_rate: 48_000,
                }],
                quality: Quality::Source,
                needs_preroll: false,
                first_pts,
                first_dts,
                ticks_per_second: 90_000,
            };
            let start = i as i64 * 2 * SEC;
            journal
                .save_source(
                    start..start + 2 * SEC,
                    SourceFragment::Video(frag),
                    ts_bytes,
                )
                .unwrap();
        }
        drop(journal);
        finish_recording(&legacy_dir, &legacy_exp, START_UTC + 10 * SEC).unwrap();
    }

    // Path A (live capture via `Capture` -> `inspect::inspect` on a 60 fps master):
    // Spin up a 60 fps HLS server serving the same 5 segments (`599` of `600` frames).
    let listener60 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port60 = listener60.local_addr().unwrap().port();
    let segs_for_srv = segments.clone();
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener60.accept().await else {
                break;
            };
            let segs = segs_for_srv.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(socket);
                let mut req = String::new();
                while !req.ends_with("\r\n\r\n") {
                    if reader.read_line(&mut req).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let path = req
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/");
                let (status, body) = match path {
                    "/master.m3u8" => (
                        200,
                        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=160x96,FRAME-RATE=60\nvideo.m3u8\n".to_vec(),
                    ),
                    "/video.m3u8" => {
                        let mut p = String::from(
                            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PROGRAM-DATE-TIME:2026-06-01T00:00:00Z\n",
                        );
                        for i in 0..5 {
                            p.push_str(&format!("#EXTINF:2.000,\nv-{i}.ts\n"));
                        }
                        p.push_str("#EXT-X-ENDLIST\n");
                        (200, p.into_bytes())
                    }
                    s if s.starts_with("/v-") && s.ends_with(".ts") => {
                        let idx: usize = s[3..s.len() - 3].parse().unwrap();
                        (200, segs[idx].clone())
                    }
                    _ => (404, Vec::new()),
                };
                let hdr = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let mut sock = reader.into_inner();
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });

    #[derive(Clone)]
    struct DropFeed {
        port: u16,
        client: Client,
    }
    impl subscriptions::Feed for DropFeed {
        async fn discover(&self, channel: &str) -> Result<Option<Broadcast>, SubscriptionError> {
            let info = json!({
                "slug": channel,
                "id": 88,
                "livestream": {
                    "is_live": true,
                    "vod_id": "live-599",
                    "start_time": "2026-06-01 00:00:00"
                },
                "playback_url": format!("http://127.0.0.1:{}/master.m3u8", self.port)
            });
            kick::broadcast(&info, channel).map_err(|_| SubscriptionError::Platform)
        }
        async fn check_media(
            &self,
            live: &Broadcast,
        ) -> Result<Option<Selection>, SubscriptionError> {
            live.check_media(&self.client)
                .await
                .map(Some)
                .map_err(|_| SubscriptionError::Media)
        }
    }

    let storage = Storage::fixture(&archive_root);
    let encoding = Encoding::new(
        storage.clone(),
        Policy {
            default_profile: ArchivalProfile::Fast,
            target_job_seconds: 10,
            max_workers: 2,
            ..Policy::default()
        },
    )
    .unwrap();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (app, manage) = subscriptions::open_with_encoding(
        storage.clone(),
        encoding.clone(),
        DropFeed {
            port: port60,
            client: Client::builder().no_proxy().build().unwrap(),
        },
        stop_rx,
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let manager = tokio::spawn(manage);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = Client::builder().no_proxy().build().unwrap();

    let created = post_json(
        &http,
        format!("http://{addr}/subscriptions"),
        &json!({"url": "https://kick.com/dropper"}),
    )
    .await;
    assert_eq!(created.status(), 201);

    // Wait for live capture to save all 5 playable segments and mark segment 2 degraded,
    // AND for both recordings (`live-599` and `legacy-599`) to commit their clean 0..4 s
    // prefixes and hold at `4.0 s` in `HeldDegraded`!
    wait_until(
        Duration::from_secs(20),
        "both 599/600 recordings commit clean 0..4s prefix and hold at HeldDegraded",
        || {
            let Ok(st) = encoding.status() else {
                return false;
            };
            st.recordings.len() == 2
                && st.recordings.iter().all(|r| {
                    r.state == RecordingEncodeState::HeldDegraded
                        && r.committed_end_us == Some(4 * SEC)
                        && r.committed_jobs == 1
                })
        },
    )
    .await;

    let sub: ephemera_api::Subscription =
        get_json(&http, format!("http://{addr}/subscriptions/kick/dropper")).await;
    let cap = sub.capture.expect("expected capture status");
    assert_eq!(cap.video_fragments, 5);
    assert_eq!(
        cap.degraded_fragments, 1,
        "live capture must flag the 119/120-frame segment as degraded"
    );

    let legacy_j = Journal::open_archive(&legacy_dir, &legacy_exp).unwrap();
    assert_eq!(
        legacy_j.capture_status().unwrap().degraded_fragments,
        1,
        "encoder coverage rejection must pinpoint and flag only the 119/120-frame segment as degraded"
    );

    let _ = stop_tx.send(());
    manager.await.unwrap();
    server.abort();
}
