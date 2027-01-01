use std::fs::{self, File};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ephemera_api::{SubscriptionError, SubscriptionStatus, chat::ChatStatus};
use ephemerad::recording::{BroadcastId, Journal, Recording};
use jiff::Timestamp;
use reqwest::Client;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;

use super::Snapshot;
use crate::kick::{
    self, Broadcast,
    capture::{Capture, Selection},
    chat,
};
use crate::storage::{Reservation, Storage};

const POLL_SECONDS: u64 = 15;
const FIRST_RETRY_SECONDS: u64 = 5;
const MAX_RETRY_SECONDS: u64 = 300;

pub(crate) trait Feed: Send + Sync + 'static {
    fn chat_service(&self) -> Option<chat::Service> {
        None
    }

    fn discover(
        &self,
        channel: &str,
    ) -> impl Future<Output = Result<Option<Broadcast>, SubscriptionError>> + Send;
    fn check_media(
        &self,
        live: &Broadcast,
    ) -> impl Future<Output = Result<Option<Selection>, SubscriptionError>> + Send;
}

impl Feed for Client {
    fn chat_service(&self) -> Option<chat::Service> {
        Some(chat::Service::new(self.clone()))
    }

    async fn discover(&self, channel: &str) -> Result<Option<Broadcast>, SubscriptionError> {
        kick::discover(self, channel, None)
            .await
            .map_err(|_| SubscriptionError::Platform)
    }

    async fn check_media(&self, live: &Broadcast) -> Result<Option<Selection>, SubscriptionError> {
        live.check_media(self)
            .await
            .map(Some)
            .map_err(|_| SubscriptionError::Media)
    }
}

pub(super) struct Worker {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Worker {
    pub async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

pub(super) fn start(
    channel: String,
    storage: Arc<Storage>,
    feed: impl Feed,
    updates: watch::Sender<Snapshot>,
) -> Worker {
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(run(storage, channel, updates, stopped, feed));
    Worker { stop, task }
}

// A channel worker owns at most one recording session. The directory lock
// also excludes another channel reporting the same broadcast simultaneously.
struct Recorder {
    capture: Capture,
    chat: Option<chat::Capture>,
    live: Broadcast,
    _lease: File,
    reservation: Arc<Reservation>,
}

impl Recorder {
    async fn close(active: &mut Option<Self>, completed: bool) {
        if let Some(recorder) = active.take() {
            tokio::join!(recorder.capture.stop(), async {
                if let Some(chat) = recorder.chat {
                    chat.stop().await;
                }
            });
            if completed {
                let reservation = recorder.reservation;
                if tokio::task::spawn_blocking(move || reservation.finish())
                    .await
                    .is_err()
                {
                    eprintln!("ephemerad: could not record end of broadcast");
                }
            }
        }
    }

    fn video(
        journal: Journal,
        reservation: Arc<Reservation>,
        channel: &str,
        updates: &watch::Sender<Snapshot>,
    ) -> Capture {
        let channel = channel.to_owned();
        let updates = updates.clone();
        let id = journal.recording().broadcast.id.clone();
        Capture::start(journal, reservation, move |status| {
            updates.send_if_modified(|view| {
                let Some(row) = view.get_mut(&channel) else {
                    return false;
                };
                if row.broadcast_id.as_ref() != Some(&id) || row.capture.as_ref() == Some(&status) {
                    return false;
                }
                row.capture = Some(status);
                true
            });
        })
    }

    async fn attach<'a>(
        active: &'a mut Option<Self>,
        storage: &Arc<Storage>,
        live: Broadcast,
        channel: &str,
        updates: &watch::Sender<Snapshot>,
        feed: &impl Feed,
    ) -> Result<&'a mut Self, SubscriptionError> {
        if active.as_ref().is_some_and(|r| r.live.id != live.id) {
            Self::close(active, true).await;
        }
        let identity = BroadcastId {
            platform: "kick".into(),
            id: live.id.clone(),
        };
        let directory = storage.root.join("kick").join(&live.id);
        let recorder = match active {
            Some(recorder) => {
                recorder.live = recorder
                    .live
                    .renew(Some(live))
                    .map_err(|_| SubscriptionError::Platform)?;
                // A failed media worker can be replaced under the same lease
                // without dropping the chat subscription.
                if recorder.capture.selection.is_closed() {
                    let path = directory.clone();
                    let id = identity.clone();
                    let journal = tokio::task::spawn_blocking(move || Journal::open(&path, &id))
                        .await
                        .map_err(|_| SubscriptionError::Storage)?
                        .map_err(|_| SubscriptionError::Storage)?;
                    updates.send_if_modified(|view| {
                        view.get_mut(channel)
                            .and_then(|row| row.capture.take())
                            .is_some()
                    });
                    recorder.capture =
                        Self::video(journal, recorder.reservation.clone(), channel, updates);
                }
                recorder
            }
            None => {
                let path = directory.clone();
                let id = identity.clone();
                let start = live.start_utc_us;
                let slug = channel.to_owned();
                let storage = storage.clone();
                let (journal, lease, reservation) = tokio::task::spawn_blocking(move || {
                    if start.is_none() && !path.join("journal.sqlite3").is_file() {
                        return Err(SubscriptionError::Platform);
                    }
                    let reservation = storage.admit(&slug, &id.id)?;
                    let (journal, lease) = Self::open(&path, id, start, &slug, &reservation)?;
                    reservation.resumed();
                    Ok::<_, SubscriptionError>((journal, lease, reservation))
                })
                .await
                .map_err(|_| SubscriptionError::Storage)??;
                updates.send_modify(|view| {
                    if let Some(row) = view.get_mut(channel) {
                        row.broadcast_id = Some(live.id.clone());
                        row.capture = None;
                        row.chat = Some(if live.chatroom_id.is_some() {
                            ChatStatus::Connecting
                        } else {
                            ChatStatus::Unavailable
                        });
                        row.status = SubscriptionStatus::Checking;
                        row.error = None;
                        row.retry_after_seconds = None;
                    }
                });
                active.insert(Self {
                    capture: Self::video(journal, reservation.clone(), channel, updates),
                    reservation,
                    chat: None,
                    live,
                    _lease: lease,
                })
            }
        };
        if let Some(room) = recorder.live.chatroom_id
            && recorder.chat.as_ref().is_none_or(|chat| chat.room != room)
            && let Some(service) = feed.chat_service()
        {
            if let Some(old) = recorder.chat.take() {
                old.stop().await;
            }
            let channel = channel.to_owned();
            let updates = updates.clone();
            recorder.chat = Some(chat::Capture::start(
                service,
                directory,
                identity,
                recorder.reservation.clone(),
                recorder.live.channel_id,
                room,
                move |status| {
                    updates.send_if_modified(|view| {
                        let Some(row) = view.get_mut(&channel) else {
                            return false;
                        };
                        row.chat.replace(status) != Some(status)
                    });
                },
            ));
        }
        Ok(recorder)
    }

    fn open(
        directory: &Path,
        identity: BroadcastId,
        start: Option<i64>,
        channel: &str,
        reservation: &Reservation,
    ) -> Result<(Journal, File), SubscriptionError> {
        fs::create_dir_all(directory).map_err(|e| reservation.error(&e))?;
        let lease = File::open(directory).map_err(|_| SubscriptionError::Storage)?;
        lease.try_lock().map_err(|_| SubscriptionError::Storage)?;
        let journal = match Journal::open(directory, &identity) {
            Ok(journal) => journal,
            // An interruption before the first commit can leave an empty
            // SQLite file. create refuses an existing schema or version.
            Err(_) => Journal::create(
                directory,
                Recording {
                    broadcast: identity,
                    platform_start_utc_us: start.ok_or(SubscriptionError::Platform)?,
                    capture_start_utc_us: Timestamp::now().as_microsecond(),
                },
            )
            .map_err(|e| reservation.error(&*e))?,
        };
        journal
            .observe_channel(channel)
            .map_err(|e| reservation.error(&*e))?;
        Ok((journal, lease))
    }
}

async fn run(
    storage: Arc<Storage>,
    channel: String,
    updates: watch::Sender<Snapshot>,
    mut stopped: oneshot::Receiver<()>,
    feed: impl Feed,
) {
    let mut active: Option<Recorder> = None;
    let mut retry = FIRST_RETRY_SECONDS;
    loop {
        let observation = tokio::select! {
            biased;
            _ = &mut stopped => break,
            result = feed.discover(&channel) => result,
        };
        // Preserve the session through outages. Allow cancellation during
        // network waits, but finish opening the journal before releasing it.
        let result = match observation {
            Err(error) => Err(error),
            Ok(None) => {
                Recorder::close(&mut active, true).await;
                storage.end_interruption(&channel, None);
                Ok(SubscriptionStatus::Offline)
            }
            Ok(Some(live)) => {
                storage.end_interruption(&channel, Some(&live.id));
                match Recorder::attach(&mut active, &storage, live, &channel, &updates, &feed).await
                {
                    Err(error) => Err(error),
                    Ok(recorder) => tokio::select! {
                        biased;
                        _ = &mut stopped => break,
                        result = feed.check_media(&recorder.live) => result.map(|selection| {
                            if let Some(selection) = selection {
                                let _ = recorder.capture.failures.try_recv();
                                recorder.capture.selection.send_replace(Some(Arc::new(selection)));
                            }
                            SubscriptionStatus::Live
                        }),
                    },
                }
            }
        };
        let (status, error, delay) = match result {
            Ok(status) => {
                retry = FIRST_RETRY_SECONDS;
                (status, None, POLL_SECONDS)
            }
            Err(SubscriptionError::Space) => (
                SubscriptionStatus::Retrying,
                Some(SubscriptionError::Space),
                FIRST_RETRY_SECONDS,
            ),
            Err(error) => {
                let delay = retry;
                retry = (retry * 2).min(MAX_RETRY_SECONDS);
                (SubscriptionStatus::Retrying, Some(error), delay)
            }
        };
        updates.send_if_modified(|view| {
            let Some(row) = view.get_mut(&channel) else {
                return false;
            };
            let before = row.clone();
            row.status = status;
            row.broadcast_id = active.as_ref().map(|r| r.live.id.clone());
            if row.broadcast_id != before.broadcast_id {
                row.capture = None;
                row.chat = None;
            }
            row.error = error;
            row.retry_after_seconds = error.map(|_| delay);
            *row != before
        });
        let deadline = sleep(Duration::from_secs(delay));
        tokio::pin!(deadline);
        if let Some(recorder) = &mut active
            && error.is_none()
        {
            let failure = tokio::select! {
                _ = &mut stopped => break,
                _ = &mut deadline => continue,
                failure = recorder.capture.failures.recv() => failure,
            };
            // The live window keeps advancing during rediscovery. Avoid
            // hammering /info if a segment or rendition stays unavailable.
            let now = tokio::time::Instant::now();
            let next = deadline
                .deadline()
                .min(now + Duration::from_secs(FIRST_RETRY_SECONDS));
            updates.send_modify(|view| {
                if let Some(row) = view.get_mut(&channel) {
                    row.error = failure.or(Some(SubscriptionError::Storage));
                    row.status = SubscriptionStatus::Retrying;
                    row.retry_after_seconds = Some((next - now).as_millis().div_ceil(1000) as u64);
                }
            });
            deadline.as_mut().reset(next);
        }
        tokio::select! {
            _ = &mut stopped => break,
            _ = deadline => {}
        }
    }
    Recorder::close(&mut active, false).await;
    storage.end_interruption(&channel, None);
}
