//! Forecast new broadcasts together. A running stream can use its forecast
//! down to the filesystem floor, even if a second stream has to wait.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use ephemera_api::{
    SubscriptionError,
    storage::{Filesystem, Interruption, Protection, Retention, StorageStatus},
};
use ephemerad::recording::{BroadcastId, finish_recording};
use jiff::Timestamp;
use serde::Deserialize;

use crate::kick;

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Policy {
    pub completed_target_bytes: u64,
    pub minimum_free_bytes: u64,
    pub minimum_free_by_path: BTreeMap<String, u64>,
    pub forecast_minutes: u32,
    pub retention: Retention,
    pub expire_after_days: Option<u32>,
    pub pinned: BTreeSet<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            completed_target_bytes: 500_000_000_000,
            minimum_free_bytes: 5_000_000_000,
            minimum_free_by_path: BTreeMap::new(),
            forecast_minutes: 60,
            retention: Retention::Notify,
            expire_after_days: None,
            pinned: BTreeSet::new(),
        }
    }
}

impl Policy {
    fn forecast(&self, bytes_per_second: u64) -> u64 {
        bytes_per_second
            .max(1_000_000)
            .saturating_mul(u64::from(self.forecast_minutes) * 60)
    }
}

fn available(path: &Path) -> io::Result<u64> {
    let stat = rustix::fs::statvfs(path)?;
    stat.f_bavail
        .checked_mul(stat.f_frsize)
        .ok_or_else(|| io::Error::other("invalid filesystem capacity"))
}

#[derive(Default)]
struct State {
    live: BTreeMap<String, u64>,
    writing: u64,
    interruptions: VecDeque<Interruption>,
    warning: Option<String>,
    blocked: BTreeMap<String, Protection>,
}

pub(super) struct Volume {
    pub device: u64,
    pub path: PathBuf,
    pub minimum: u64,
}

pub(crate) struct Storage {
    pub root: PathBuf,
    pub(super) policy: Policy,
    pub(super) media: Volume,
    pub(super) control: Option<Volume>,
    // Never hold this lock across a scan, network wait, or durable write.
    state: Mutex<State>,
    // Serialize all admission and cleanup decisions across channel workers.
    sweep: Mutex<()>,
    #[cfg(test)]
    pub(crate) free: Option<Box<dyn Fn() -> u64 + Send + Sync>>,
}

impl Storage {
    pub fn new(root: PathBuf, policy: Policy) -> io::Result<Arc<Self>> {
        if policy.forecast_minutes == 0
            || policy.expire_after_days == Some(0)
            || (policy.retention == Retention::DeleteExpired && policy.expire_after_days.is_none())
            || policy.pinned.iter().any(|id| !kick::valid_broadcast_id(id))
        {
            return Err(io::Error::other(
                "invalid storage forecast, expiry or pinned broadcast ID",
            ));
        }
        let root_device = root.metadata()?.dev();
        let kick = root.join("kick");
        let (path, device) = match kick.symlink_metadata() {
            Ok(info) if info.is_dir() => (kick, info.dev()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (root.clone(), root_device),
            _ => return Err(io::Error::other("expected a real kick directory")),
        };
        let mut floors = BTreeMap::new();
        for (path, &minimum) in &policy.minimum_free_by_path {
            let info = root.join(path).metadata()?;
            if !info.is_dir()
                || (info.dev() != device && info.dev() != root_device)
                || floors.insert(info.dev(), minimum).is_some()
            {
                return Err(io::Error::other(
                    "expected one storage floor per archive filesystem",
                ));
            }
        }
        let minimum = |dev| {
            floors
                .get(&dev)
                .copied()
                .unwrap_or(policy.minimum_free_bytes)
        };
        let media = Volume {
            device,
            path,
            minimum: minimum(device),
        };
        let control = (root_device != device).then(|| Volume {
            device: root_device,
            path: root.clone(),
            minimum: minimum(root_device),
        });
        Ok(Arc::new(Self {
            root,
            policy,
            media,
            control,
            state: Mutex::default(),
            sweep: Mutex::default(),
            #[cfg(test)]
            free: None,
        }))
    }

    #[cfg(test)]
    pub fn fixture(root: &Path) -> Arc<Self> {
        let mut space = Self::new(root.to_owned(), Policy::default()).unwrap();
        Arc::get_mut(&mut space).unwrap().free = Some(Box::new(|| 100_000_000_000));
        space
    }

    pub(super) fn available(&self) -> io::Result<u64> {
        #[cfg(test)]
        if let Some(free) = &self.free {
            return Ok(free());
        }
        if self.media.path.metadata()?.dev() != self.media.device {
            return Err(io::Error::other("archive filesystem changed"));
        }
        available(&self.media.path)
    }

    pub(super) fn active(&self, id: &str) -> bool {
        let state = self.state.lock().unwrap();
        state.live.contains_key(id)
            || state
                .interruptions
                .iter()
                .any(|i| i.broadcast_id == id && i.end_utc_us.is_none())
    }

    fn capacity(&self, incoming: u64) -> io::Result<Filesystem> {
        let state = self.state.lock().unwrap();
        let available_bytes = self.available()?;
        Ok(Filesystem {
            device: self.media.device,
            available_bytes,
            minimum_free_bytes: self.media.minimum,
            forecast_bytes: state
                .live
                .values()
                .copied()
                .fold(incoming, u64::saturating_add),
            writing_bytes: state.writing,
        })
    }

    pub fn status(&self) -> io::Result<StorageStatus> {
        let _sweep = self.sweep.lock().unwrap();
        self.inspect(None, false)
    }

    pub fn maintain(&self) -> io::Result<()> {
        let _sweep = self.sweep.lock().unwrap();
        self.inspect(None, true)?;
        Ok(())
    }

    fn inspect(&self, incoming: Option<&str>, reclaim: bool) -> io::Result<StorageStatus> {
        let reserve = incoming.map_or(0, |_| self.policy.forecast(0));
        let mut media = self.capacity(reserve)?;
        let mut status = self.inventory(&mut media, incoming, reclaim)?;
        status.filesystems.push(media);
        if let Some(volume) = &self.control {
            status.filesystems.push(Filesystem {
                device: volume.device,
                minimum_free_bytes: volume.minimum,
                available_bytes: available(&volume.path)?,
                forecast_bytes: 0,
                writing_bytes: 0,
            });
        }
        let mut state = self.state.lock().unwrap();
        status.interruptions = state.interruptions.iter().cloned().collect();
        let waiting = status
            .interruptions
            .iter()
            .filter(|i| i.end_utc_us.is_none() && !state.live.contains_key(&i.broadcast_id))
            .count();
        status.waiting_bytes = (waiting as u64).saturating_mul(self.policy.forecast(0));
        // A GET must explain failed cleanup without attempting another deletion.
        if reclaim {
            state.blocked = status
                .recordings
                .iter()
                .filter_map(|item| match item.protection {
                    Some(reason @ (Protection::CleanupFailed | Protection::Unrecognized)) => {
                        Some((item.broadcast_id.clone(), reason))
                    }
                    _ => None,
                })
                .collect();
        } else {
            for item in &mut status.recordings {
                if item.protection.is_none() {
                    item.protection = state.blocked.get(&item.broadcast_id).copied();
                }
            }
        }
        status.warning = super::retention::warning(&status);
        if reclaim && state.warning != status.warning {
            if let Some(warning) = &status.warning {
                eprintln!("ephemerad: {warning}");
            } else {
                eprintln!("ephemerad: storage pressure cleared");
            }
            state.warning.clone_from(&status.warning);
        }
        Ok(status)
    }

    pub fn admit(
        self: &Arc<Self>,
        channel: &str,
        id: &str,
    ) -> Result<Arc<Reservation>, SubscriptionError> {
        let _sweep = self.sweep.lock().unwrap();
        if self.state.lock().unwrap().live.contains_key(id) {
            return Err(SubscriptionError::Storage);
        }
        let kick = self.root.join("kick");
        let path = kick.join(id);
        for directory in [&kick, &path, &path.join("source")] {
            match directory.symlink_metadata() {
                Ok(m) if m.is_dir() && m.dev() == self.media.device => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                _ => return Err(SubscriptionError::Storage),
            }
        }
        let forecast = self.policy.forecast(0);
        let mut capacity = self
            .capacity(forecast)
            .map_err(|_| SubscriptionError::Storage)?;
        if capacity.shortfall() > 0 {
            self.inspect(Some(id), true)
                .map_err(|_| SubscriptionError::Storage)?;
            capacity = self
                .capacity(forecast)
                .map_err(|_| SubscriptionError::Storage)?;
        }
        if capacity.shortfall() > 0 {
            self.interrupt(channel, id);
            return Err(SubscriptionError::Space);
        }
        self.state.lock().unwrap().live.insert(id.into(), forecast);
        Ok(Arc::new(Reservation {
            storage: self.clone(),
            id: id.into(),
            channel: channel.into(),
        }))
    }

    /// Reserve disk write headroom for a background archival encode without
    /// encroaching on `minimum_free_bytes` or any active broadcast's capture
    /// forecast. Returns `Ok(None)` when encoding must defer to capture.
    pub fn try_encode_writing(self: &Arc<Self>, bytes: u64) -> io::Result<Option<EncodeWriting>> {
        let bytes = bytes.saturating_add(128 * 1024);
        let mut state = self.state.lock().unwrap();
        let free = self.available()?;
        let forecasts = state.live.values().copied().fold(0u64, u64::saturating_add);
        let needed = self
            .media
            .minimum
            .saturating_add(forecasts)
            .saturating_add(state.writing)
            .saturating_add(bytes);
        if free < needed {
            return Ok(None);
        }
        state.writing = state.writing.saturating_add(bytes);
        Ok(Some(EncodeWriting {
            storage: self.clone(),
            bytes,
        }))
    }

    fn interrupt(&self, channel: &str, id: &str) {
        let mut state = self.state.lock().unwrap();
        if state
            .interruptions
            .iter()
            .any(|i| i.end_utc_us.is_none() && i.channel == channel && i.broadcast_id == id)
        {
            return;
        }
        let now = Timestamp::now().as_microsecond();
        eprintln!(
            "ephemerad: insufficient space for kick/{id} on {channel}, capture interrupted at {now} UTC us"
        );
        state.interruptions.push_back(Interruption {
            channel: channel.into(),
            broadcast_id: id.into(),
            start_utc_us: now,
            end_utc_us: None,
        });
    }

    pub fn end_interruption(&self, channel: &str, keep: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        for i in &mut state.interruptions {
            if i.channel == channel
                && i.end_utc_us.is_none()
                && Some(i.broadcast_id.as_str()) != keep
            {
                let now = Timestamp::now().as_microsecond().max(i.start_utc_us);
                eprintln!(
                    "ephemerad: kick/{} missed capture from {} to {now} UTC us",
                    i.broadcast_id, i.start_utc_us
                );
                i.end_utc_us = Some(now);
            }
        }
        while state.interruptions.len() > 64 {
            let Some(old) = state
                .interruptions
                .iter()
                .position(|i| i.end_utc_us.is_some())
            else {
                break;
            };
            state.interruptions.remove(old);
        }
    }
}

/// Remains live until both workers have stopped and the writer has closed.
pub(crate) struct Reservation {
    storage: Arc<Storage>,
    id: String,
    channel: String,
}

impl Reservation {
    pub fn measured_rate(&self, bytes_per_second: u64) {
        let forecast = self.storage.policy.forecast(bytes_per_second);
        if let Some(held) = self.storage.state.lock().unwrap().live.get_mut(&self.id) {
            *held = forecast;
        }
    }

    pub fn writing(&self, bytes: u64) -> Result<Writing<'_>, SubscriptionError> {
        // SQLite writes pages and a rollback journal even for metadata.
        let bytes = bytes.saturating_add(128 * 1024);
        let mut retry = self.storage.policy.retention != Retention::Notify;
        loop {
            // Sample and account for concurrent writes together so a writer
            // cannot release its claim between the two.
            let mut state = self.storage.state.lock().unwrap();
            let free = self
                .storage
                .available()
                .map_err(|_| SubscriptionError::Storage)?;
            let needed = self
                .storage
                .media
                .minimum
                .saturating_add(state.writing)
                .saturating_add(bytes);
            if free >= needed {
                state.writing += bytes;
                return Ok(Writing {
                    reservation: self,
                    bytes,
                });
            }
            // If free space fell abruptly, give authorized cleanup one
            // immediate chance. Periodic sweeps handle sustained pressure.
            if !retry
                || state
                    .interruptions
                    .iter()
                    .any(|i| i.end_utc_us.is_none() && i.broadcast_id == self.id)
            {
                drop(state);
                self.storage.interrupt(&self.channel, &self.id);
                return Err(SubscriptionError::Space);
            }
            drop(state);
            self.storage
                .maintain()
                .map_err(|_| SubscriptionError::Storage)?;
            retry = false;
        }
    }

    pub fn error(&self, err: &(dyn std::error::Error + 'static)) -> SubscriptionError {
        let full = err.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            )
        }) || err
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull));
        if full {
            self.storage.interrupt(&self.channel, &self.id);
            SubscriptionError::Space
        } else {
            SubscriptionError::Storage
        }
    }

    pub fn finish(&self) {
        let directory = self.storage.root.join("kick").join(&self.id);
        let expected = BroadcastId {
            platform: "kick".into(),
            id: self.id.clone(),
        };
        if finish_recording(&directory, &expected, Timestamp::now().as_microsecond()).is_err() {
            eprintln!(
                "ephemerad: keeping unfinished kick/{} after journal error",
                self.id
            );
        }
    }

    pub fn resumed(&self) {
        self.storage.end_interruption(&self.channel, None);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.storage.state.lock().unwrap().live.remove(&self.id);
    }
}

pub(crate) struct Writing<'a> {
    reservation: &'a Reservation,
    bytes: u64,
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.reservation.storage.state.lock().unwrap().writing -= self.bytes;
    }
}

pub(crate) struct EncodeWriting {
    storage: Arc<Storage>,
    bytes: u64,
}

impl Drop for EncodeWriting {
    fn drop(&mut self) {
        let mut state = self.storage.state.lock().unwrap();
        state.writing = state.writing.saturating_sub(self.bytes);
    }
}
