mod archive;
mod chat;
mod encoding;
mod playback;
mod retention;
mod sources;

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use super::{
    AudioTrack, BroadcastId, FragmentId, Interval, Recording, Recovery, Result, Source, Timeline,
};
pub use archive::{
    ArchiveCuePoint, ArchiveHeaderJournal, ArchiveHeaderPhase, ArchiveJobRecord, ArchiveSnapshot,
    ArchiveStreamState, archive_snapshot, validate_archive_file_name,
};
pub use chat::{ChatUpdate, ChatWriter, ObservedEvent, chat_history};
pub use encoding::{
    NextEncodeJob, PlannedEncodeJob, RecordingEncodePlan, SeparateAudioInput,
    inspect_encoding_recording,
};
pub use playback::{SourceFile, SourceSnapshot, recording_summary, source_snapshot};
pub use retention::{
    OwnedRecording, archive_files, finish_recording, owned_recording, owned_sources,
    recording_usage,
};
pub use sources::{AudioFragment, SourceFragment};

const VERSION: i64 = 6;

/// One SQLite database in each recording directory. No media request URLs,
/// credentials or personal playback state belong here.
pub struct Journal {
    db: Connection,
    recording: Recording,
    directory: PathBuf,
    unchecked: Vec<sources::Entry>,
}

fn connect(directory: &Path, create: bool) -> Result<Connection> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if create {
        fs::create_dir_all(directory)?;
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let db = Connection::open_with_flags(directory.join("journal.sqlite3"), flags)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "synchronous", "FULL")?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    Ok(db)
}

/// HTTP readers must never initialize, upgrade or recover a recording.
fn reader(directory: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        directory.join("journal.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

fn journal_version(db: &Connection) -> Result<i64> {
    let version = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if !(1..=VERSION).contains(&version) {
        return Err("unsupported recording journal version".into());
    }
    Ok(version)
}

impl Journal {
    fn load(db: Connection, recording: Recording, directory: &Path) -> Result<Self> {
        let mut journal = Self {
            db,
            recording,
            directory: directory.to_owned(),
            unchecked: Vec::new(),
        };
        journal.prepare_sources()?;
        Ok(journal)
    }

    /// Immutable identity and time anchors, including after a restart.
    pub fn recording(&self) -> &Recording {
        &self.recording
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn create(directory: &Path, recording: Recording) -> Result<Self> {
        validate_label(&recording.broadcast.platform)?;
        validate_label(&recording.broadcast.id)?;
        let mut db = connect(directory, true)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != 0 || tx.prepare("SELECT 1 FROM sqlite_schema")?.exists([])? {
            return Err("recording database already exists".into());
        }
        tx.execute_batch(include_str!("schema.sql"))?;
        tx.execute_batch(include_str!("sources.sql"))?;
        tx.execute_batch(include_str!("chat.sql"))?;
        tx.execute_batch(include_str!("playback.sql"))?;
        tx.execute_batch(include_str!("retention.sql"))?;
        tx.execute_batch(include_str!("archive.sql"))?;
        tx.execute(
            "INSERT INTO recording (singleton, platform, broadcast_id, platform_start_utc_us,
                                    capture_start_utc_us) VALUES (1, ?1, ?2, ?3, ?4)",
            params![
                recording.broadcast.platform,
                recording.broadcast.id,
                recording.platform_start_utc_us,
                recording.capture_start_utc_us,
            ],
        )?;
        tx.commit()?;
        Self::load(db, recording, directory)
    }

    /// Reconnecting must preserve both the original start and first capture.
    pub fn open(directory: &Path, expected: &BroadcastId) -> Result<Self> {
        let (db, recording) = Self::open_upgraded(directory, expected)?;
        Self::load(db, recording, directory)
    }

    /// Open a recording journal for incremental Matroska archive operations
    /// without touching `source/*.part` staging files owned by an active
    /// capture worker.
    pub fn open_archive(directory: &Path, expected: &BroadcastId) -> Result<Self> {
        let (db, recording) = Self::open_upgraded(directory, expected)?;
        Ok(Self {
            db,
            recording,
            directory: directory.to_owned(),
            unchecked: Vec::new(),
        })
    }

    fn open_upgraded(directory: &Path, expected: &BroadcastId) -> Result<(Connection, Recording)> {
        let mut db = connect(directory, false)?;
        let version = journal_version(&db)?;
        let recording = Self::read_recording(&db, expected)?;
        if version < VERSION {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current = journal_version(&tx)?;
            if current < VERSION {
                if current == 1 {
                    tx.execute_batch(include_str!("sources.sql"))?;
                }
                if current < 3 {
                    tx.execute_batch(include_str!("chat.sql"))?;
                }
                if current < 4 {
                    tx.execute_batch(include_str!("playback.sql"))?;
                }
                if current < 5 {
                    tx.execute_batch(include_str!("retention.sql"))?;
                }
                tx.execute_batch(include_str!("archive.sql"))?;
            }
            tx.commit()?;
        }
        Ok((db, recording))
    }

    fn read_recording(db: &Connection, expected: &BroadcastId) -> Result<Recording> {
        let recording = db.query_row(
            "SELECT platform, broadcast_id, platform_start_utc_us, capture_start_utc_us
             FROM recording WHERE singleton = 1",
            [],
            |row| {
                Ok(Recording {
                    broadcast: BroadcastId {
                        platform: row.get(0)?,
                        id: row.get(1)?,
                    },
                    platform_start_utc_us: row.get(2)?,
                    capture_start_utc_us: row.get(3)?,
                })
            },
        )?;
        if &recording.broadcast != expected {
            return Err("journal belongs to another broadcast".into());
        }
        Ok(recording)
    }

    /// Returns false for an identical delivery, even if recovery has since
    /// advanced. A retry cannot overwrite a repair or claim another interval.
    pub fn insert(&mut self, interval: &Interval) -> Result<bool> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = Self::insert_interval(&tx, &self.recording, interval)?;
        tx.commit()?;
        Ok(inserted)
    }

    fn insert_interval(
        tx: &Connection,
        recording: &Recording,
        interval: &Interval,
    ) -> Result<bool> {
        validate_interval(recording, interval)?;
        let span = &interval.broadcast_us;
        let fragment = interval
            .fragment
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        // Intervals are disjoint. Only the last start before our end can
        // overlap us, so the primary key suffices even for late history.
        let previous = tx
            .query_row(
                "SELECT start_us, end_us, fragment FROM intervals
                 WHERE start_us < ?1 ORDER BY start_us DESC LIMIT 1",
                [span.end],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((start, end, existing)) = previous {
            if start == span.start && end == span.end && existing == fragment {
                return Ok(false);
            }
            if end > span.start {
                return Err("conflicting broadcast intervals".into());
            }
        }
        tx.execute(
            "INSERT INTO intervals (start_us, end_us, recovery, fragment) VALUES (?1, ?2, ?3, ?4)",
            params![span.start, span.end, interval.recovery.label(), fragment],
        )?;
        Ok(true)
    }

    /// Compare and update in one write. A stale worker cannot roll back a
    /// newer decision. Declaring loss is terminal and keeps the original data.
    pub fn set_recovery(
        &mut self,
        id: &FragmentId,
        expected: Recovery,
        next: Recovery,
    ) -> Result<()> {
        use Recovery::*;
        if !matches!(
            (expected, next),
            (Pending, Verified | Corrupt | Irrecoverable)
                | (Verified | Repaired, Corrupt)
                | (Corrupt, Repaired | Irrecoverable)
        ) {
            return Err("invalid recovery transition".into());
        }
        let changed = self.db.execute(
            "UPDATE intervals SET recovery = ?1 WHERE fragment_id = ?2 AND recovery = ?3
             AND (?1 NOT IN ('verified', 'repaired') OR NOT EXISTS (
                 SELECT 1 FROM source_files WHERE track = 'video' AND start_us = intervals.start_us
             ))",
            params![next.label(), serde_json::to_string(id)?, expected.label()],
        )?;
        if changed != 1 {
            return Err("unknown fragment or stale recovery state".into());
        }
        Ok(())
    }

    /// Chat history may arrive before any media and in any order.
    pub fn observe_chat(&mut self, utc_us: i64) -> Result<()> {
        Self::observe_chat_on(&self.db, utc_us)
    }

    /// Flag a verified or repaired video interval as `Quality::Degraded` when
    /// dropped frames are detected so VOD repair can replace it and the
    /// archive frontier holds without loosening coverage checks.
    pub fn mark_interval_degraded(&mut self, start_us: i64) -> Result<bool> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT fragment FROM intervals
                 WHERE start_us = ?1 AND recovery IN ('verified', 'repaired')",
                [start_us],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(false);
        };
        let mut frag: super::Fragment = serde_json::from_str(&raw)?;
        if frag.quality == super::Quality::Degraded {
            return Ok(false);
        }
        frag.quality = super::Quality::Degraded;
        let updated = serde_json::to_string(&frag)?;
        tx.execute(
            "UPDATE intervals SET fragment = ?1 WHERE start_us = ?2",
            params![updated, start_us],
        )?;
        tx.execute("UPDATE recording SET revision = revision + 1", [])?;
        tx.commit()?;
        Ok(true)
    }

    fn observe_chat_on(db: &Connection, utc_us: i64) -> Result<()> {
        db.execute(
            "UPDATE recording SET earliest_chat_utc_us = ?1, revision = revision + 1
             WHERE earliest_chat_utc_us IS NULL OR earliest_chat_utc_us > ?1",
            [utc_us],
        )?;
        Ok(())
    }

    /// Read the revision and all its rows under one SQLite snapshot.
    pub fn timeline(&mut self) -> Result<Timeline> {
        if self.checking_sources() {
            return Err("source reconciliation in progress".into());
        }
        let tx = self.db.transaction()?;
        let (revision, earliest_chat) = tx.query_row(
            "SELECT revision, earliest_chat_utc_us FROM recording WHERE singleton = 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)),
        )?;
        let intervals = Self::read_intervals(&tx, &self.recording, 0)?;
        tx.commit()?;
        Timeline::new(
            self.recording.clone(),
            revision.try_into()?,
            earliest_chat,
            intervals,
        )
    }

    fn read_intervals(
        tx: &Connection,
        recording: &Recording,
        from_us: i64,
    ) -> Result<Vec<Interval>> {
        let mut intervals = Vec::new();
        {
            let mut statement = tx.prepare(
                "SELECT start_us, end_us, recovery, fragment FROM intervals
                 WHERE start_us >= ?1 ORDER BY start_us",
            )?;
            let mut rows = statement.query([from_us])?;
            while let Some(row) = rows.next()? {
                let recovery = match row.get_ref(2)?.as_str()? {
                    "pending" => Recovery::Pending,
                    "verified" => Recovery::Verified,
                    "corrupt" => Recovery::Corrupt,
                    "repaired" => Recovery::Repaired,
                    "irrecoverable" => Recovery::Irrecoverable,
                    _ => return Err("unknown recovery state".into()),
                };
                let interval = Interval {
                    broadcast_us: row.get(0)?..row.get(1)?,
                    recovery,
                    fragment: row
                        .get_ref(3)?
                        .as_str_or_null()?
                        .map(serde_json::from_str)
                        .transpose()?,
                };
                validate_interval(recording, &interval)?;
                intervals.push(interval);
            }
        }
        Ok(intervals)
    }
}

impl Recovery {
    fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Verified => "verified",
            Self::Corrupt => "corrupt",
            Self::Repaired => "repaired",
            Self::Irrecoverable => "irrecoverable",
        }
    }
}

// Only stable identifiers and technical labels, never request paths,
// authorization headers, query strings or playlist URLs.
fn validate_label(value: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return Err("invalid recording identifier or label".into());
    }
    Ok(())
}

fn validate_source(source: &Source) -> Result<()> {
    let (Source::Live(id) | Source::Vod(id)) = source;
    validate_label(id)
}

fn validate_interval(recording: &Recording, interval: &Interval) -> Result<()> {
    let span = &interval.broadcast_us;
    if span.start < 0
        || span.is_empty()
        || recording
            .platform_start_utc_us
            .checked_add(span.end)
            .is_none()
    {
        return Err("invalid broadcast interval".into());
    }
    let Some(fragment) = &interval.fragment else {
        return if interval.recovery == Recovery::Irrecoverable {
            Ok(())
        } else {
            Err("missing fragment metadata".into())
        };
    };
    validate_source(&fragment.id.source)?;
    validate_label(&fragment.id.rendition)?;
    let video = &fragment.video;
    validate_label(&video.codec)?;
    if [
        video.width,
        video.height,
        video.fps_num,
        video.fps_den,
        fragment.ticks_per_second,
    ]
    .contains(&0)
    {
        return Err("invalid video format or time base".into());
    }
    validate_audio(&fragment.audio)
}

fn validate_audio(tracks: &[AudioTrack]) -> Result<()> {
    for (index, track) in tracks.iter().enumerate() {
        validate_source(&track.source)?;
        validate_label(&track.id)?;
        validate_label(&track.role)?;
        validate_label(&track.codec)?;
        if let Some(language) = &track.language {
            validate_label(language)?;
        }
        if track.channels == 0 || track.sample_rate == 0 {
            return Err("invalid audio format".into());
        }
        if tracks[..index]
            .iter()
            .any(|other| other.source == track.source && other.id == track.id)
        {
            return Err("duplicate audio track".into());
        }
    }
    Ok(())
}
