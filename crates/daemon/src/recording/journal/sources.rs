//! One writer holds the recording lease from reconciliation through close.
//! Never derive a path from a remote URL or let a .part file become playable.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use ephemera_api::CaptureStatus;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Journal, validate_audio, validate_label, validate_source};
use crate::recording::{AudioTrack, Fragment, FragmentId, Interval, Quality, Recovery, Result};

#[derive(Debug, Serialize, Deserialize)]
pub struct AudioFragment {
    pub id: FragmentId,
    pub tracks: Vec<AudioTrack>,
    pub first_pts: i64,
    pub first_dts: Option<i64>,
    pub ticks_per_second: u32,
}

pub enum SourceFragment {
    Video(Fragment),
    Audio(AudioFragment),
}

pub(super) struct Entry {
    track: String,
    start: i64,
    size: i64,
    digest: [u8; 32],
    ready: bool,
}

impl Entry {
    fn path(&self, directory: &Path) -> Result<PathBuf> {
        Ok(directory
            .join("source")
            .join(file_name(&self.track, self.start)?))
    }

    fn matches(&self, path: &Path) -> Result<bool> {
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() {
            return Err("unexpected source file type".into());
        }
        if metadata.len() != u64::try_from(self.size)? {
            return Ok(false);
        }
        let mut hash = Sha256::new();
        let mut input = File::open(path)?;
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        Ok(hash.finalize()[..] == self.digest)
    }
}

pub(super) fn file_name(track: &str, start: i64) -> Result<String> {
    validate_label(track)?;
    Ok(format!("{track}-{start}.ts"))
}

impl Journal {
    /// A lower maximum in a later master is playable footage to keep for
    /// repair. There is no fixed target resolution or frame rate.
    pub fn observe_quality(&mut self, height: i64, width: i64, millifps: i64) -> Result<Quality> {
        let peak = self.db.query_row(
            "SELECT peak_height, peak_width, peak_millifps FROM recording",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )?;
        let current = (height, width, millifps);
        if current > peak {
            self.db.execute(
                "UPDATE recording SET peak_height = ?1, peak_width = ?2, peak_millifps = ?3",
                params![height, width, millifps],
            )?;
        }
        Ok(if current < peak {
            Quality::Degraded
        } else {
            Quality::Source
        })
    }

    /// None records a declared but unavailable rendition without inventing
    /// its timestamps. Never count history before the first observed window.
    pub fn observe_window(
        &mut self,
        track: &str,
        language: Option<&str>,
        role: &str,
        span: Option<Range<i64>>,
    ) -> Result<()> {
        validate_label(track)?;
        validate_label(role)?;
        if let Some(language) = language {
            validate_label(language)?;
        }
        let (start, end) = span
            .as_ref()
            .map(|s| (Some(s.start), Some(s.end)))
            .unwrap_or_default();
        self.db.execute(
            "INSERT INTO source_windows (track, first_us, last_us, language, role, unavailable)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(track) DO UPDATE SET
                 first_us = CASE WHEN first_us IS NULL OR ?2 < first_us THEN ?2 ELSE first_us END,
                 last_us = CASE WHEN last_us IS NULL OR ?3 > last_us THEN ?3 ELSE last_us END,
                 unavailable = ?6
             WHERE first_us IS NULL AND ?2 IS NOT NULL OR ?2 < first_us OR ?3 > last_us
                   OR unavailable != ?6",
            params![track, start, end, language, role, span.is_none()],
        )?;
        Ok(())
    }

    /// Retain earlier sidecars when a refreshed master stops offering them.
    /// A new playlist observation (or a verified muxed track) restores them.
    pub fn observe_audio_set(&mut self, ids: &[&str], muxed: &[AudioTrack]) -> Result<()> {
        let present: Vec<_> = muxed.iter().map(|a| a.id.as_str()).collect();
        self.db.execute(
            "UPDATE source_windows SET unavailable =
                CASE WHEN track IN (SELECT value FROM json_each(?1)) THEN 0 ELSE 1 END
             WHERE track != 'video' AND (
                (unavailable = 1 AND track IN (SELECT value FROM json_each(?1))) OR
                (unavailable = 0 AND track NOT IN (SELECT value FROM json_each(?2))))",
            params![
                serde_json::to_string(&present)?,
                serde_json::to_string(ids)?
            ],
        )?;
        Ok(())
    }

    pub fn has_source(&self, track: &str, start: i64) -> Result<bool> {
        Ok(self
            .db
            .prepare("SELECT 1 FROM source_files WHERE track = ?1 AND start_us = ?2 AND ready = 1")?
            .exists(params![track, start])?)
    }

    pub fn capture_status(&self) -> Result<CaptureStatus> {
        if self.checking_sources() {
            return Err("source reconciliation in progress".into());
        }
        let mut status = CaptureStatus::default();
        let mut totals = self.db.prepare(
            "SELECT track, unavailable, fragments, stored_bytes,
                    coalesce(last_us - first_us, 0) - captured_us, captured_us FROM source_windows",
        )?;
        let mut rows = totals.query([])?;
        while let Some(row) = rows.next()? {
            let bytes = row.get::<_, i64>(3)?;
            status.stored_bytes += bytes;
            // A single large keyframe and an untrusted BANDWIDTH declaration
            // must not drive eviction. Measure each independent playlist.
            let duration = row.get::<_, i64>(5)?;
            if duration >= 30_000_000 {
                let rate = i128::from(bytes) * 1_000_000 / i128::from(duration);
                status.media_bytes_per_second = status
                    .media_bytes_per_second
                    .saturating_add(rate.try_into()?);
            }
            if row.get_ref(0)?.as_str()? == "video" {
                status.video_fragments = row.get(2)?;
                status.video_gap_us = row.get(4)?;
            } else {
                status.unavailable_audio += row.get::<_, i64>(1)?;
                status.audio_fragments += row.get::<_, i64>(2)?;
                status.audio_gap_us += row.get::<_, i64>(4)?;
            }
        }
        status.degraded_fragments = self.db.query_row(
            "SELECT count(*) FROM intervals WHERE json_extract(fragment, '$.quality') = 'degraded'
             AND recovery IN ('verified', 'repaired')",
            [],
            |row| row.get(0),
        )?;
        Ok(status)
    }

    /// Record the digest and technical metadata before touching the filesystem.
    /// The stored identity pins retries to the same content and clock.
    fn stage(&mut self, entry: &Entry, mut span: Range<i64>, media: SourceFragment) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !tx.prepare(
            "SELECT 1 FROM source_windows WHERE track = ?1 AND first_us <= ?2 AND last_us >= ?3",
        )?.exists(params![entry.track, span.start, span.end])? {
            return Err("source outside observed window".into());
        }
        // The previous live edge may have been saved before its successor
        // had a program timestamp. Reconcile only sub-millisecond rounding
        // at adjacent boundaries, regardless of download order.
        tx.execute(
            "UPDATE source_files SET end_us = ?2 WHERE track = ?1 AND start_us = (
                SELECT max(start_us) FROM source_files WHERE track = ?1 AND start_us < ?2
             ) AND abs(end_us - ?2) BETWEEN 1 AND 1000",
            params![entry.track, span.start],
        )?;
        let next: Option<i64> = tx.query_row(
            "SELECT min(start_us) FROM source_files WHERE track = ?1 AND start_us > ?2",
            params![entry.track, span.start],
            |row| row.get(0),
        )?;
        if let Some(next) = next
            && next.abs_diff(span.end) <= 1000
        {
            span.end = next;
        }
        let audio = match media {
            SourceFragment::Video(fragment) => {
                let interval = Interval {
                    broadcast_us: span.clone(),
                    fragment: Some(fragment),
                    recovery: Recovery::Pending,
                };
                if !Self::insert_interval(&tx, &self.recording, &interval)?
                    && !tx
                        .prepare(
                            "SELECT 1 FROM source_files WHERE track = 'video' AND start_us = ?1",
                        )?
                        .exists([span.start])?
                {
                    return Err("source conflicts with existing journal entry".into());
                }
                None
            }
            SourceFragment::Audio(audio) => {
                validate_source(&audio.id.source)?;
                validate_audio(&audio.tracks)?;
                if audio.tracks.is_empty() || audio.ticks_per_second == 0 || entry.track == "video"
                {
                    return Err("invalid separate audio".into());
                }
                Some(serde_json::to_string(&audio)?)
            }
        };
        let overlap = tx
            .query_row(
                "SELECT start_us, end_us, sha256, audio FROM source_files
             WHERE track = ?1 AND start_us < ?2 ORDER BY start_us DESC LIMIT 1",
                params![entry.track, span.end],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((start, end, hash, metadata)) = overlap
            && end > span.start
        {
            if start != span.start || end != span.end || hash != entry.digest || metadata != audio {
                return Err("conflicting source fragment".into());
            }
        } else {
            let path = entry.path(&self.directory)?;
            if path.try_exists()? || path.with_extension("part").try_exists()? {
                return Err("unowned file at source destination".into());
            }
            tx.execute(
                "INSERT INTO source_files (track, start_us, end_us, bytes, sha256, audio)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    entry.track,
                    entry.start,
                    span.end,
                    entry.size,
                    entry.digest.as_slice(),
                    audio
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Publish bytes and their place on the timeline in the same transaction.
    fn set_ready(&mut self, entry: &Entry, ready: bool) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if entry.track == "video" {
            tx.execute(
                "UPDATE intervals SET recovery = CASE
                    WHEN NOT ?2 THEN 'corrupt'
                    WHEN recovery = 'pending' THEN 'verified' ELSE 'repaired' END
                 WHERE start_us = ?1 AND ((?2 AND recovery IN ('pending','corrupt'))
                    OR (NOT ?2 AND recovery IN ('pending','verified','repaired')))",
                params![entry.start, ready],
            )?;
        } else {
            tx.execute(
                "UPDATE source_files SET ready = ?3 WHERE track = ?1 AND start_us = ?2 AND ready != ?3",
                params![entry.track, entry.start, ready],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn save_source(
        &mut self,
        span: Range<i64>,
        media: SourceFragment,
        bytes: &[u8],
    ) -> Result<()> {
        let track = match &media {
            SourceFragment::Video(_) => "video",
            SourceFragment::Audio(audio) => &audio.id.rendition,
        };
        let entry = Entry {
            track: track.to_owned(),
            start: span.start,
            size: bytes.len().try_into()?,
            digest: Sha256::digest(bytes).into(),
            ready: false,
        };
        let path = entry.path(&self.directory)?;
        self.stage(&entry, span, media)?;
        let temporary = path.with_extension("part");
        if temporary.try_exists()? || path.try_exists()? {
            self.reconcile_file(&entry)?;
            if self.has_source(&entry.track, entry.start)? {
                return Ok(());
            }
        }
        let mut file = File::create_new(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, &path)?;
        File::open(path.parent().unwrap())?.sync_all()?;
        self.set_ready(&entry, true)
    }

    fn reconcile_file(&mut self, entry: &Entry) -> Result<()> {
        let path = entry.path(&self.directory)?;
        let temporary = path.with_extension("part");
        let mut ready = entry.matches(&path)?;
        let staged = temporary.try_exists()?;
        if staged {
            if !ready && entry.matches(&temporary)? {
                File::open(&temporary)?.sync_all()?;
                fs::rename(&temporary, &path)?;
                ready = true;
            } else {
                fs::remove_file(&temporary)?;
            }
        }
        if staged || (!entry.ready && ready) {
            // A crash may also have occurred just after rename, before
            // the parent directory was synced.
            File::open(path.parent().unwrap())?.sync_all()?;
        }
        if !entry.ready || !ready {
            self.set_ready(entry, ready)?;
        }
        Ok(())
    }

    /// Called with the exclusive writer lease before publishing a reopened
    /// recording. Only staging paths with a committed intent belong to us.
    pub(super) fn prepare_sources(&mut self) -> Result<()> {
        let directory = self.directory.join("source");
        if !directory.try_exists()? {
            fs::create_dir(&directory)?;
            File::open(&self.directory)?.sync_all()?;
        }
        if !directory.symlink_metadata()?.is_dir() {
            return Err("unexpected source directory type".into());
        }
        self.unchecked = self
            .db
            .prepare(
                "SELECT track, start_us, bytes, sha256, ready FROM source_files ORDER BY start_us",
            )?
            .query_map([], |row| {
                Ok(Entry {
                    track: row.get(0)?,
                    start: row.get(1)?,
                    size: row.get(2)?,
                    digest: row.get(3)?,
                    ready: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(())
    }

    pub fn checking_sources(&self) -> bool {
        !self.unchecked.is_empty()
    }

    /// Yield to live acquisition between files. Start with the newest media
    /// so the live window still has a chance to repair damaged fragments.
    pub fn check_next_source(&mut self) -> Result<()> {
        if let Some(entry) = self.unchecked.pop()
            && let Err(error) = self.reconcile_file(&entry)
        {
            self.unchecked.push(entry);
            return Err(error);
        }
        Ok(())
    }

    pub fn reconcile_sources(&mut self) -> Result<()> {
        while self.checking_sources() {
            self.check_next_source()?;
        }
        Ok(())
    }
}
