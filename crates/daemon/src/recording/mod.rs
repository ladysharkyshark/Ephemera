//! A recording has one broadcast clock. Raw media timestamps can restart and
//! playback offsets can move when history arrives. Neither is a resume key.

mod journal;
mod timeline;

use std::ops::Range;

use serde::{Deserialize, Serialize};

pub use ephemera_api::playback::{PlayableRange, Source, Video};
pub use journal::{
    ArchiveCuePoint, ArchiveHeaderJournal, ArchiveHeaderPhase, ArchiveJobRecord, ArchiveSnapshot,
    ArchiveStreamState, AudioFragment, ChatUpdate, ChatWriter, Journal, NextEncodeJob,
    ObservedEvent, OwnedRecording, PlannedEncodeJob, RecordingEncodePlan, SeparateAudioInput,
    SourceFile, SourceFragment, SourceSnapshot, archive_files, archive_snapshot, chat_history,
    finish_recording, inspect_encoding_recording, owned_recording, owned_sources,
    recording_summary, recording_usage, source_snapshot, validate_archive_file_name,
};
pub use timeline::{Position, Timeline};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Capture and on-demand playback share one bound per source fragment.
pub const SEGMENT_LIMIT: usize = 16 << 20;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BroadcastId {
    pub platform: String,
    pub id: String,
}

/// Absolute times are Unix microseconds. The platform start is the fixed
/// origin even when the first local capture is hours later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recording {
    pub broadcast: BroadcastId,
    pub platform_start_utc_us: i64,
    pub capture_start_utc_us: i64,
}

/// A source-local sequence may repeat after a discontinuity or in another
/// rendition. Use stable platform identifiers, never signed request URLs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FragmentId {
    pub source: Source,
    pub rendition: String,
    pub discontinuity: u64,
    pub sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrack {
    pub source: Source,
    pub id: String,
    pub language: Option<String>,
    pub role: String,
    pub codec: String,
    pub channels: u32,
    pub sample_rate: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Source,
    Degraded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fragment {
    pub id: FragmentId,
    pub video: Video,
    pub audio: Vec<AudioTrack>,
    pub quality: Quality,
    /// Keep dependent fragments in the archive but never advertise one as
    /// an independently seekable segment. Old journals lack this hint.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_preroll: bool,
    /// Original presentation and decode timestamps in source ticks.
    pub first_pts: i64,
    pub first_dts: Option<i64>,
    pub ticks_per_second: u32,
}

/// Only verified and repaired bytes can be played. Quality is independent
/// of integrity, so a verified degraded fragment remains available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    Pending,
    Verified,
    Corrupt,
    Repaired,
    Irrecoverable,
}

/// Half-open offsets from platform start, supplied by acquisition using a
/// known broadcast anchor. A permanent gap can lack fragment metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interval {
    pub broadcast_us: Range<i64>,
    pub fragment: Option<Fragment>,
    pub recovery: Recovery,
}

impl Interval {
    /// Anchor each fragment independently so PTS resets do not move content.
    pub fn broadcast_at_pts(&self, pts: i64) -> Option<i64> {
        let fragment = self.fragment.as_ref()?;
        let delta = i128::from(pts) - i128::from(fragment.first_pts);
        let us = (delta * 1_000_000).checked_div_euclid(i128::from(fragment.ticks_per_second))?;
        let offset = i64::try_from(i128::from(self.broadcast_us.start) + us).ok()?;
        self.broadcast_us.contains(&offset).then_some(offset)
    }
}
