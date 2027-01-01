use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ephemera_api::{SubscriptionError, SubscriptionStatus};
use ephemerad::recording::{BroadcastId, Journal, Recording};
use jiff::Timestamp;
use reqwest::Client;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;

use super::Snapshot;
use crate::kick::{self, Broadcast};

const POLL_SECONDS: u64 = 15;
const FIRST_RETRY_SECONDS: u64 = 5;
const MAX_RETRY_SECONDS: u64 = 300;

pub(crate) trait Feed: Send + Sync + 'static {
    fn discover(
        &self,
        channel: &str,
    ) -> impl Future<Output = Result<Option<Broadcast>, SubscriptionError>> + Send;
    fn check_media(
        &self,
        live: &Broadcast,
    ) -> impl Future<Output = Result<(), SubscriptionError>> + Send;
}

impl Feed for Client {
    async fn discover(&self, channel: &str) -> Result<Option<Broadcast>, SubscriptionError> {
        kick::discover(self, channel, None)
            .await
            .map_err(|_| SubscriptionError::Platform)
    }

    async fn check_media(&self, live: &Broadcast) -> Result<(), SubscriptionError> {
        live.check_media(self)
            .await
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
    directory: PathBuf,
    feed: impl Feed,
    updates: watch::Sender<Snapshot>,
) -> Worker {
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(run(directory, channel, updates, stopped, feed));
    Worker { stop, task }
}

// A channel worker owns at most one recording session. The directory lock
// also excludes another channel reporting the same broadcast simultaneously.
struct Recorder {
    journal: Journal,
    live: Broadcast,
    _lease: File,
}

impl Recorder {
    async fn attach<'a>(
        active: &'a mut Option<Self>,
        root: &Path,
        live: Broadcast,
    ) -> Result<&'a mut Self, SubscriptionError> {
        if active.as_ref().is_some_and(|r| r.live.id != live.id) {
            *active = None;
        }
        match active {
            Some(recorder) => {
                recorder.live = recorder
                    .live
                    .renew(Some(live))
                    .map_err(|_| SubscriptionError::Platform)?;
                Ok(recorder)
            }
            None => {
                let root = root.to_owned();
                let recorder = tokio::task::spawn_blocking(move || Self::open(&root, live))
                    .await
                    .map_err(|_| SubscriptionError::Storage)??;
                Ok(active.insert(recorder))
            }
        }
    }

    fn open(root: &Path, live: Broadcast) -> Result<Self, SubscriptionError> {
        let identity = BroadcastId {
            platform: "kick".into(),
            id: live.id.clone(),
        };
        let directory = root.join("kick").join(&live.id);
        fs::create_dir_all(&directory).map_err(|_| SubscriptionError::Storage)?;
        let lease = File::open(&directory).map_err(|_| SubscriptionError::Storage)?;
        lease.try_lock().map_err(|_| SubscriptionError::Storage)?;
        let journal = match Journal::open(&directory, &identity) {
            Ok(journal) => journal,
            // An interruption before the first commit can leave an empty
            // SQLite file. create refuses an existing schema or version.
            Err(_) => Journal::create(
                &directory,
                Recording {
                    broadcast: identity,
                    platform_start_utc_us: live.start_utc_us.ok_or(SubscriptionError::Platform)?,
                    capture_start_utc_us: Timestamp::now().as_microsecond(),
                },
            )
            .map_err(|_| SubscriptionError::Storage)?,
        };
        Ok(Self {
            journal,
            live,
            _lease: lease,
        })
    }
}

async fn run(
    directory: PathBuf,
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
            _ = &mut stopped => return,
            result = feed.discover(&channel) => result,
        };
        // Preserve the session through outages. Allow cancellation during
        // network waits, but finish opening the journal before releasing it.
        let result = match observation {
            Err(error) => Err(error),
            Ok(None) => {
                active = None;
                Ok(SubscriptionStatus::Offline)
            }
            Ok(Some(live)) => match Recorder::attach(&mut active, &directory, live).await {
                Err(error) => Err(error),
                Ok(recorder) => tokio::select! {
                    biased;
                    _ = &mut stopped => return,
                    result = feed.check_media(&recorder.live) => result.map(|_| SubscriptionStatus::Live),
                },
            },
        };
        let (status, error, delay) = match result {
            Ok(status) => {
                retry = FIRST_RETRY_SECONDS;
                (status, None, POLL_SECONDS)
            }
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
            row.broadcast_id = active
                .as_ref()
                .map(|r| r.journal.recording().broadcast.id.clone());
            row.error = error;
            row.retry_after_seconds = error.map(|_| delay);
            *row != before
        });
        tokio::select! {
            _ = &mut stopped => return,
            _ = sleep(Duration::from_secs(delay)) => {}
        }
    }
}
