//! Replace only Kick discovery with a loopback address. The subscription,
//! capture worker, journal, HTTP server, FFmpeg and client all run for real.

use std::process::Stdio;
use std::sync::{Arc, Once};
use std::time::Duration;

use axum::{
    body::to_bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use ephemera_api::{
    Subscription, SubscriptionError, SubscriptionStatus, playback::PlaybackSession,
};
use ephemerad::recording::{
    AudioTrack, BroadcastId, ChatUpdate, ChatWriter, Fragment, FragmentId, Interval, Journal,
    ObservedEvent, Quality, Recording, Recovery, Source, SourceFragment, Video, source_snapshot,
};
use reqwest::Client;
use serde_json::json;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::{oneshot, watch};
use tokio::time::timeout;

use crate::{
    kick::{self, Broadcast, capture::Selection},
    subscriptions,
};

use super::{Playback, Seek, dash::Presentation};

#[derive(Clone)]
struct Feed {
    port: watch::Receiver<u16>,
    client: Client,
    directory: std::path::PathBuf,
    chat: Arc<Once>,
}

impl subscriptions::Feed for Feed {
    async fn discover(&self, channel: &str) -> Result<Option<Broadcast>, SubscriptionError> {
        let base = format!("http://127.0.0.1:{}", *self.port.borrow());
        let response = self
            .client
            .get(format!("{base}/status"))
            .send()
            .await
            .map_err(|_| SubscriptionError::Platform)?;
        if response.status() == 204 {
            return Ok(None);
        }
        let info = json!({
            "slug":channel, "id":42,
            "livestream":{"is_live":true, "vod_id":"fixture", "start_time":"2027-01-01 00:00:00"},
            "playback_url":format!("{base}/master.m3u8?private")
        });
        kick::broadcast(&info, channel).map_err(|_| SubscriptionError::Platform)
    }

    async fn check_media(&self, live: &Broadcast) -> Result<Option<Selection>, SubscriptionError> {
        self.chat.call_once(|| {
            let id = BroadcastId {
                platform: "kick".into(),
                id: live.id.clone(),
            };
            let mut writer = ChatWriter::open(&self.directory, &id).unwrap();
            // The video fixture begins 30 seconds into the broadcast. Give
            // each sender a distinct color observable in the Wayland output.
            let start = live.start_utc_us.unwrap() + 30 * SECOND;
            let message = |ms: i64, name: &str, color: &str, content: &str| ObservedEvent {
                platform_utc_us: Some(start + ms * 1000),
                event: serde_json::from_value(json!({
                    "event": "message", "id": name, "message_type": "message",
                    "author": { "id": ms, "username": name, "color": color,
                                "badges": [], "badges_v2": [] },
                    "content": content, "emotes": []
                }))
                .unwrap(),
            };
            writer
                .apply(vec![
                    ChatUpdate::Connected(start + SECOND),
                    ChatUpdate::Batch {
                        received_utc_us: start + 8 * SECOND,
                        from_history: false,
                        events: vec![
                            message(1250, "Neptune", "#49efff", "Made it just in time!"),
                            message(3750, "Solstice", "#ffe600", "Was that the same run?"),
                            ObservedEvent {
                                platform_utc_us: Some(start + 4500 * 1000),
                                event: serde_json::from_value(
                                    json!({"event":"delete","message_id":"Solstice"}),
                                )
                                .unwrap(),
                            },
                            message(5250, "Orchid", "#ff77ee", "Check out the replay"),
                            message(7500, "Juniper", "#adff44", "That was close!"),
                        ],
                    },
                ])
                .unwrap();
        });
        live.check_media(&self.client)
            .await
            .map(Some)
            .map_err(|_| SubscriptionError::Media)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn growing_source_dvr() {
    let dir = tempdir().unwrap();
    let (sender, port) = watch::channel(0);
    let (stop, stopped) = oneshot::channel();
    let feed = Feed {
        port,
        client: Client::builder().no_proxy().build().unwrap(),
        directory: dir.path().join("kick/fixture"),
        chat: Arc::new(Once::new()),
    };
    let (app, manage) =
        subscriptions::open(crate::storage::Storage::fixture(dir.path()), feed, stopped).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let manager = tokio::spawn(manage);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut player = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/dvr.py"))
        .arg(format!("http://{address}"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let result = timeout(Duration::from_secs(90), async {
        let mut out = BufReader::new(player.stdout.take().unwrap());
        let mut line = String::new();
        if out.read_line(&mut line).await.unwrap() > 0 {
            sender.send_replace(line.trim().parse().unwrap());
            player
                .stdin
                .take()
                .unwrap()
                .write_all(b"ready\n")
                .await
                .unwrap();
        }
        player.wait_with_output().await.unwrap()
    })
    .await
    .expect("DVR test timed out");
    stop.send(()).unwrap();
    manager.await.unwrap();
    server.abort();
    let report = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{report}");
    let recording = dir.path().join("kick/fixture");
    let source = recording.join("source");
    let expected = if std::env::var_os("EPHEMERA_DVR_CATCH_UP").is_some() {
        20
    } else {
        14 + 28
    };
    assert_eq!(std::fs::read_dir(&source).unwrap().count(), expected);
    for file in std::fs::read_dir(&source).unwrap() {
        assert_eq!(file.unwrap().path().extension().unwrap(), "ts");
    }
    for file in std::fs::read_dir(&recording).unwrap() {
        assert!(matches!(
            file.unwrap().file_name().to_str(),
            Some("journal.sqlite3" | "source")
        ));
    }
    eprintln!("{report}");
}

const SECOND: i64 = 1_000_000;

fn journal(root: &std::path::Path) -> Journal {
    let mut journal = Journal::create(
        &root.join("kick/test"),
        Recording {
            broadcast: BroadcastId {
                platform: "kick".into(),
                id: "test".into(),
            },
            platform_start_utc_us: 0,
            capture_start_utc_us: 80 * SECOND,
        },
    )
    .unwrap();
    journal.observe_channel("example").unwrap();
    journal
        .observe_window("video", None, "main", Some(0..100 * SECOND))
        .unwrap();
    journal
}

fn fragment(sequence: u64) -> Fragment {
    let source = Source::Live("test".into());
    Fragment {
        id: FragmentId {
            source: source.clone(),
            rendition: "original".into(),
            discontinuity: 0,
            sequence,
        },
        video: Video {
            codec: "h264".into(),
            width: 1920,
            height: 1080,
            fps_num: 60,
            fps_den: 1,
        },
        audio: vec![AudioTrack {
            source,
            id: "main".into(),
            language: Some("en-US".into()),
            role: "main".into(),
            codec: "aac".into(),
            channels: 2,
            sample_rate: 48000,
        }],
        first_pts: 6000,
        first_dts: Some(3000),
        ticks_per_second: 90000,
        quality: Quality::Source,
        needs_preroll: false,
    }
}

fn subscription() -> Subscription {
    Subscription {
        channel: "example".into(),
        enabled: true,
        status: SubscriptionStatus::Checking,
        broadcast_id: Some("test".into()),
        error: None,
        retry_after_seconds: None,
        capture: None,
        chat: None,
    }
}

#[tokio::test(start_paused = true)]
async fn live_gaps_wait_for_retries_but_release_on_timeout_or_finalization() {
    for stop in [false, true] {
        let dir = tempdir().unwrap();
        let mut journal = journal(dir.path());
        let mut save = |start: i64| {
            journal
                .save_source(
                    start * SECOND..(start + 2) * SECOND,
                    SourceFragment::Video(fragment(start as u64 / 2)),
                    b"video",
                )
                .unwrap();
        };
        let live = Subscription {
            status: SubscriptionStatus::Live,
            capture: Some(Default::default()),
            ..subscription()
        };
        let (updates, current) =
            watch::channel(subscriptions::Snapshot::from([("example".into(), live)]));
        let api = Playback::new(dir.path().to_owned(), current);
        save(0);
        let session = api.presentation("test".into()).unwrap();
        let refresh = || session.refresh(&api).unwrap();
        let windows = || refresh().session("id".into()).unwrap().windows;

        save(4);
        assert_eq!(windows().len(), 1);
        assert_eq!(windows()[0].playback_us, 0..2 * SECOND);
        assert!(refresh().manifest(0).unwrap().contains(r#"type="dynamic""#));
        tokio::time::advance(Duration::from_secs(7)).await;
        save(6);
        assert_eq!(windows().len(), 1);
        save(2);
        // The retry and a new, unrelated gap are seen in the same refresh.
        save(10);
        assert_eq!(windows()[0].playback_us, 0..8 * SECOND);
        let restored = refresh().segment(0, 0, 2).unwrap();
        assert_eq!(restored.segment.file.span.start, 2 * SECOND);

        // Two new holes. A fresh seek sees all the available video. The
        // original session must not reset its deadline on every write.
        assert_eq!(windows().len(), 1);
        tokio::time::advance(Duration::from_secs(14)).await;
        save(14);
        assert_eq!(windows().len(), 1);
        let fresh = api.presentation("test".into()).unwrap();
        let seek = fresh.refresh(&api).unwrap().session("id".into()).unwrap();
        assert_eq!(seek.windows.len(), 3);

        // Neither path changes the journal revision.
        if stop {
            updates.send_modify(|s| s.clear());
        } else {
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        let tail = windows();
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[0].playback_us, 0..8 * SECOND);
        assert_eq!(tail[1].playback_us, 10 * SECOND..12 * SECOND);
        assert_eq!(tail[2].playback_us, 14 * SECOND..16 * SECOND);
        let view = refresh();
        let first_mpd = view.manifest(0).unwrap();
        assert!(first_mpd.contains(r#"type="static""#));
        assert!(
            first_mpd.contains(r#"<Period id="0" start="PT0.000000S" duration="PT8.000000S">"#)
        );
        let tail_mpd = view.manifest(2).unwrap();
        assert_eq!(tail_mpd.contains(r#"type="dynamic""#), !stop);
        assert_eq!(
            tail_mpd.contains(r#"suggestedPresentationDelay="PT1.000000S""#),
            !stop
        );
        assert_eq!(
            tail_mpd.contains(r#"<Period id="2" start="PT0.000000S">"#),
            !stop
        );
        assert_eq!(
            tail_mpd.contains(r#"<Period id="2" start="PT0.000000S" duration="PT2.000000S">"#),
            stop
        );
    }
}

#[tokio::test(start_paused = true)]
async fn sessions_pin_numbering_across_backfill_boundary_correction_and_gaps() {
    let dir = tempdir().unwrap();
    let directory = dir.path().join("kick/test");
    let mut journal = journal(dir.path());
    let (updates, current) = watch::channel(subscriptions::Snapshot::new());
    let api = Playback::new(dir.path().to_owned(), current);
    let create = || {
        super::open(
            State(api.clone()),
            Path("test".into()),
            Query(Seek { revision: None }),
        )
    };
    assert_eq!(create().await.unwrap_err(), StatusCode::CONFLICT);
    journal
        .save_source(
            80 * SECOND..82 * SECOND + 333,
            SourceFragment::Video(fragment(40)),
            b"first",
        )
        .unwrap();
    updates.send_modify(|s| {
        s.insert("example".into(), subscription());
    });
    assert_eq!(create().await.unwrap_err(), StatusCode::SERVICE_UNAVAILABLE);
    updates.send_modify(|s| s.get_mut("example").unwrap().capture = Some(Default::default()));
    let response = create().await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let data = to_bytes(response.into_body(), 8192).await.unwrap();
    let session: PlaybackSession = serde_json::from_slice(&data).unwrap();
    let pinned = api.lease(&session.id).unwrap();
    let cursor = pinned.refresh(&api).unwrap().cursor(true);
    assert!(
        source_snapshot(&directory, &pinned.broadcast, cursor)
            .unwrap()
            .is_none()
    );

    for start in [12, 78, 82, 88, 90] {
        let mut media = fragment(start as u64 / 2);
        media.id.discontinuity = u64::from(start == 90);
        journal
            .save_source(
                start * SECOND..(start + 2) * SECOND,
                SourceFragment::Video(media),
                b"other",
            )
            .unwrap();
    }
    journal
        .insert(&Interval {
            broadcast_us: 84 * SECOND..86 * SECOND,
            fragment: None,
            recovery: Recovery::Irrecoverable,
        })
        .unwrap();
    // The tail query leaves the distant backfill to a fresh session.
    let tail = source_snapshot(&directory, &pinned.broadcast, cursor)
        .unwrap()
        .unwrap();
    assert!(!tail.video.contains_key(&(12 * SECOND)));
    updates.send_modify(|s| s.clear());
    {
        let view = pinned.refresh(&api).unwrap();
        let detail = view.detail();
        assert!(!detail.recording.growing);
        assert_eq!(detail.ranges.len(), 3);
        assert_eq!(detail.ranges[0].broadcast_us, 80 * SECOND..84 * SECOND);
        assert_eq!(detail.ranges[0].playback_us, 0..4 * SECOND);
        assert_eq!(detail.ranges[1].skipped_before_us, 2 * SECOND);
        assert_eq!(detail.ranges[1].playback_us, 6 * SECOND..8 * SECOND);
        assert_eq!(detail.ranges[2].playback_us, 8 * SECOND..10 * SECOND);
        assert_eq!(detail.audio[0].broadcast_us[0], 80 * SECOND..84 * SECOND);
        assert_eq!(
            view.segment(0, 0, 1)
                .unwrap()
                .segment
                .file
                .read(&directory)
                .unwrap(),
            b"first"
        );
        assert_eq!(
            view.segment(0, 0, 2).unwrap().segment.file.span.start,
            82 * SECOND
        );
        assert!(view.segment(0, 0, 3).is_none());
        let windows = view.session(session.id.clone()).unwrap().windows;
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[1].playback_us, 6 * SECOND..10 * SECOND);
        let manifest = view.manifest(1).unwrap();
        assert!(manifest.contains(r#"mediaPresentationDuration="PT4.000000S""#));
        assert_eq!(manifest.matches("<Period ").count(), 2);
    }
    let fresh = super::detail(State(api.clone()), Path("test".into()))
        .await
        .unwrap();
    assert_eq!(fresh.ranges, journal.timeline().unwrap().ranges());
    assert_eq!(fresh.ranges[0].broadcast_us.start, 12 * SECOND);

    // A request after a same-length replacement must never return new bytes
    // or start FFmpeg with a file that no longer matches its original digest.
    std::fs::write(directory.join("source/video-80000000.ts"), b"other").unwrap();
    let result = super::media(
        State(api.clone()),
        Path((session.id.clone(), 0, 0, "1.m4s".into())),
        Default::default(),
    )
    .await;
    assert_eq!(result.unwrap_err(), StatusCode::GONE);
    tokio::time::advance(super::IDLE - Duration::from_secs(1)).await;
    assert!(api.lease(&session.id).is_ok());
    tokio::time::advance(super::IDLE).await;
    assert!(matches!(api.lease(&session.id), Err(StatusCode::GONE)));
    api.expire();
    assert!(api.sessions.lock().unwrap().is_empty());
}

#[test]
fn only_advertise_available_audio_and_independent_video() {
    let dir = tempdir().unwrap();
    let mut journal = journal(dir.path());
    for sequence in 0..5 {
        let mut media = fragment(sequence);
        match sequence {
            1 => media.audio.clear(),
            2 => media.needs_preroll = true,
            3 => media.video.codec = "unsupported".into(),
            4 => media.audio[0].codec = "unsupported".into(),
            _ => {}
        }
        let start = sequence as i64 * 2 * SECOND;
        journal
            .save_source(
                start..start + 2 * SECOND,
                SourceFragment::Video(media),
                b"source",
            )
            .unwrap();
    }
    let snapshot = source_snapshot(
        &dir.path().join("kick/test"),
        &journal.recording().broadcast,
        None,
    )
    .unwrap()
    .unwrap();
    let view = Presentation::new(snapshot);
    let detail = view.detail();
    assert_eq!(detail.ranges.len(), 2);
    assert_eq!(detail.ranges[0].broadcast_us, 0..4 * SECOND);
    assert_eq!(detail.ranges[1].playback_us, 8 * SECOND..10 * SECOND);
    assert_eq!(detail.audio[0].broadcast_us[0], 0..2 * SECOND);
    assert!(detail.audio[0].playable && !detail.audio[1].playable);
    let manifest = view.manifest(0).unwrap() + &view.manifest(1).unwrap();
    assert_eq!(manifest.matches("<S ").count(), 1);
    assert_eq!(manifest.matches(r#"contentType="audio""#).count(), 1);
    assert!(view.segment(0, 1, 2).is_none());
    assert!(view.segment(1, 1, 1).is_none());
}

#[tokio::test(start_paused = true)]
async fn storage_retains_the_session_and_its_last_outstanding_request() {
    use crate::storage::{Policy, Storage};
    use ephemera_api::storage::Retention;
    use ephemerad::recording::finish_recording;

    let dir = tempdir().unwrap();
    let directory = dir.path().join("kick/test");
    let mut journal = journal(dir.path());
    journal
        .save_source(
            0..2 * SECOND,
            SourceFragment::Video(fragment(0)),
            b"pinned media",
        )
        .unwrap();
    finish_recording(&directory, &journal.recording().broadcast, 100 * SECOND).unwrap();
    drop(journal);
    let storage = Storage::new(
        dir.path().to_owned(),
        Policy {
            completed_target_bytes: 0,
            retention: Retention::DeleteOldest,
            ..Policy::default()
        },
    )
    .unwrap();
    let (_updates, current) = watch::channel(subscriptions::Snapshot::new());
    let api = Playback::new(dir.path().to_owned(), current);
    let response = super::open(
        State(api.clone()),
        Path("test".into()),
        Query(Seek { revision: None }),
    )
    .await
    .unwrap();
    let data = to_bytes(response.into_body(), 8192).await.unwrap();
    let session: PlaybackSession = serde_json::from_slice(&data).unwrap();
    storage.maintain().unwrap();
    let media = directory.join("source/video-0.ts");
    assert_eq!(std::fs::read(&media).unwrap(), b"pinned media");
    let request = api.lease(&session.id).unwrap();
    tokio::time::advance(super::IDLE).await;
    api.expire();
    assert!(matches!(api.lease(&session.id), Err(StatusCode::GONE)));
    storage.maintain().unwrap();
    let report = storage.status().unwrap();
    assert_eq!(report.in_use_bytes, report.completed_bytes);
    assert!(report.completed_bytes >= 12);
    assert!(media.is_file());
    drop(request);
    storage.maintain().unwrap();
    assert!(!directory.exists());
    assert_eq!(storage.status().unwrap().completed_bytes, 0);
}
