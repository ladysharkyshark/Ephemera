use std::fs::{self, File};
use std::path::Path;
use std::time::Duration;

use ephemera_api::{Subscription, SubscriptionError, SubscriptionStatus};
use ephemerad::recording::{BroadcastId, Journal, Recording};
use serde_json::json;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, timeout};

use super::{Snapshot, initial, monitor, open, store};
use crate::kick::{self, Broadcast};

type Observation = Result<Option<Broadcast>, SubscriptionError>;
type Poll = oneshot::Sender<Observation>;

/// Hold each lookup until the test supplies a platform response. The worker
/// still drives all scheduling, journal and status updates.
#[derive(Clone)]
struct Script(mpsc::UnboundedSender<Poll>);

impl monitor::Feed for Script {
    async fn discover(&self, _: &str) -> Observation {
        let (send, reply) = oneshot::channel();
        self.0.send(send).unwrap();
        reply.await.unwrap()
    }

    async fn check_media(
        &self,
        live: &Broadcast,
    ) -> Result<Option<kick::capture::Selection>, SubscriptionError> {
        if live.id == "expired" {
            return Err(SubscriptionError::Media);
        }
        Ok(None)
    }
}

fn live(id: &str) -> Observation {
    let info = json!({
        "slug": "example", "id": 42,
        "livestream": {"is_live": true, "vod_id": id, "start_time": "2026-12-31 20:00:00"},
        "playback_url": "https://test.playback.live-video.net/live.m3u8?private"
    });
    Ok(kick::broadcast(&info, "example").unwrap())
}

fn recording(root: &Path, id: &str) -> Recording {
    let identity = BroadcastId {
        platform: "kick".into(),
        id: id.into(),
    };
    let journal = Journal::open(&root.join("kick").join(id), &identity).unwrap();
    journal.recording().clone()
}

#[tokio::test]
async fn edits_stop_pending_lookups_before_acknowledgement() {
    let dir = tempdir().unwrap();
    let (send, mut polls) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel();
    let (app, manage) = open(
        crate::storage::Storage::fixture(dir.path()),
        Script(send),
        stopped,
    )
    .unwrap();
    let manager = tokio::spawn(manage);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let collection = format!("http://{address}/subscriptions");
    let item = format!("{collection}/kick/example");
    let request = async |builder: reqwest::RequestBuilder, payload: serde_json::Value| {
        builder
            .header("content-type", "application/json")
            .body(payload.to_string())
            .send()
            .await
            .unwrap()
            .status()
    };
    assert_eq!(
        request(
            client.post(&collection),
            json!({"url":"https://kick.com/example"})
        )
        .await,
        201
    );
    let pending = timeout(Duration::from_secs(3), polls.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        request(client.patch(&item), json!({"enabled":true})).await,
        200
    );
    assert!(
        !pending.is_closed(),
        "idempotent edit restarted the monitor"
    );
    assert_eq!(
        request(client.patch(&item), json!({"enabled":false})).await,
        200
    );
    assert!(pending.send(live("late")).is_err());
    assert!(!store::load(dir.path()).unwrap()["example"]);
    assert_eq!(
        request(client.patch(&item), json!({"enabled":true})).await,
        200
    );
    let pending = timeout(Duration::from_secs(3), polls.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(store::load(dir.path()).unwrap()["example"]);
    assert_eq!(client.delete(item).send().await.unwrap().status(), 204);
    assert!(pending.send(live("late")).is_err());
    assert!(store::load(dir.path()).unwrap().is_empty());
    assert!(!dir.path().join("kick").exists());
    stop.send(()).unwrap();
    manager.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn restart_while_live_reopens_the_journal_without_a_connected_client() {
    let dir = tempdir().unwrap();
    let settings = [("example".to_owned(), true)].into();
    store::save(dir.path(), &settings).unwrap();
    let mut first = None;
    for _ in 0..2 {
        let (send, mut polls) = mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel();
        let (app, manage) = open(
            crate::storage::Storage::fixture(dir.path()),
            Script(send),
            stopped,
        )
        .unwrap();
        let manager = tokio::spawn(manage);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // There are no HTTP clients when the daemon starts the recorder.
        let poll = timeout(Duration::from_secs(3), polls.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(poll.send(live("same")).is_ok());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut events = client
            .get(format!("http://{address}/events"))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .unwrap();
        let mut body = String::new();
        loop {
            let chunk = events.chunk().await.unwrap().unwrap();
            body.push_str(std::str::from_utf8(&chunk).unwrap());
            if body.ends_with("\n\n") && body.contains("\"live\"") {
                break;
            }
        }
        assert!(body.contains("event: subscriptions"));
        assert!(!body.contains("private"));
        let data = body
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        let rows: Vec<Subscription> = serde_json::from_str(data).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].broadcast_id.as_deref(), Some("same"));
        drop(events);
        drop(client);

        let record = recording(dir.path(), "same");
        assert_eq!(record, *first.get_or_insert_with(|| record.clone()));
        let probe = File::open(dir.path().join("kick/same")).unwrap();
        assert!(probe.try_lock().is_err());
        stop.send(()).unwrap();
        timeout(Duration::from_secs(3), manager)
            .await
            .unwrap()
            .unwrap();
        probe.try_lock().unwrap();
        server.abort();
        assert_eq!(store::load(dir.path()).unwrap(), settings);
    }
}

#[tokio::test(start_paused = true)]
async fn interrupted_journal_creation_recovers_but_an_incompatible_file_is_preserved() {
    let dir = tempdir().unwrap();
    let fresh = dir.path().join("kick/new");
    let foreign = dir.path().join("kick/foreign");
    fs::create_dir_all(&fresh).unwrap();
    fs::create_dir_all(&foreign).unwrap();
    File::create_new(fresh.join("journal.sqlite3")).unwrap();
    let db = rusqlite::Connection::open(foreign.join("journal.sqlite3")).unwrap();
    db.pragma_update(None, "user_version", 6).unwrap();
    let (send, mut polls) = mpsc::unbounded_channel();
    let (updates, view) = watch::channel(Snapshot::from([(
        "example".into(),
        initial("example", true),
    )]));
    let worker = monitor::start(
        "example".into(),
        crate::storage::Storage::fixture(dir.path()),
        Script(send),
        updates,
    );
    assert!(polls.recv().await.unwrap().send(live("new")).is_ok());
    let change = polls.recv().await.unwrap();
    assert_eq!(view.borrow()["example"].status, SubscriptionStatus::Live);
    assert_eq!(recording(dir.path(), "new").broadcast.id, "new");
    assert!(change.send(live("foreign")).is_ok());
    let _retry = polls.recv().await.unwrap();
    assert_eq!(
        view.borrow()["example"].error,
        Some(SubscriptionError::Storage)
    );
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        6
    );
    worker.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_second_channel_cannot_start_another_recorder_for_the_same_id() {
    let dir = tempdir().unwrap();
    let (send, mut polls) = mpsc::unbounded_channel();
    let (updates, view) = watch::channel(Snapshot::from([
        ("first".into(), initial("first", true)),
        ("second".into(), initial("second", true)),
    ]));
    let first = monitor::start(
        "first".into(),
        crate::storage::Storage::fixture(dir.path()),
        Script(send.clone()),
        updates.clone(),
    );
    assert!(polls.recv().await.unwrap().send(live("same")).is_ok());
    let first_poll = polls.recv().await.unwrap();
    assert_eq!(view.borrow()["first"].status, SubscriptionStatus::Live);
    let second = monitor::start(
        "second".into(),
        crate::storage::Storage::fixture(dir.path()),
        Script(send),
        updates,
    );
    assert!(polls.recv().await.unwrap().send(live("same")).is_ok());
    let retry = polls.recv().await.unwrap();
    assert_eq!(view.borrow()["second"].status, SubscriptionStatus::Retrying);
    assert_eq!(view.borrow()["second"].broadcast_id, None);
    first.stop().await;
    assert!(first_poll.is_closed());
    assert!(retry.send(live("same")).is_ok());
    let _next = polls.recv().await.unwrap();
    assert_eq!(view.borrow()["second"].status, SubscriptionStatus::Live);
    second.stop().await;
}

#[tokio::test(start_paused = true)]
async fn polling_backs_off_to_a_limit_and_resets_after_success() {
    let dir = tempdir().unwrap();
    let (send, mut polls) = mpsc::unbounded_channel();
    let (updates, view) = watch::channel(Snapshot::from([(
        "example".into(),
        initial("example", true),
    )]));
    let worker = monitor::start(
        "example".into(),
        crate::storage::Storage::fixture(dir.path()),
        Script(send),
        updates,
    );
    let mut request = polls.recv().await.unwrap();
    for seconds in [5, 10, 20, 40, 80, 160, 300, 300, 15, 5] {
        let started = Instant::now();
        let offline = seconds == 15;
        let answer = if offline {
            Ok(None)
        } else {
            Err(SubscriptionError::Platform)
        };
        assert!(request.send(answer).is_ok());
        request = polls.recv().await.unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(seconds));
        let state = &view.borrow()["example"];
        if offline {
            assert_eq!(state.status, SubscriptionStatus::Offline);
            assert_eq!(state.retry_after_seconds, None);
        } else {
            assert_eq!(state.status, SubscriptionStatus::Retrying);
            assert_eq!(state.error, Some(SubscriptionError::Platform));
            assert_eq!(state.retry_after_seconds, Some(seconds));
        }
    }
    worker.stop().await;
    assert!(request.is_closed());
    assert!(!dir.path().join("kick").exists());
}

#[tokio::test(start_paused = true)]
async fn duplicate_live_outage_reconnect_and_rollover_share_only_the_right_journal() {
    let dir = tempdir().unwrap();
    let (send, mut polls) = mpsc::unbounded_channel();
    let (updates, mut view) = watch::channel(Snapshot::from([(
        "example".into(),
        initial("example", true),
    )]));
    let worker = monitor::start(
        "example".into(),
        crate::storage::Storage::fixture(dir.path()),
        Script(send),
        updates,
    );
    let first = dir.path().join("kick/first");
    let mut request = polls.recv().await.unwrap();
    assert!(request.send(live("first")).is_ok());
    request = polls.recv().await.unwrap();
    assert_eq!(
        view.borrow_and_update()["example"].status,
        SubscriptionStatus::Live
    );
    let original = recording(dir.path(), "first");
    let other = File::open(&first).unwrap();
    assert!(other.try_lock().is_err());

    assert!(request.send(live("first")).is_ok());
    request = polls.recv().await.unwrap();
    assert!(!view.has_changed().unwrap());
    assert!(request.send(Err(SubscriptionError::Platform)).is_ok());
    request = polls.recv().await.unwrap();
    assert_eq!(
        view.borrow()["example"].status,
        SubscriptionStatus::Retrying
    );
    assert_eq!(
        view.borrow()["example"].broadcast_id.as_deref(),
        Some("first")
    );
    assert!(other.try_lock().is_err());

    assert!(request.send(live("first")).is_ok());
    request = polls.recv().await.unwrap();
    assert_eq!(recording(dir.path(), "first"), original);
    assert_eq!(view.borrow()["example"].status, SubscriptionStatus::Live);
    assert!(request.send(live("second")).is_ok());
    request = polls.recv().await.unwrap();
    other.try_lock().unwrap();
    drop(other);
    assert_eq!(
        view.borrow()["example"].broadcast_id.as_deref(),
        Some("second")
    );
    assert_eq!(recording(dir.path(), "second").broadcast.id, "second");
    assert!(request.send(Ok(None)).is_ok());
    request = polls.recv().await.unwrap();
    assert_eq!(view.borrow()["example"].status, SubscriptionStatus::Offline);
    assert_eq!(view.borrow()["example"].broadcast_id, None);

    assert!(request.send(live("first")).is_ok());
    request = polls.recv().await.unwrap();
    assert_eq!(recording(dir.path(), "first"), original);
    assert!(request.send(live("expired")).is_ok());
    let _pending = polls.recv().await.unwrap();
    assert_eq!(
        view.borrow()["example"].error,
        Some(SubscriptionError::Media)
    );
    assert!(
        !serde_json::to_string(&*view.borrow())
            .unwrap()
            .contains("private")
    );
    worker.stop().await;
}

#[tokio::test(start_paused = true)]
async fn storage_pressure_blocks_a_new_broadcast_reports_the_interval_and_recovers() {
    use crate::storage::Storage;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    let dir = tempdir().unwrap();
    let available = Arc::new(AtomicU64::new(0));
    let free = available.clone();
    let mut storage = Storage::fixture(dir.path());
    Arc::get_mut(&mut storage).unwrap().free = Some(Box::new(move || free.load(Ordering::Relaxed)));
    let (send, mut polls) = mpsc::unbounded_channel();
    let (updates, view) = watch::channel(Snapshot::from([(
        "example".into(),
        initial("example", true),
    )]));
    let worker = monitor::start("example".into(), storage.clone(), Script(send), updates);
    let mut poll = polls.recv().await.unwrap();
    for _ in 0..2 {
        assert!(poll.send(live("incoming")).is_ok());
        poll = polls.recv().await.unwrap();
        assert_eq!(
            view.borrow()["example"].error,
            Some(SubscriptionError::Space)
        );
        assert!(!dir.path().join("kick/incoming").exists());
        let status = storage.status().unwrap();
        assert_eq!(status.interruptions.len(), 1);
        assert_eq!(status.waiting_bytes, 3_600_000_000);
        assert_eq!(status.interruptions[0].broadcast_id, "incoming");
        assert_eq!(status.interruptions[0].end_utc_us, None);
    }
    available.store(10_000_000_000, Ordering::Relaxed);
    assert!(poll.send(live("incoming")).is_ok());
    let poll = polls.recv().await.unwrap();
    assert_eq!(view.borrow()["example"].status, SubscriptionStatus::Live);
    let status = storage.status().unwrap();
    let missed = &status.interruptions[0];
    assert!(missed.end_utc_us.unwrap() >= missed.start_utc_us);
    assert!(status.active_bytes > 0);
    assert_eq!(status.completed_bytes, 0);
    assert_eq!(status.filesystems[0].forecast_bytes, 3_600_000_000);
    assert!(poll.send(Ok(None)).is_ok());
    let poll = polls.recv().await.unwrap();
    let status = storage.status().unwrap();
    assert_eq!(status.active_bytes, 0);
    assert!(status.completed_bytes > 0);
    assert_eq!(status.filesystems[0].forecast_bytes, 0);
    assert!(poll.send(live("incoming")).is_ok());
    let _next = polls.recv().await.unwrap();
    worker.stop().await;
    // Reopening cleared the completion marker. A shutdown is not an end.
    let restarted = Storage::fixture(dir.path()).status().unwrap();
    assert!(restarted.backlog_bytes > 0);
    assert_eq!(restarted.completed_bytes, 0);
    assert_eq!(restarted.recordings[0].completed_utc_us, None);
}

#[tokio::test(start_paused = true)]
async fn storage_makes_room_before_the_next_journal_is_created() {
    use crate::storage::{Policy, Storage};
    use ephemera_api::storage::Retention;
    use std::sync::Arc;
    let dir = tempdir().unwrap();
    let first = dir.path().join("kick/first");
    let second = dir.path().join("kick/second");
    let path = first.clone();
    let mut storage = Storage::new(
        dir.path().into(),
        Policy {
            retention: Retention::DeleteOldest,
            ..Policy::default()
        },
    )
    .unwrap();
    Arc::get_mut(&mut storage).unwrap().free =
        Some(Box::new(
            move || {
                if path.exists() { 0 } else { 9_000_000_000 }
            },
        ));
    let (send, mut polls) = mpsc::unbounded_channel();
    let (updates, view) = watch::channel(Snapshot::from([(
        "example".into(),
        initial("example", true),
    )]));
    let worker = monitor::start("example".into(), storage.clone(), Script(send), updates);
    let poll = polls.recv().await.unwrap();
    assert!(poll.send(live("first")).is_ok());
    let poll = polls.recv().await.unwrap();
    assert!(first.exists() && !second.exists());
    assert!(poll.send(live("second")).is_ok());
    let _next = polls.recv().await.unwrap();
    assert_eq!(view.borrow()["example"].status, SubscriptionStatus::Live);
    assert!(!first.exists() && second.join("journal.sqlite3").exists());
    assert!(storage.status().unwrap().interruptions.is_empty());
    worker.stop().await;
}
