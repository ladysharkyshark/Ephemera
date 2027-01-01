//! Chat has its own network loop, retry schedule and journal connection.
//! A media outage must not stop it, and a chat outage must not stop video.

mod events;
mod protocol;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ephemera_api::chat::ChatStatus;
use ephemerad::recording::{BroadcastId, ChatUpdate, ChatWriter};
use jiff::Timestamp;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{self, JoinHandle};
use tokio::time::{Instant, sleep, timeout_at};

use super::Result;
use crate::storage::Reservation;
pub(crate) use protocol::Service;

pub(crate) struct Capture {
    pub room: u64,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Capture {
    pub(crate) fn start(
        service: Service,
        directory: PathBuf,
        broadcast: BroadcastId,
        reservation: Arc<Reservation>,
        channel: u64,
        room: u64,
        status: impl Fn(ChatStatus) + Send + Sync + 'static,
    ) -> Self {
        let (stop, mut stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            loop {
                // Bound outstanding work. On stop, drop the network future
                // immediately and drain accepted updates before releasing the lease.
                let (send, recv) = mpsc::channel(64);
                let network = async {
                    let stopping = tokio::select! {
                        _ = &mut stopped => true,
                        _ = send.closed() => false,
                        _ = service.follow(channel, room, &send, &status) => false,
                    };
                    drop(send);
                    stopping
                };
                let writer = persist(
                    directory.clone(),
                    broadcast.clone(),
                    reservation.clone(),
                    recv,
                );
                let (stopping, _) = tokio::join!(network, writer);
                if stopping {
                    break;
                }
                status(ChatStatus::StorageError);
                tokio::select! {
                    _ = &mut stopped => break,
                    _ = sleep(Duration::from_secs(10)) => {}
                }
            }
        });
        Self { room, stop, task }
    }

    pub(crate) async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

impl Service {
    async fn follow(
        &self,
        channel: u64,
        room: u64,
        updates: &mpsc::Sender<ChatUpdate>,
        status: &(impl Fn(ChatStatus) + Sync),
    ) {
        let mut retry = 1;
        loop {
            let started = Instant::now();
            status(ChatStatus::Connecting);
            let _ = self.session(channel, room, updates, status).await;
            status(ChatStatus::Retrying);
            if updates.send(ChatUpdate::Disconnected).await.is_err() {
                return;
            }
            if started.elapsed() >= Duration::from_secs(60) {
                retry = 1;
            }
            sleep(Duration::from_secs(retry)).await;
            retry = (retry * 2).min(60);
        }
    }
}

async fn persist(
    directory: PathBuf,
    broadcast: BroadcastId,
    reservation: Arc<Reservation>,
    mut updates: mpsc::Receiver<ChatUpdate>,
) -> Result<()> {
    const MAX_BATCH: usize = 64;
    let space = reservation.clone();
    let mut writer = task::spawn_blocking(move || {
        let _writing = space.writing(0).map_err(|_| "no chat space")?;
        ChatWriter::open(&directory, &broadcast)
    })
    .await??;
    loop {
        // Coalesce busy chat into short transactions instead of syncing the
        // journal for each individual message. Channel closure wakes us early.
        let mut batch = Vec::new();
        let mut stopping = updates.recv_many(&mut batch, MAX_BATCH).await == 0;
        let deadline = Instant::now() + Duration::from_millis(100);
        while !stopping && batch.len() < MAX_BATCH {
            let remaining = MAX_BATCH - batch.len();
            let Ok(count) = timeout_at(deadline, updates.recv_many(&mut batch, remaining)).await
            else {
                break;
            };
            stopping = count == 0;
        }
        if stopping {
            batch.push(ChatUpdate::Stopped(Timestamp::now().as_microsecond()));
        }
        let space = reservation.clone();
        writer = task::spawn_blocking(move || -> Result<_> {
            let _writing = space.writing(0).map_err(|_| "no chat space")?;
            writer.apply(batch).inspect_err(|err| {
                space.error(&**err);
            })?;
            Ok(writer)
        })
        .await??;
        if stopping {
            return Ok(());
        }
    }
}
