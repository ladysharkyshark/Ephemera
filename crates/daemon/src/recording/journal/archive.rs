//! Persistent checkpoint, byte-range and cue state for incremental Matroska archives.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::{BroadcastId, Journal, Result, journal_version, reader, validate_label};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveStreamState {
    pub stream: String,
    pub file_name: String,
    pub segment_data_offset: u64,
    pub reserved_bytes: u64,
    pub tracks_offset: u64,
    pub timestamp_scale_ns: u64,
    pub origin_broadcast_us: i64,
    pub committed_bytes: u64,
    pub committed_end_us: i64,
    pub tracks_ebml: Vec<u8>,
    pub track_layout_json: String,
    pub audio_state_json: String,
    pub finalized: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveJobRecord {
    pub stream: String,
    pub job_index: u64,
    pub source_start_us: i64,
    pub source_end_us: i64,
    pub archive_start_ticks: u64,
    pub archive_end_ticks: u64,
    pub byte_start: u64,
    pub byte_end: u64,
    pub cluster_count: u64,
    pub source_fragments: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveCuePoint {
    pub stream: String,
    pub cue_ticks: u64,
    pub track_number: u64,
    pub cluster_rel_offset: u64,
    pub relative_position: u64,
    pub job_index: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveHeaderPhase {
    Idle,
    TailAppended,
    HeaderPatching,
    Finalized,
}

impl ArchiveHeaderPhase {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::TailAppended => "tail_appended",
            Self::HeaderPatching => "header_patching",
            Self::Finalized => "finalized",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "idle" => Ok(Self::Idle),
            "tail_appended" => Ok(Self::TailAppended),
            "header_patching" => Ok(Self::HeaderPatching),
            "finalized" => Ok(Self::Finalized),
            _ => Err("unknown archive header journal phase".into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveHeaderJournal {
    pub stream: String,
    pub phase: ArchiveHeaderPhase,
    pub tail_offset: u64,
    pub final_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveSnapshot {
    pub streams: Vec<ArchiveStreamState>,
    pub jobs: Vec<ArchiveJobRecord>,
    pub cues: Vec<ArchiveCuePoint>,
}

pub fn validate_archive_file_name(name: &str) -> Result<()> {
    validate_label(name)?;
    if name.starts_with('.') || !name.ends_with(".mkv") || name.contains("..") {
        return Err("invalid archive file name".into());
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(()),
        _ => Err("invalid archive file name".into()),
    }
}

fn read_stream_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ArchiveStreamState> {
    Ok(ArchiveStreamState {
        stream: row.get(0)?,
        file_name: row.get(1)?,
        segment_data_offset: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
        reserved_bytes: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        tracks_offset: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
        timestamp_scale_ns: u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
        origin_broadcast_us: row.get(6)?,
        committed_bytes: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
        committed_end_us: row.get(8)?,
        tracks_ebml: row.get(9)?,
        track_layout_json: row.get(10)?,
        audio_state_json: row.get(11)?,
        finalized: row.get::<_, i64>(12)? != 0,
    })
}

fn read_job_row(row: &rusqlite::Row<'_>) -> Result<ArchiveJobRecord> {
    let fragments: Vec<String> = serde_json::from_str(row.get_ref(9)?.as_str()?)?;
    Ok(ArchiveJobRecord {
        stream: row.get(0)?,
        job_index: u64::try_from(row.get::<_, i64>(1)?)?,
        source_start_us: row.get(2)?,
        source_end_us: row.get(3)?,
        archive_start_ticks: u64::try_from(row.get::<_, i64>(4)?)?,
        archive_end_ticks: u64::try_from(row.get::<_, i64>(5)?)?,
        byte_start: u64::try_from(row.get::<_, i64>(6)?)?,
        byte_end: u64::try_from(row.get::<_, i64>(7)?)?,
        cluster_count: u64::try_from(row.get::<_, i64>(8)?)?,
        source_fragments: fragments,
    })
}

fn read_cue_row(row: &rusqlite::Row<'_>) -> Result<ArchiveCuePoint> {
    Ok(ArchiveCuePoint {
        stream: row.get(0)?,
        cue_ticks: u64::try_from(row.get::<_, i64>(1)?)?,
        track_number: u64::try_from(row.get::<_, i64>(2)?)?,
        cluster_rel_offset: u64::try_from(row.get::<_, i64>(3)?)?,
        relative_position: u64::try_from(row.get::<_, i64>(4)?)?,
        job_index: u64::try_from(row.get::<_, i64>(5)?)?,
    })
}

fn query_streams(db: &Connection) -> Result<Vec<ArchiveStreamState>> {
    let mut stmt = db.prepare(
        "SELECT stream, file_name, segment_data_offset, reserved_bytes, tracks_offset,
                timestamp_scale_ns, origin_broadcast_us, committed_bytes, committed_end_us,
                tracks_ebml, track_layout, audio_state, finalized
         FROM archive_streams ORDER BY stream",
    )?;
    let rows = stmt
        .query_map([], read_stream_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn query_jobs(db: &Connection, stream: Option<&str>) -> Result<Vec<ArchiveJobRecord>> {
    let mut out = Vec::new();
    let sql = if stream.is_some() {
        "SELECT stream, job_index, source_start_us, source_end_us, archive_start_ticks,
                archive_end_ticks, byte_start, byte_end, cluster_count, source_fragments
         FROM archive_jobs WHERE stream = ?1 ORDER BY job_index"
    } else {
        "SELECT stream, job_index, source_start_us, source_end_us, archive_start_ticks,
                archive_end_ticks, byte_start, byte_end, cluster_count, source_fragments
         FROM archive_jobs ORDER BY stream, job_index"
    };
    let mut stmt = db.prepare(sql)?;
    let mut rows = if let Some(stream) = stream {
        stmt.query([stream])?
    } else {
        stmt.query([])?
    };
    while let Some(row) = rows.next()? {
        out.push(read_job_row(row)?);
    }
    Ok(out)
}

fn query_cues(db: &Connection, stream: Option<&str>) -> Result<Vec<ArchiveCuePoint>> {
    let mut out = Vec::new();
    let sql = if stream.is_some() {
        "SELECT stream, cue_ticks, track_number, cluster_rel_offset, relative_position, job_index
         FROM archive_cues WHERE stream = ?1 ORDER BY cue_ticks, track_number, cluster_rel_offset"
    } else {
        "SELECT stream, cue_ticks, track_number, cluster_rel_offset, relative_position, job_index
         FROM archive_cues ORDER BY stream, cue_ticks, track_number, cluster_rel_offset"
    };
    let mut stmt = db.prepare(sql)?;
    let mut rows = if let Some(stream) = stream {
        stmt.query([stream])?
    } else {
        stmt.query([])?
    };
    while let Some(row) = rows.next()? {
        out.push(read_cue_row(row)?);
    }
    Ok(out)
}

impl Journal {
    pub fn archive_stream(&self, stream: &str) -> Result<Option<ArchiveStreamState>> {
        validate_label(stream)?;
        Ok(self
            .db
            .query_row(
                "SELECT stream, file_name, segment_data_offset, reserved_bytes, tracks_offset,
                        timestamp_scale_ns, origin_broadcast_us, committed_bytes, committed_end_us,
                        tracks_ebml, track_layout, audio_state, finalized
                 FROM archive_streams WHERE stream = ?1",
                [stream],
                read_stream_row,
            )
            .optional()?)
    }

    pub fn archive_stream_by_file(&self, file_name: &str) -> Result<Option<String>> {
        validate_archive_file_name(file_name)?;
        Ok(self
            .db
            .query_row(
                "SELECT stream FROM archive_streams WHERE file_name = ?1",
                [file_name],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn archive_intent(&self, stream: &str) -> Result<Option<String>> {
        validate_label(stream)?;
        Ok(self
            .db
            .query_row(
                "SELECT file_name FROM archive_intents WHERE stream = ?1",
                [stream],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn archive_intent_by_file(&self, file_name: &str) -> Result<Option<String>> {
        validate_archive_file_name(file_name)?;
        Ok(self
            .db
            .query_row(
                "SELECT stream FROM archive_intents WHERE file_name = ?1",
                [file_name],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn archive_intents(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .db
            .prepare("SELECT stream, file_name FROM archive_intents ORDER BY stream")?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Persist ownership intent BEFORE creating a brand-new MKV file on disk.
    /// Rejects conflicting stream/file ownership in the same immediate transaction.
    pub fn record_archive_intent(&mut self, stream: &str, file_name: &str) -> Result<()> {
        self.record_archive_intent_and_publish(stream, file_name, || Ok(()), || {})
    }

    /// Persist ownership intent and publish its directory entry inside one
    /// `IMMEDIATE` SQLite transaction so concurrent `finish_recording` checks
    /// never observe an intent row before its linked inode exists on disk.
    pub fn record_archive_intent_and_publish<P, C>(
        &mut self,
        stream: &str,
        file_name: &str,
        publish: P,
        rollback_publish: C,
    ) -> Result<()>
    where
        P: FnOnce() -> Result<()>,
        C: FnOnce(),
    {
        validate_label(stream)?;
        validate_archive_file_name(file_name)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx
            .prepare("SELECT 1 FROM archive_streams WHERE stream = ?1 OR file_name = ?2")?
            .exists(params![stream, file_name])?
        {
            return Err("archive stream or file already has a checkpoint".into());
        }
        if let Some(existing_file) = tx
            .query_row(
                "SELECT file_name FROM archive_intents WHERE stream = ?1",
                [stream],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        {
            if existing_file != file_name {
                return Err("archive stream already has an intent for another file".into());
            }
            publish()?;
            if let Err(err) = tx.commit() {
                rollback_publish();
                return Err(err.into());
            }
            return Ok(());
        }
        if let Some(owner) = tx
            .query_row(
                "SELECT stream FROM archive_intents WHERE file_name = ?1",
                [file_name],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            && owner != stream
        {
            return Err("archive file intent is already owned by another stream".into());
        }
        tx.execute(
            "INSERT INTO archive_intents (stream, file_name) VALUES (?1, ?2)",
            params![stream, file_name],
        )?;
        publish()?;
        if let Err(err) = tx.commit() {
            rollback_publish();
            return Err(err.into());
        }
        Ok(())
    }

    /// Remove a pending ownership intent after cleanly aborting an uncommitted creation.
    pub fn clear_archive_intent(&mut self, stream: &str) -> Result<()> {
        validate_label(stream)?;
        self.db
            .execute("DELETE FROM archive_intents WHERE stream = ?1", [stream])?;
        Ok(())
    }

    pub fn archive_streams(&self) -> Result<Vec<ArchiveStreamState>> {
        query_streams(&self.db)
    }

    pub fn archive_jobs(&self, stream: &str) -> Result<Vec<ArchiveJobRecord>> {
        validate_label(stream)?;
        query_jobs(&self.db, Some(stream))
    }

    pub fn archive_cues(&self, stream: &str) -> Result<Vec<ArchiveCuePoint>> {
        validate_label(stream)?;
        query_cues(&self.db, Some(stream))
    }

    pub fn archive_header_journal(&self, stream: &str) -> Result<Option<ArchiveHeaderJournal>> {
        validate_label(stream)?;
        let row = self
            .db
            .query_row(
                "SELECT stream, phase, tail_offset, final_bytes
                 FROM archive_header_journal WHERE stream = ?1",
                [stream],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(stream, phase, tail_offset, final_bytes)| {
            Ok(ArchiveHeaderJournal {
                stream,
                phase: ArchiveHeaderPhase::parse(&phase)?,
                tail_offset: u64::try_from(tail_offset)?,
                final_bytes: u64::try_from(final_bytes)?,
            })
        })
        .transpose()
    }

    /// Atomically commit one flushed archive job along with its updated stream
    /// checkpoint and keyframe cues. Call only after syncing the MKV bytes.
    pub fn commit_archive_job(
        &mut self,
        stream: &ArchiveStreamState,
        job: &ArchiveJobRecord,
        cues: &[ArchiveCuePoint],
    ) -> Result<()> {
        self.commit_archive_batch(&[(stream, job, cues)])
    }

    /// Atomically commit a primary job and any companion stream jobs created
    /// for late tracks in a single SQLite transaction.
    pub fn commit_archive_batch(
        &mut self,
        entries: &[(&ArchiveStreamState, &ArchiveJobRecord, &[ArchiveCuePoint])],
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (stream, job, cues) in entries {
            validate_label(&stream.stream)?;
            validate_archive_file_name(&stream.file_name)?;
            if job.stream != stream.stream {
                return Err("archive job stream mismatch".into());
            }
            for frag in &job.source_fragments {
                validate_label(frag)?;
            }
            let changed = tx.execute(
                "INSERT INTO archive_streams (
                    stream, file_name, segment_data_offset, reserved_bytes, tracks_offset,
                    timestamp_scale_ns, origin_broadcast_us, committed_bytes, committed_end_us,
                    tracks_ebml, track_layout, audio_state, finalized
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(stream) DO UPDATE SET
                    committed_bytes = excluded.committed_bytes,
                    committed_end_us = excluded.committed_end_us,
                    audio_state = excluded.audio_state
                 WHERE finalized = 0
                   AND file_name = excluded.file_name
                   AND segment_data_offset = excluded.segment_data_offset
                   AND reserved_bytes = excluded.reserved_bytes
                   AND tracks_offset = excluded.tracks_offset
                   AND timestamp_scale_ns = excluded.timestamp_scale_ns
                   AND tracks_ebml = excluded.tracks_ebml",
                params![
                    stream.stream,
                    stream.file_name,
                    i64::try_from(stream.segment_data_offset)?,
                    i64::try_from(stream.reserved_bytes)?,
                    i64::try_from(stream.tracks_offset)?,
                    i64::try_from(stream.timestamp_scale_ns)?,
                    stream.origin_broadcast_us,
                    i64::try_from(stream.committed_bytes)?,
                    stream.committed_end_us,
                    stream.tracks_ebml,
                    stream.track_layout_json,
                    stream.audio_state_json,
                    i64::from(stream.finalized),
                ],
            )?;
            if changed != 1 {
                return Err("archive stream finalized or checkpoint mismatch".into());
            }
            tx.execute(
                "DELETE FROM archive_intents WHERE stream = ?1 AND file_name = ?2",
                params![stream.stream, stream.file_name],
            )?;
            let fragments_json = serde_json::to_string(&job.source_fragments)?;
            tx.execute(
                "INSERT INTO archive_jobs (
                    stream, job_index, source_start_us, source_end_us, archive_start_ticks,
                    archive_end_ticks, byte_start, byte_end, cluster_count, source_fragments
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    job.stream,
                    i64::try_from(job.job_index)?,
                    job.source_start_us,
                    job.source_end_us,
                    i64::try_from(job.archive_start_ticks)?,
                    i64::try_from(job.archive_end_ticks)?,
                    i64::try_from(job.byte_start)?,
                    i64::try_from(job.byte_end)?,
                    i64::try_from(job.cluster_count)?,
                    fragments_json,
                ],
            )?;
            for cue in *cues {
                if cue.stream != stream.stream || cue.job_index != job.job_index {
                    return Err("archive cue stream or job mismatch".into());
                }
                tx.execute(
                    "INSERT INTO archive_cues (
                        stream, cue_ticks, track_number, cluster_rel_offset,
                        relative_position, job_index
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        cue.stream,
                        i64::try_from(cue.cue_ticks)?,
                        i64::try_from(cue.track_number)?,
                        i64::try_from(cue.cluster_rel_offset)?,
                        i64::try_from(cue.relative_position)?,
                        i64::try_from(cue.job_index)?,
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Record a header mutation phase before/after patching reserved front bytes.
    pub fn set_archive_header_journal(
        &mut self,
        entry: &ArchiveHeaderJournal,
        finalized: bool,
    ) -> Result<()> {
        validate_label(&entry.stream)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO archive_header_journal (stream, phase, tail_offset, final_bytes)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(stream) DO UPDATE SET
                phase = excluded.phase,
                tail_offset = excluded.tail_offset,
                final_bytes = excluded.final_bytes",
            params![
                entry.stream,
                entry.phase.label(),
                i64::try_from(entry.tail_offset)?,
                i64::try_from(entry.final_bytes)?,
            ],
        )?;
        if finalized {
            let changed = tx.execute(
                "UPDATE archive_streams SET finalized = 1, committed_bytes = ?2
                 WHERE stream = ?1",
                params![entry.stream, i64::try_from(entry.final_bytes)?],
            )?;
            if changed != 1 {
                return Err("unknown archive stream".into());
            }
        }
        tx.commit()?;
        Ok(())
    }
}

/// Read-only archive snapshot for playback and inspection. Leaves v1..v5 journals untouched.
pub fn archive_snapshot(directory: &Path, expected: &BroadcastId) -> Result<ArchiveSnapshot> {
    let mut db = reader(directory)?;
    let tx = db.transaction()?;
    let version = journal_version(&tx)?;
    Journal::read_recording(&tx, expected)?;
    if version < 6 {
        return Ok(ArchiveSnapshot::default());
    }
    let streams = query_streams(&tx)?;
    let jobs = query_jobs(&tx, None)?;
    let cues = query_cues(&tx, None)?;
    tx.commit()?;
    Ok(ArchiveSnapshot {
        streams,
        jobs,
        cues,
    })
}
