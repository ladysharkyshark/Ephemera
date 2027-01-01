//! Library entries and playback positions use integer microseconds.
//! A position belongs to a broadcast. The mapping into a presentation
//! belongs to a specific revision of its timeline.

use std::ops::Range;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingSummary {
    pub platform: String,
    pub broadcast_id: String,
    pub channel: Option<String>,
    pub growing: bool,
    pub revision: u64,
    pub platform_start_utc_us: i64,
    pub capture_start_utc_us: i64,
    pub earliest_chat_utc_us: Option<i64>,
    pub earliest_video_utc_us: Option<i64>,
    pub end_us: Option<i64>,
    pub stored_bytes: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayableRange {
    pub broadcast_us: Range<i64>,
    pub playback_us: Range<i64>,
    /// Duration of permanent losses removed since the preceding range.
    pub skipped_before_us: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Video {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Live(String),
    Vod(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioRendition {
    pub source: Source,
    pub id: String,
    pub language: Option<String>,
    pub role: String,
    pub codec: String,
    pub channels: u32,
    pub sample_rate: u32,
    pub muxed: bool,
    /// False when this recorded codec cannot be remuxed for playback.
    pub playable: bool,
    pub broadcast_us: Vec<Range<i64>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RecordingDetail {
    #[serde(flatten)]
    pub recording: RecordingSummary,
    pub ranges: Vec<PlayableRange>,
    pub video: Vec<Video>,
    pub audio: Vec<AudioRendition>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PlaybackWindow {
    /// The MPD starts at zero. Add this start to get session playback time.
    pub playback_us: Range<i64>,
    pub manifest_url: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PlaybackSession {
    pub id: String,
    /// Resolve against the daemon's HTTP origin.
    pub manifest_url: String,
    /// One gap-free DASH presentation per continuous playback interval.
    pub windows: Vec<PlaybackWindow>,
    pub idle_timeout_seconds: u64,
    #[serde(flatten)]
    pub detail: RecordingDetail,
}
