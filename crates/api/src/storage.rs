//! A snapshot of capture capacity. Byte counts are decimal, times are UTC
//! microseconds. Device numbers are local to the daemon.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retention {
    #[default]
    Notify,
    DeleteExpired,
    DeleteOldest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Filesystem {
    pub device: u64,
    pub available_bytes: u64,
    pub minimum_free_bytes: u64,
    pub forecast_bytes: u64,
    pub writing_bytes: u64,
}

impl Filesystem {
    pub fn shortfall(&self) -> u64 {
        self.minimum_free_bytes
            .saturating_add(self.forecast_bytes)
            .saturating_add(self.writing_bytes)
            .saturating_sub(self.available_bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protection {
    Active,
    Unfinished,
    Pinned,
    InUse,
    Unrecognized,
    CleanupFailed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Usage {
    pub broadcast_id: String,
    pub device: u64,
    pub bytes: u64,
    pub completed_utc_us: Option<i64>,
    pub in_use: bool,
    pub protection: Option<Protection>,
    pub expired: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Interruption {
    pub channel: String,
    pub broadcast_id: String,
    pub start_utc_us: i64,
    pub end_utc_us: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StorageStatus {
    pub retention: Retention,
    pub completed_target_bytes: u64,
    pub forecast_minutes: u32,
    pub expire_after_days: Option<u32>,
    /// Forecast for new broadcasts currently blocked on admission.
    pub waiting_bytes: u64,
    pub completed_bytes: u64,
    pub active_bytes: u64,
    pub backlog_bytes: u64,
    /// A subset of the totals above, held by open playback or history readers.
    pub in_use_bytes: u64,
    pub filesystems: Vec<Filesystem>,
    pub recordings: Vec<Usage>,
    pub interruptions: Vec<Interruption>,
    pub interrupted_removals: Vec<String>,
    pub warning: Option<String>,
}
