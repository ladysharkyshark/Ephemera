//! Read-only views of a working recording. These never acquire the writer's
//! directory lock, run recovery, or open a platform connection.

use std::{collections::BTreeMap, fs::File, io::Read, ops::Range, path::Path};

use ephemera_api::playback::RecordingSummary;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use super::{
    AudioFragment, BroadcastId, Journal, Recording, Recovery, Result, Timeline, journal_version,
    reader, validate_audio, validate_label,
};
use crate::recording::SEGMENT_LIMIT;

impl Journal {
    pub fn observe_channel(&self, channel: &str) -> Result<()> {
        validate_label(channel)?;
        self.db.execute(
            "UPDATE recording SET channel = coalesce(channel, ?1), completed_utc_us = NULL
             WHERE channel IS NULL OR completed_utc_us IS NOT NULL",
            [channel],
        )?;
        Ok(())
    }
}

/// The hash belongs to the published URL. A later replacement must never
/// cause a retry to return different source bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFile {
    pub span: Range<i64>,
    pub bytes: u64,
    pub(super) track: String,
    pub(super) digest: [u8; 32],
}

impl SourceFile {
    pub fn file_name(&self) -> Result<String> {
        super::sources::file_name(&self.track, self.span.start)
    }

    pub fn read(&self, directory: &Path) -> Result<Vec<u8>> {
        let source = directory.join("source");
        let path = source.join(super::sources::file_name(&self.track, self.span.start)?);
        if self.bytes > SEGMENT_LIMIT as u64
            || directory
                .parent()
                .is_some_and(|p| !p.symlink_metadata().is_ok_and(|m| m.is_dir()))
            || !directory.symlink_metadata()?.is_dir()
            || !source.symlink_metadata()?.is_dir()
            || !path.symlink_metadata()?.is_file()
        {
            return Err("invalid source file".into());
        }
        let mut data = Vec::with_capacity(self.bytes as usize);
        File::open(path)?
            .take(self.bytes + 1)
            .read_to_end(&mut data)?;
        if data.len() as u64 != self.bytes || Sha256::digest(&data)[..] != self.digest {
            return Err("source file changed".into());
        }
        Ok(data)
    }
}

pub struct SourceSnapshot {
    pub summary: RecordingSummary,
    pub timeline: Timeline,
    pub video: BTreeMap<i64, SourceFile>,
    pub audio: Vec<(SourceFile, AudioFragment)>,
}

fn summary(db: &Connection, expected: &BroadcastId) -> Result<(Recording, RecordingSummary, i64)> {
    let version = journal_version(db)?;
    let recording = Journal::read_recording(db, expected)?;
    let (revision, earliest_chat_utc_us) = db.query_row(
        "SELECT revision, earliest_chat_utc_us FROM recording WHERE singleton = 1",
        [],
        |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)),
    )?;
    let channel: Option<String> = if version >= 4 {
        db.query_row(
            "SELECT channel FROM recording WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?
    } else {
        None
    };
    if let Some(slug) = &channel {
        validate_label(slug)?;
    }
    let (start, end_us, stored_bytes) = if version >= 2 {
        db.query_row(
            "SELECT (SELECT start_us FROM source_files WHERE track = 'video' AND ready = 1
                     ORDER BY start_us LIMIT 1),
                    (SELECT end_us FROM source_files WHERE track = 'video' AND ready = 1
                     ORDER BY start_us DESC LIMIT 1),
                    (SELECT coalesce(sum(stored_bytes), 0) FROM source_windows)",
            [],
            |row| Ok((row.get::<_, Option<i64>>(0)?, row.get(1)?, row.get(2)?)),
        )?
    } else {
        (None, None, 0)
    };
    let info = RecordingSummary {
        platform: expected.platform.clone(),
        broadcast_id: expected.id.clone(),
        channel,
        growing: false,
        revision: revision.try_into()?,
        platform_start_utc_us: recording.platform_start_utc_us,
        capture_start_utc_us: recording.capture_start_utc_us,
        earliest_chat_utc_us,
        earliest_video_utc_us: start.and_then(|t| recording.platform_start_utc_us.checked_add(t)),
        end_us,
        stored_bytes,
    };
    Ok((recording, info, version))
}

pub fn recording_summary(directory: &Path, expected: &BroadcastId) -> Result<RecordingSummary> {
    let mut db = reader(directory)?;
    let tx = db.transaction()?;
    Ok(summary(&tx, expected)?.1)
}

/// Fetch the mapping, video, and independently timed audio under the same
/// revision. On refresh pass the pinned revision and the start of its tail
/// in broadcast microseconds. An unchanged revision needs no media rows.
pub fn source_snapshot(
    directory: &Path,
    expected: &BroadcastId,
    since: Option<(u64, i64)>,
) -> Result<Option<SourceSnapshot>> {
    let mut db = reader(directory)?;
    let tx = db.transaction()?;
    let (recording, summary, version) = summary(&tx, expected)?;
    if since.is_some_and(|(known, _)| summary.revision == known) {
        return Ok(None);
    }
    let from_us = since.map_or(0, |(_, from)| from);
    let mut video = BTreeMap::new();
    let mut audio = Vec::new();
    if version >= 2 {
        let mut files = tx.prepare(
            "SELECT track, start_us, end_us, bytes, sha256, audio FROM source_files
             WHERE ready = 1 AND end_us > ?1 ORDER BY start_us, track",
        )?;
        let mut rows = files.query([from_us])?;
        while let Some(row) = rows.next()? {
            let file = SourceFile {
                track: row.get(0)?,
                span: row.get(1)?..row.get(2)?,
                bytes: row.get::<_, i64>(3)?.try_into()?,
                digest: row.get(4)?,
            };
            validate_label(&file.track)?;
            if file.bytes > SEGMENT_LIMIT as u64 {
                return Err("source too large".into());
            }
            if file.track == "video" {
                video.insert(file.span.start, file);
            } else {
                let metadata: AudioFragment = serde_json::from_str(row.get_ref(5)?.as_str()?)?;
                validate_audio(&metadata.tracks)?;
                if metadata.ticks_per_second == 0 || metadata.id.rendition != file.track {
                    return Err("invalid audio clock".into());
                }
                audio.push((file, metadata));
            }
        }
    }
    let mut intervals = Journal::read_intervals(&tx, &recording, from_us)?;
    tx.commit()?;
    // Metadata alone and unfinished writes are not playable. Keep permanent
    // gaps so the existing timeline can still map playback and chat.
    intervals.retain(|interval| {
        interval.recovery == Recovery::Irrecoverable
            || (matches!(interval.recovery, Recovery::Verified | Recovery::Repaired)
                && video
                    .get(&interval.broadcast_us.start)
                    .is_some_and(|file| file.span == interval.broadcast_us))
    });
    let timeline = Timeline::new(
        recording,
        summary.revision,
        summary.earliest_chat_utc_us,
        intervals,
    )?;
    Ok(Some(SourceSnapshot {
        summary,
        timeline,
        video,
        audio,
    }))
}
