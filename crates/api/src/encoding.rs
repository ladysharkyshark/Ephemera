//! Progressive archival encoding configuration, control and status payloads.
//! Durations and broadcast positions use integer microseconds; `pending_hours`
//! and `realtime_factor` provide human-readable operational summaries.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Sustainable archival profiles selected from the target-hardware benchmarks
/// in `docs/archival-profiles.md`, plus `Off` for source-only channels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchivalProfile {
    /// SVT-AV1 preset 8, CRF 44, 5 Mbit/s cap (`mbr=5000`), copied audio.
    #[default]
    Balanced,
    /// SVT-AV1 preset 9, CRF 46, 5 Mbit/s cap (`mbr=5000`), copied audio.
    Fast,
    /// SVT-AV1 preset 8, CRF 46, VQ tuning (`tune=0`), uncapped, copied audio.
    Quality,
    /// Do not schedule archival encodes; retain verified source fragments only.
    Off,
}

/// Runtime edits accepted by `PATCH /encoding`. Omitted fields remain unchanged.
/// In `channel_profiles`, a `null` value removes that channel's override so it
/// inherits `default_profile`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodingEdit {
    pub paused: Option<bool>,
    pub default_profile: Option<ArchivalProfile>,
    pub max_workers: Option<usize>,
    pub channel_profiles: Option<BTreeMap<String, Option<ArchivalProfile>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingEncodeState {
    /// A random-access-aligned job is ready and waiting for a worker slot.
    Queued,
    /// An FFmpeg worker is actively streaming clusters into the archive.
    Encoding,
    /// Waiting for capture to reach the next random-access ~2-minute boundary.
    WaitingForBoundary,
    /// Frontier held at an unresolved missing or pending media interval.
    HeldAtGap,
    /// Frontier held at a degraded quality fallback interval awaiting repair.
    HeldDegraded,
    /// Last attempt failed; waiting for exponential retry backoff.
    Retrying,
    /// Exceeded the consecutive failure budget at the current frontier.
    Blocked,
    /// All currently verified media up to the frontier has been committed.
    Idle,
    /// Effective profile for this channel/recording is `off`.
    Off,
    /// Main Matroska archive has been finalized.
    Finalized,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveEncodeJob {
    pub broadcast_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    pub profile: ArchivalProfile,
    pub source_start_us: i64,
    pub source_end_us: i64,
    pub attempt: u32,
    pub started_utc_us: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingEncodeStatus {
    pub broadcast_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    pub profile: ArchivalProfile,
    pub state: RecordingEncodeState,
    pub committed_jobs: u64,
    pub committed_end_us: Option<i64>,
    pub archive_bytes: u64,
    pub pending_media_us: u64,
    pub consecutive_failures: u32,
    pub total_failures: u64,
    pub total_retries: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Snapshot returned by `GET /encoding` and `PATCH /encoding`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncodingStatus {
    pub paused: bool,
    pub paused_low_space: bool,
    pub default_profile: ArchivalProfile,
    pub channel_profiles: BTreeMap<String, ArchivalProfile>,
    pub max_workers: usize,
    pub active_workers: usize,
    pub target_job_seconds: u64,
    pub nice: i32,
    pub completed_jobs: u64,
    pub encoded_media_us: u64,
    pub encode_wall_us: u64,
    pub realtime_factor: Option<f64>,
    pub last_job_realtime_factor: Option<f64>,
    pub encoded_bytes_written: u64,
    pub pending_media_us: u64,
    pub pending_hours: f64,
    pub ready_jobs: usize,
    pub failed_jobs: u64,
    pub retried_jobs: u64,
    pub active_jobs: Vec<ActiveEncodeJob>,
    pub recordings: Vec<RecordingEncodeStatus>,
}
