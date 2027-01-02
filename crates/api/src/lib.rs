//! HTTP payloads shared by the daemon and its clients.

pub mod chat;
pub mod encoding;
pub mod playback;
pub mod storage;

use serde::{Deserialize, Serialize};

/// Response from GET /health.
#[derive(Debug, Serialize, Deserialize)]
pub struct Health {
    pub status: String,
}

/// Subscribe to a public Kick channel. Omit `enabled` to start immediately.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewSubscription {
    pub url: String,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionEdit {
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionStatus {
    Disabled,
    Checking,
    Offline,
    Live,
    Retrying,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionError {
    Platform,
    Storage,
    Space,
    Media,
}

/// Verified source bytes and unresolved time in the observed live windows.
/// Separate audio playlists have their own clocks and fragment boundaries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureStatus {
    pub video_fragments: i64,
    pub audio_fragments: i64,
    pub stored_bytes: i64,
    /// Sum of measured rates for tracks with at least 30 seconds of verified media.
    #[serde(default)]
    pub media_bytes_per_second: u64,
    pub video_gap_us: i64,
    pub audio_gap_us: i64,
    pub degraded_fragments: i64,
    pub unavailable_audio: i64,
}

/// The same public view is returned by HTTP and sent in SSE snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub channel: String,
    pub enabled: bool,
    pub status: SubscriptionStatus,
    pub broadcast_id: Option<String>,
    pub error: Option<SubscriptionError>,
    pub retry_after_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat: Option<chat::ChatStatus>,
}
