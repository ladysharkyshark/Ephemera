//! HTTP payloads shared by the daemon and its clients.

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
    Media,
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
}
