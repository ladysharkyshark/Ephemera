//! HTTP payloads shared by the daemon and its clients.

use serde::{Deserialize, Serialize};

/// Response from GET /health.
#[derive(Debug, Serialize, Deserialize)]
pub struct Health {
    pub status: String,
}
