//! The real monitor, HTTP reader, ffprobe and disk writer, with a local
//! scripted Kick feed. Nothing in these tests needs a login or live stream.

use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ephemera_api::SubscriptionError;
use ephemerad::recording::{AudioFragment, BroadcastId, Journal, Quality, Source};
use reqwest::Client;
use serde_json::json;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::timeout;

use super::{Snapshot, initial, monitor};
use crate::kick::{self, Broadcast, capture::Selection};

fn fixture(video: Option<&str>) -> Vec<u8> {
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg.args([
        "-nostdin",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=48000:cl=stereo",
    ]);
    if let Some(size) = video {
        ffmpeg.args([
            "-f",
            "lavfi",
            "-i",
            &format!("color=s={size}:r=60"),
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads",
            "1",
        ]);
    } else {
        ffmpeg.args(["-t", "1"]);
    }
    let result = ffmpeg
        .args(["-c:a", "aac", "-f", "mpegts", "pipe:1"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

struct Server {
    video: Vec<u8>,
    fallback: Vec<u8>,
    audio: Vec<u8>,
    requests: Mutex<Vec<String>>,
    advanced: watch::Sender<bool>,
}

// A relative URL inherits the channel and token generation from its master.
// The old generation fails even if polled repeatedly with the old URL.
impl Server {
    fn response(&self, path: &str) -> (u16, Vec<u8>, bool) {
        let mut log = self.requests.lock().unwrap();
        log.push(path.into());
        let attempts = log.iter().filter(|s| *s == path).count();
        let parts: Vec<_> = path.split('/').collect();
        let [_, channel, generation, file] = parts[..] else {
            panic!("unexpected route")
        };
        let lower = channel == "fallback" && generation != "0";
        let mut truncated = false;
        let bytes = match file {
            "master.m3u8" => {
                let mut body = String::from("#EXTM3U\n");
                if channel == "drop" {
                    body.push_str(r#"#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="mix",NAME="main",LANGUAGE="en",DEFAULT=YES
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="mix",NAME="commentary",LANGUAGE="es",URI="es.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="other",NAME="commentary",LANGUAGE="es",URI="es.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="mix",NAME="description",LANGUAGE="de",URI="de.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="mix",NAME="unsupported",URI="https://invalid.example/secret"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="mix",NAME="missing mux",LANGUAGE="pt"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="other",NAME="video alias",URI="lower.m3u8"
"#);
                }
                if !lower {
                    body.push_str("#EXT-X-STREAM-INF:BANDWIDTH=200000,RESOLUTION=320x180,FRAME-RATE=60,AUDIO=\"mix\"\nsource.m3u8\n");
                }
                body.push_str("#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=160x90,FRAME-RATE=60\nlower.m3u8\n");
                body.into_bytes()
            }
            "source.m3u8" | "lower.m3u8" => {
                if channel == "expired" && generation == "0" && attempts > 1 {
                    return (403, Vec::new(), false);
                }
                if channel == "drop" && attempts == 3 { self.advanced.send_replace(true); }
                let shifted = channel == "drop" && (attempts > 1 || generation != "0");
                let first = if lower || shifted { 4 } else { 0 };
                let last = if lower || shifted { 5 } else if channel == "drop" { 4 } else { 2 };
                let epoch = if first == 0 { 7 } else { 8 };
                let mut body = format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{}\n#EXT-X-DISCONTINUITY-SEQUENCE:{epoch}\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:{:02}Z\n", 40 + first, 2 * first);
                for i in first..=last {
                    if i == 2 { body.push_str("#EXT-X-DISCONTINUITY\n"); }
                    body.push_str(&format!("#EXTINF:2.000,\n{i}.ts?private\n"));
                }
                body.into_bytes()
            }
            "es.m3u8" | "de.m3u8" => format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:91\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:01.250Z\n#EXTINF:1,\n{file}-1.ts\n#EXTINF:1,\n{file}-2.ts\n"
            ).into_bytes(),
            _ if file.contains(".m3u8-") => self.audio.clone(),
            "1.ts" if channel == "expired" && generation == "0" => return (403, Vec::new(), false),
            "1.ts" if channel == "fallback" => {
                // Correct HTTP length and whole TS packets, but only half
                // the advertised media duration. It must remain a gap.
                self.video[..self.video.len() / 376 * 188].to_vec()
            }
            _ if lower => self.fallback.clone(),
            _ => {
                truncated = channel == "drop" && file == "1.ts" && attempts == 1;
                self.video.clone()
            }
        };
        (200, bytes, truncated)
    }

    async fn serve(self: Arc<Self>, listener: TcpListener) {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let server = self.clone();
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    if socket.read_line(&mut request).await.unwrap_or_default() == 0 {
                        return;
                    }
                }
                let url = request.split_whitespace().nth(1).unwrap();
                let path = url.split('?').next().unwrap();
                let (status, mut bytes, truncated) = server.response(path);
                // Hold the live edge and oldest reads until the initial
                // window has moved on. Two issued URLs are still queued.
                if path.starts_with("/drop/0/") && path.ends_with(".ts") && !truncated {
                    let _ = server
                        .advanced
                        .subscribe()
                        .wait_for(|advanced| *advanced)
                        .await;
                }
                let header = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                if truncated {
                    bytes.truncate(bytes.len() / 2);
                }
                if socket.write_all(header.as_bytes()).await.is_ok() {
                    let _ = socket.write_all(&bytes).await;
                }
            });
        }
    }
}

struct Feed {
    client: Client,
    origin: String,
    generation: std::sync::atomic::AtomicUsize,
}

impl monitor::Feed for Feed {
    async fn discover(&self, channel: &str) -> Result<Option<Broadcast>, SubscriptionError> {
        let generation = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let info = json!({
            "slug": channel, "id": 42,
            "livestream": {"is_live":true,"vod_id":channel,"start_time":"2026-01-01 00:00:00"},
            "playback_url": format!("{}/{channel}/{generation}/master.m3u8?private", self.origin)
        });
        Ok(kick::broadcast(&info, channel).unwrap())
    }

    async fn check_media(&self, live: &Broadcast) -> Result<Option<Selection>, SubscriptionError> {
        live.check_media(&self.client)
            .await
            .map(Some)
            .map_err(|_| SubscriptionError::Media)
    }
}

#[tokio::test]
async fn stopping_during_a_stalled_body_releases_the_recording_and_cancels_the_request() {
    let dir = tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (received, stalled) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        for body in [
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=320x180\nmedia.m3u8\n",
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\n#EXTINF:2,\nstall.ts\n",
            "",
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(socket.read_line(&mut request).await.unwrap(), 0);
            }
            if body.is_empty() {
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 188\r\n\r\nG")
                    .await
                    .unwrap();
                received.send(()).unwrap();
                assert_eq!(socket.read_line(&mut request).await.unwrap(), 0);
                return;
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let (updates, _view) =
        watch::channel(Snapshot::from([("stall".into(), initial("stall", true))]));
    let feed = Feed {
        client: Client::builder().no_proxy().build().unwrap(),
        origin,
        generation: Default::default(),
    };
    let worker = monitor::start(
        "stall".into(),
        crate::storage::Storage::fixture(dir.path()),
        feed,
        updates,
    );
    timeout(Duration::from_secs(5), stalled)
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(2), async {
        worker.stop().await;
        server.await.unwrap();
    })
    .await
    .unwrap();
    let path = dir.path().join("kick/stall");
    fs::File::open(&path).unwrap().try_lock().unwrap();
    assert_eq!(fs::read_dir(path.join("source")).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_recordings_survive_disconnect_expiry_and_quality_loss() {
    let dir = tempdir().unwrap();
    let server = Arc::new(Server {
        video: fixture(Some("320x180")),
        fallback: fixture(Some("160x90")),
        audio: fixture(None),
        requests: Mutex::new(Vec::new()),
        advanced: watch::channel(false).0,
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(server.clone().serve(listener));
    let channels = ["drop", "expired", "fallback"];
    let state: Snapshot = channels
        .iter()
        .map(|c| (c.to_string(), initial(c, true)))
        .collect();
    let (updates, mut view) = watch::channel(state);
    let mut workers = Vec::new();
    let storage = crate::storage::Storage::fixture(dir.path());
    for channel in channels {
        let feed = Feed {
            client: Client::builder().no_proxy().build().unwrap(),
            origin: origin.clone(),
            generation: Default::default(),
        };
        workers.push(monitor::start(
            channel.into(),
            storage.clone(),
            feed,
            updates.clone(),
        ));
    }
    let completed = timeout(
        Duration::from_secs(16),
        view.wait_for(|rows| {
            rows["drop"].capture.as_ref().is_some_and(|s| {
                s.video_fragments == 6 && s.audio_fragments == 4 && s.unavailable_audio == 3
            }) && rows["expired"]
                .capture
                .as_ref()
                .is_some_and(|s| s.video_fragments == 3)
                && rows["fallback"]
                    .capture
                    .as_ref()
                    .is_some_and(|s| s.video_fragments == 4)
        }),
    )
    .await
    .is_ok();
    let usage = storage.status().unwrap();
    for worker in workers {
        worker.stop().await;
    }
    assert_eq!(usage.filesystems[0].forecast_bytes, 10_800_000_000);
    assert!(usage.active_bytes > 0);
    assert_eq!(usage.completed_bytes, 0);
    task.abort();
    let view = view.borrow();
    assert!(completed, "{:?}", *view);
    assert!(!serde_json::to_string(&*view).unwrap().contains("private"));
    assert_eq!(view["drop"].capture.as_ref().unwrap().audio_gap_us, 0);
    assert_eq!(view["expired"].capture.as_ref().unwrap().video_gap_us, 0);
    let fallback = view["fallback"].capture.as_ref().unwrap();
    assert_eq!(
        (fallback.video_gap_us, fallback.degraded_fragments),
        (4_000_000, 2)
    );

    let requests = server.requests.lock().unwrap();
    let count = |path: &str| requests.iter().filter(|s| *s == path).count();
    assert_eq!(count("/drop/0/1.ts"), 2);
    assert_eq!(count("/expired/0/0.ts") + count("/expired/1/0.ts"), 1);
    assert_eq!(count("/expired/1/1.ts"), 1);
    assert!(
        requests
            .iter()
            .filter(|s| s.ends_with("lower.m3u8"))
            .all(|s| s.starts_with("/fallback/1/"))
    );
    for channel in channels {
        let path = dir.path().join("kick").join(channel);
        let identity = BroadcastId {
            platform: "kick".into(),
            id: channel.into(),
        };
        let mut journal = Journal::open(&path, &identity).unwrap();
        journal.reconcile_sources().unwrap();
        assert_eq!(
            journal.capture_status().unwrap(),
            *view[channel].capture.as_ref().unwrap()
        );
        let timeline = journal.timeline().unwrap();
        let intervals = timeline.intervals();
        assert_eq!(intervals[0].fragment.as_ref().unwrap().id.discontinuity, 7);
        for interval in intervals {
            let start = interval.broadcast_us.start;
            let f = interval.fragment.as_ref().unwrap();
            assert_eq!(f.audio.len(), 1);
            assert_eq!(f.id.source, Source::Live(channel.into()));
            assert_eq!(
                (f.ticks_per_second, f.video.fps_num, f.video.fps_den),
                (90_000, 60, 1)
            );
            let lower = channel == "fallback" && start >= 8_000_000;
            assert_eq!(f.quality == Quality::Degraded, lower);
            let expected = if lower {
                &server.fallback
            } else {
                &server.video
            };
            assert_eq!(
                &fs::read(path.join(format!("source/video-{start}.ts"))).unwrap(),
                expected
            );
        }
        if channel == "fallback" {
            assert_eq!(timeline.ranges().len(), 3);
            assert!(timeline.playback_at_broadcast(3_000_000).is_none());
            assert_eq!(timeline.playback_at_broadcast(9_000_000), Some(9_000_000));
        }
        if channel == "drop" {
            let f = intervals[2].fragment.as_ref().unwrap();
            assert_eq!((f.id.sequence, f.id.discontinuity), (42, 8));
            assert_eq!(f.audio[0].language.as_deref(), Some("en"));
            let db = rusqlite::Connection::open(path.join("journal.sqlite3")).unwrap();
            let mut stmt = db
                .prepare("SELECT track,start_us,audio FROM source_files WHERE audio IS NOT NULL")
                .unwrap();
            let mut rows = stmt.query([]).unwrap();
            let mut languages = BTreeMap::new();
            while let Some(row) = rows.next().unwrap() {
                let track: String = row.get(0).unwrap();
                let start: i64 = row.get(1).unwrap();
                let meta: AudioFragment =
                    serde_json::from_str(row.get_ref(2).unwrap().as_str().unwrap()).unwrap();
                assert_eq!(meta.id.rendition, track);
                assert_eq!(meta.id.sequence, if start == 1_250_000 { 91 } else { 92 });
                let language = meta.tracks[0].language.as_deref().unwrap();
                languages.insert(language.to_owned(), meta.tracks[0].role.clone());
                assert_eq!(
                    fs::read(path.join(format!("source/{track}-{start}.ts"))).unwrap(),
                    server.audio
                );
            }
            assert_eq!(
                languages,
                BTreeMap::from([
                    ("de".into(), "description".into()),
                    ("es".into(), "commentary".into())
                ])
            );
        }
        let raw = fs::read(path.join("journal.sqlite3")).unwrap();
        for secret in ["private", "127.0.0.1", "invalid.example"] {
            assert!(
                !raw.windows(secret.len())
                    .any(|part| part == secret.as_bytes())
            );
        }
    }
}

#[tokio::test]
async fn disk_fills_mid_download_then_recovers_the_live_window() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempdir().unwrap();
    let server = Arc::new(Server {
        video: fixture(Some("320x180")),
        fallback: vec![],
        audio: vec![],
        requests: Mutex::new(vec![]),
        advanced: watch::channel(false).0,
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let feed = Feed {
        client: Client::builder().no_proxy().build().unwrap(),
        origin: format!("http://{}", listener.local_addr().unwrap()),
        generation: Default::default(),
    };
    let task = tokio::spawn(server.clone().serve(listener));
    let blocked = Arc::new(AtomicBool::new(true));
    let mut storage = crate::storage::Storage::fixture(dir.path());
    let flag = blocked.clone();
    Arc::get_mut(&mut storage).unwrap().free = Some(Box::new(move || {
        if flag.load(Ordering::Relaxed)
            && server
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.ends_with(".ts"))
        {
            0
        } else {
            12_000_000_000
        }
    }));
    let (updates, mut view) =
        watch::channel(Snapshot::from([("full".to_owned(), initial("full", true))]));
    let worker = monitor::start("full".to_owned(), storage.clone(), feed, updates);
    timeout(
        Duration::from_secs(8),
        view.wait_for(|rows| rows["full"].error == Some(SubscriptionError::Space)),
    )
    .await
    .unwrap()
    .unwrap();
    let directory = dir.path().join("kick/full");
    assert_eq!(directory.join("source").read_dir().unwrap().count(), 0);
    let db = rusqlite::Connection::open(directory.join("journal.sqlite3")).unwrap();
    let gaps = || {
        db.query_row(
            "SELECT coalesce(sum(end_us - start_us), 0) FROM source_gaps",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(gaps(), 6_000_000);
    assert!(
        storage.status().unwrap().interruptions[0]
            .end_utc_us
            .is_none()
    );
    blocked.store(false, Ordering::Relaxed);
    timeout(
        Duration::from_secs(10),
        view.wait_for(|rows| {
            rows["full"]
                .capture
                .as_ref()
                .is_some_and(|s| s.video_fragments == 3)
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(gaps(), 0);
    let report = storage.status().unwrap();
    assert!(report.interruptions[0].end_utc_us.is_some());
    assert!(report.active_bytes > 0);
    worker.stop().await;
    task.abort();
}
