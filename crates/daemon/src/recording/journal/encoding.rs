//! Read-only random-access job planning for progressive Matroska archival.
//!
//! Plans contiguous ~2-minute jobs aligned to independent video keyframes
//! without holding the writer lock or modifying the journal. Holds the
//! archive frontier at unresolved gaps or degraded quality fallbacks per
//! `PLAN.md`, and advances across explicitly marked `Irrecoverable` intervals.

use std::{collections::BTreeMap, ops::Range, path::Path};

use rusqlite::OptionalExtension;

use super::{
    ArchiveHeaderPhase, ArchiveStreamState, AudioFragment, BroadcastId, Journal, Recovery, Result,
    SourceFile, journal_version, reader, validate_archive_file_name, validate_audio,
    validate_label,
};
use crate::{
    archive::{JobSpec, MAIN_STREAM},
    recording::{AudioTrack, Fragment, Interval, Quality, SEGMENT_LIMIT, Video},
};

#[derive(Clone, Debug, PartialEq)]
pub struct SeparateAudioInput {
    pub track_id: String,
    pub tracks: Vec<AudioTrack>,
    pub ticks_per_second: u32,
    pub pts_window: Range<i64>,
    pub itsoffset_seconds: f64,
    pub files: Vec<SourceFile>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlannedEncodeJob {
    pub job_spec: JobSpec,
    pub video: Video,
    pub muxed_audio: Vec<AudioTrack>,
    pub ticks_per_second: u32,
    pub pts_window: Range<i64>,
    pub video_files: Vec<SourceFile>,
    pub audio_lookahead_file: Option<SourceFile>,
    pub separate_audio: Vec<SeparateAudioInput>,
    pub source_bytes: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum NextEncodeJob {
    Ready(Box<PlannedEncodeJob>),
    WaitingForBoundary,
    HeldAtGap,
    HeldDegraded,
    Idle,
    Finalized,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecordingEncodePlan {
    pub channel: Option<String>,
    pub completed_utc_us: Option<i64>,
    pub committed_jobs: u64,
    pub committed_end_us: Option<i64>,
    pub archive_bytes: u64,
    pub pending_media_us: u64,
    pub needs_recovery: bool,
    pub next: NextEncodeJob,
}

enum CutKind {
    /// Followed immediately by a verified keyframe segment in the same clock
    /// epoch (`lookahead` supplies any trailing ~50 ms interleaved TS audio).
    RandomAccess { lookahead: SourceFile, end_pts: i64 },
    /// Followed by an `Irrecoverable` gap, a discontinuity/PTS reset/track
    /// change, or the end of a completed recording.
    ClosedBoundary,
}

fn round_ticks(delta_us: i64, ticks_per_second: u32) -> Result<i64> {
    let num = i128::from(delta_us) * i128::from(ticks_per_second);
    let rounded = if num >= 0 {
        (num + 500_000) / 1_000_000
    } else {
        (num - 500_000) / 1_000_000
    };
    Ok(i64::try_from(rounded)?)
}

fn same_epoch(first: &Fragment, prev: &Fragment, next: &Fragment) -> bool {
    next.id.discontinuity == prev.id.discontinuity
        && next.ticks_per_second == first.ticks_per_second
        && next.first_pts > prev.first_pts
        && next.video == first.video
        && next.audio == first.audio
}

pub fn inspect_encoding_recording(
    directory: &Path,
    expected: &BroadcastId,
    target_job_us: i64,
) -> Result<RecordingEncodePlan> {
    let target_job_us = target_job_us.max(1_000_000);
    let mut db = reader(directory)?;
    let tx = db.transaction()?;
    let version = journal_version(&tx)?;
    let recording = Journal::read_recording(&tx, expected)?;

    let channel: Option<String> = if version >= 4 {
        tx.query_row(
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

    let completed_utc_us: Option<i64> = if version >= 5 {
        tx.query_row(
            "SELECT completed_utc_us FROM recording WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?
    } else {
        None
    };

    if version < 2 {
        return Ok(RecordingEncodePlan {
            channel,
            completed_utc_us,
            committed_jobs: 0,
            committed_end_us: None,
            archive_bytes: 0,
            pending_media_us: 0,
            needs_recovery: false,
            next: NextEncodeJob::Idle,
        });
    }

    let mut main_stream: Option<ArchiveStreamState> = None;
    let mut committed_jobs = 0u64;
    let mut archive_bytes = 0u64;
    let mut needs_recovery = false;

    if version >= 6 {
        let mut stmt = tx.prepare(
            "SELECT stream, file_name, segment_data_offset, reserved_bytes, tracks_offset,
                    timestamp_scale_ns, origin_broadcast_us, committed_bytes, committed_end_us,
                    tracks_ebml, track_layout, audio_state, finalized
             FROM archive_streams ORDER BY stream",
        )?;
        let streams = stmt
            .query_map([], |row| {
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
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for s in streams {
            if validate_archive_file_name(&s.file_name).is_ok() {
                if let Ok(meta) = directory.join(&s.file_name).symlink_metadata()
                    && meta.is_file()
                {
                    if !s.finalized && meta.len() > s.committed_bytes {
                        needs_recovery = true;
                    }
                    archive_bytes = archive_bytes.saturating_add(s.committed_bytes.min(meta.len()));
                } else {
                    archive_bytes = archive_bytes.saturating_add(s.committed_bytes);
                }
            }
            if s.stream == MAIN_STREAM {
                main_stream = Some(s);
            }
        }

        let job_count: i64 = tx.query_row(
            "SELECT count(*) FROM archive_jobs WHERE stream = ?1",
            [MAIN_STREAM],
            |row| row.get(0),
        )?;
        committed_jobs = u64::try_from(job_count).unwrap_or(0);

        let has_intent: bool = tx.prepare("SELECT 1 FROM archive_intents")?.exists([])?;
        let has_interrupted_header: bool = tx
            .prepare(
                "SELECT 1 FROM archive_header_journal
                 WHERE phase IN (?1, ?2)",
            )?
            .exists(
                [
                    ArchiveHeaderPhase::TailAppended,
                    ArchiveHeaderPhase::HeaderPatching,
                ]
                .map(|p| match p {
                    ArchiveHeaderPhase::TailAppended => "tail_appended",
                    ArchiveHeaderPhase::HeaderPatching => "header_patching",
                    _ => "idle",
                }),
            )?;
        if has_intent || has_interrupted_header {
            needs_recovery = true;
        }
    }

    if let Some(state) = &main_stream
        && state.finalized
    {
        return Ok(RecordingEncodePlan {
            channel,
            completed_utc_us,
            committed_jobs,
            committed_end_us: Some(state.committed_end_us),
            archive_bytes,
            pending_media_us: 0,
            needs_recovery,
            next: NextEncodeJob::Finalized,
        });
    }

    let frontier_us = main_stream.as_ref().map(|s| s.committed_end_us);
    let query_from_us = frontier_us.unwrap_or(0);

    let video_window_first_us: Option<i64> = tx
        .query_row(
            "SELECT first_us FROM source_windows WHERE track = 'video'",
            [],
            |row| row.get(0),
        )
        .optional()?
        .flatten();

    let mut separate_windows: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    {
        let mut sw = tx.prepare(
            "SELECT track, first_us, last_us FROM source_windows
             WHERE track != 'video' AND unavailable = 0 AND first_us IS NOT NULL AND last_us IS NOT NULL
             ORDER BY track",
        )?;
        let mut rows = sw.query([])?;
        while let Some(row) = rows.next()? {
            let track: String = row.get(0)?;
            validate_label(&track)?;
            separate_windows.insert(track, (row.get(1)?, row.get(2)?));
        }
    }

    let mut video_files: BTreeMap<i64, SourceFile> = BTreeMap::new();
    let mut separate_files: BTreeMap<String, Vec<(SourceFile, AudioFragment)>> = BTreeMap::new();
    let mut separate_anchors: BTreeMap<(String, u64), (i64, i64)> = BTreeMap::new();
    {
        let mut anchors = tx.prepare(
            "SELECT track, start_us, audio FROM source_files
             WHERE track != 'video' AND ready = 1 ORDER BY track, start_us",
        )?;
        let mut arows = anchors.query([])?;
        while let Some(row) = arows.next()? {
            let track: String = row.get(0)?;
            if !separate_windows.contains_key(&track) {
                continue;
            }
            let start_us: i64 = row.get(1)?;
            let meta: AudioFragment = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
            separate_anchors
                .entry((track, meta.id.discontinuity))
                .or_insert((start_us, meta.first_pts));
        }

        let audio_lookback = query_from_us.saturating_sub(2_000_000);
        let mut files = tx.prepare(
            "SELECT track, start_us, end_us, bytes, sha256, audio FROM source_files
             WHERE ready = 1 AND end_us > ?1 ORDER BY start_us, track",
        )?;
        let mut rows = files.query([audio_lookback])?;
        while let Some(row) = rows.next()? {
            let track: String = row.get(0)?;
            validate_label(&track)?;
            let span = row.get::<_, i64>(1)?..row.get::<_, i64>(2)?;
            let bytes: u64 = row.get::<_, i64>(3)?.try_into()?;
            if bytes > SEGMENT_LIMIT as u64 {
                return Err("source too large".into());
            }
            let file = SourceFile {
                track: track.clone(),
                span,
                bytes,
                digest: row.get(4)?,
            };
            if track == "video" {
                if file.span.end > query_from_us {
                    video_files.insert(file.span.start, file);
                }
            } else if separate_windows.contains_key(&track) {
                let metadata: AudioFragment = serde_json::from_str(row.get_ref(5)?.as_str()?)?;
                validate_audio(&metadata.tracks)?;
                if metadata.ticks_per_second == 0 || metadata.id.rendition != track {
                    return Err("invalid audio clock".into());
                }
                separate_files
                    .entry(track)
                    .or_default()
                    .push((file, metadata));
            }
        }
    }

    let has_pending_source_before = |limit_us: i64| -> Result<bool> {
        Ok(tx
            .prepare(
                "SELECT 1 FROM source_files
                 WHERE track = 'video' AND ready = 0 AND start_us < ?1",
            )?
            .exists([limit_us])?)
    };

    let intervals = Journal::read_intervals(&tx, &recording, 0)?;
    let relevant: Vec<&Interval> = intervals
        .iter()
        .filter(|iv| iv.broadcast_us.end > query_from_us)
        .collect();

    let is_verified_ready = |iv: &Interval| -> bool {
        matches!(iv.recovery, Recovery::Verified | Recovery::Repaired)
            && video_files
                .get(&iv.broadcast_us.start)
                .is_some_and(|f| f.span == iv.broadcast_us)
    };

    let pending_media_us: u64 = relevant
        .iter()
        .filter(|iv| is_verified_ready(iv))
        .map(|iv| {
            u64::try_from(
                iv.broadcast_us
                    .end
                    .saturating_sub(iv.broadcast_us.start.max(query_from_us)),
            )
            .unwrap_or(0)
        })
        .sum();

    if relevant.is_empty() {
        tx.commit()?;
        return Ok(RecordingEncodePlan {
            channel,
            completed_utc_us,
            committed_jobs,
            committed_end_us: frontier_us,
            archive_bytes,
            pending_media_us,
            needs_recovery,
            next: NextEncodeJob::Idle,
        });
    }

    // Locate the starting interval at or after `frontier_us`.
    let (start_idx, allow_gap_before) = match frontier_us {
        Some(committed_end_us) => {
            let mut cursor = committed_end_us;
            let mut idx = 0usize;
            while idx < relevant.len() {
                let iv = relevant[idx];
                if iv.broadcast_us.start < cursor {
                    return Ok(RecordingEncodePlan {
                        channel,
                        completed_utc_us,
                        committed_jobs,
                        committed_end_us: frontier_us,
                        archive_bytes,
                        pending_media_us,
                        needs_recovery,
                        next: NextEncodeJob::HeldAtGap,
                    });
                }
                if iv.broadcast_us.start == cursor && iv.recovery == Recovery::Irrecoverable {
                    cursor = iv.broadcast_us.end;
                    idx += 1;
                    continue;
                }
                break;
            }
            if idx >= relevant.len() {
                tx.commit()?;
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: frontier_us,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::Idle,
                });
            }
            let first = relevant[idx];
            if first.broadcast_us.start > cursor || !is_verified_ready(first) {
                tx.commit()?;
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: frontier_us,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::HeldAtGap,
                });
            }
            let Some(frag) = &first.fragment else {
                tx.commit()?;
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: frontier_us,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::HeldAtGap,
                });
            };
            if frag.quality == Quality::Degraded {
                tx.commit()?;
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: frontier_us,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::HeldDegraded,
                });
            }
            if frag.needs_preroll {
                tx.commit()?;
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: frontier_us,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::HeldAtGap,
                });
            }
            (idx, cursor > committed_end_us)
        }
        None => {
            let mut idx = 0usize;
            let mut irrecoverable_end = video_window_first_us.unwrap_or(0);
            while idx < relevant.len() {
                let iv = relevant[idx];
                if iv.recovery == Recovery::Irrecoverable {
                    if iv.broadcast_us.start <= irrecoverable_end {
                        irrecoverable_end = irrecoverable_end.max(iv.broadcast_us.end);
                    }
                    idx += 1;
                    continue;
                }
                if !is_verified_ready(iv) {
                    tx.commit()?;
                    return Ok(RecordingEncodePlan {
                        channel,
                        completed_utc_us,
                        committed_jobs,
                        committed_end_us: None,
                        archive_bytes,
                        pending_media_us,
                        needs_recovery,
                        next: NextEncodeJob::HeldAtGap,
                    });
                }
                let Some(frag) = &iv.fragment else {
                    idx += 1;
                    continue;
                };
                if frag.quality == Quality::Degraded {
                    tx.commit()?;
                    return Ok(RecordingEncodePlan {
                        channel,
                        completed_utc_us,
                        committed_jobs,
                        committed_end_us: None,
                        archive_bytes,
                        pending_media_us,
                        needs_recovery,
                        next: NextEncodeJob::HeldDegraded,
                    });
                }
                if frag.needs_preroll {
                    idx += 1;
                    continue;
                }
                break;
            }
            if idx >= relevant.len() {
                tx.commit()?;
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: None,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::Idle,
                });
            }
            let first = relevant[idx];
            if has_pending_source_before(first.broadcast_us.start)? {
                tx.commit()?;
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: None,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::WaitingForBoundary,
                });
            }
            // If live capture observed an earlier playlist start that is still
            // backfilling, wait briefly before locking Job 0's origin unless the
            // broadcast already ended or at least max(target, 30s) has arrived.
            if completed_utc_us.is_none()
                && irrecoverable_end < first.broadcast_us.start
                && video_window_first_us.is_some_and(|w0| w0 < first.broadcast_us.start)
                && i64::try_from(pending_media_us).unwrap_or(i64::MAX)
                    < target_job_us.max(30_000_000)
            {
                tx.commit()?;
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: None,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::WaitingForBoundary,
                });
            }
            (idx, false)
        }
    };

    tx.commit()?;

    // Walk contiguous verified intervals from `start_idx` to select a random-access cut.
    let first_iv = relevant[start_idx];
    let first_frag = first_iv.fragment.as_ref().unwrap();
    let first_file = video_files
        .get(&first_iv.broadcast_us.start)
        .unwrap()
        .clone();
    let job_start_us = first_iv.broadcast_us.start;

    let mut run: Vec<(&Interval, &Fragment, SourceFile)> = vec![(first_iv, first_frag, first_file)];
    let mut chosen: Option<(usize, CutKind)> = None;
    let mut blocked_after_run = false;

    for &next_iv in &relevant[start_idx + 1..] {
        let (prev_iv, prev_frag, _) = run.last().unwrap();
        let prev_end = prev_iv.broadcast_us.end;

        if next_iv.broadcast_us.start > prev_end {
            // Unresolved hole after `prev_iv`.
            blocked_after_run = true;
            break;
        }
        if next_iv.recovery == Recovery::Irrecoverable {
            // Permanently lost interval closes this playable island.
            chosen = Some((run.len() - 1, CutKind::ClosedBoundary));
            break;
        }
        if !is_verified_ready(next_iv) {
            blocked_after_run = true;
            break;
        }
        let Some(next_frag) = &next_iv.fragment else {
            blocked_after_run = true;
            break;
        };
        let next_file = video_files
            .get(&next_iv.broadcast_us.start)
            .unwrap()
            .clone();
        if next_frag.quality == Quality::Degraded {
            if !next_frag.needs_preroll {
                let cut = if same_epoch(first_frag, prev_frag, next_frag) {
                    CutKind::RandomAccess {
                        lookahead: next_file,
                        end_pts: next_frag.first_pts,
                    }
                } else {
                    CutKind::ClosedBoundary
                };
                chosen = Some((run.len() - 1, cut));
            } else {
                blocked_after_run = true;
            }
            break;
        }

        if !same_epoch(first_frag, prev_frag, next_frag) {
            if !next_frag.needs_preroll {
                chosen = Some((run.len() - 1, CutKind::ClosedBoundary));
            } else {
                blocked_after_run = true;
            }
            break;
        }

        if !next_frag.needs_preroll && (prev_end - job_start_us) >= target_job_us {
            chosen = Some((
                run.len() - 1,
                CutKind::RandomAccess {
                    lookahead: next_file,
                    end_pts: next_frag.first_pts,
                },
            ));
            break;
        }

        run.push((next_iv, next_frag, next_file));
    }

    // Drain final remaining segments once the broadcast is confirmed offline.
    if chosen.is_none() && !blocked_after_run && completed_utc_us.is_some() {
        chosen = Some((run.len() - 1, CutKind::ClosedBoundary));
    }

    let Some((end_idx, cut)) = chosen else {
        return Ok(RecordingEncodePlan {
            channel,
            completed_utc_us,
            committed_jobs,
            committed_end_us: frontier_us,
            archive_bytes,
            pending_media_us,
            needs_recovery,
            next: NextEncodeJob::WaitingForBoundary,
        });
    };

    run.truncate(end_idx + 1);
    let job_end_us = run.last().unwrap().0.broadcast_us.end;
    let t0 = first_frag.first_pts;
    let (t1, audio_lookahead_file) = match cut {
        CutKind::RandomAccess { lookahead, end_pts } => (end_pts, Some(lookahead)),
        CutKind::ClosedBoundary => (
            t0.checked_add(round_ticks(
                job_end_us - job_start_us,
                first_frag.ticks_per_second,
            )?)
            .ok_or("PTS window overflow")?,
            None,
        ),
    };
    if t1 <= t0 {
        return Err("non-positive job PTS window".into());
    }

    let mut source_fragments = Vec::with_capacity(run.len());
    let mut video_job_files = Vec::with_capacity(run.len());
    let mut source_bytes = 0u64;
    for (_, _, file) in run {
        source_fragments.push(file.file_name()?);
        source_bytes = source_bytes.saturating_add(file.bytes);
        video_job_files.push(file);
    }

    // Collect and validate any active separate audio sidecar tracks covering [job_start_us..job_end_us).
    let mut separate_audio = Vec::new();
    for (track_id, &(win_first_us, win_last_us)) in &separate_windows {
        let Some(entries) = separate_files.get(track_id) else {
            if completed_utc_us.is_none() {
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: frontier_us,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::WaitingForBoundary,
                });
            }
            continue;
        };
        let overlapping: Vec<&(SourceFile, AudioFragment)> = entries
            .iter()
            .filter(|(f, _)| {
                f.span.end > job_start_us.saturating_sub(500_000)
                    && f.span.start < job_end_us.saturating_add(500_000)
            })
            .collect();
        let covered: Vec<&(SourceFile, AudioFragment)> = entries
            .iter()
            .filter(|(f, _)| f.span.end > job_start_us && f.span.start < job_end_us)
            .collect();
        if covered.is_empty() {
            if completed_utc_us.is_none() && win_last_us > job_start_us {
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: frontier_us,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::WaitingForBoundary,
                });
            }
            continue;
        }
        let first_cov = covered[0];
        let last_cov = covered.last().unwrap();
        let disc = first_cov.1.id.discontinuity;
        let same_disc: Vec<&(SourceFile, AudioFragment)> = overlapping
            .into_iter()
            .filter(|(_, m)| m.id.discontinuity == disc)
            .collect();
        let required_start = job_start_us.max(win_first_us);
        let required_end = if completed_utc_us.is_some() {
            job_end_us.min(win_last_us)
        } else {
            job_end_us
        };
        // Require contiguous coverage across [required_start..required_end) within 25 ms tolerance.
        if first_cov.0.span.start > required_start + 25_000
            || last_cov.0.span.end + 25_000 < required_end
            || same_disc
                .windows(2)
                .any(|w| w[1].0.span.start > w[0].0.span.end + 2_000)
        {
            if completed_utc_us.is_none() {
                return Ok(RecordingEncodePlan {
                    channel,
                    completed_utc_us,
                    committed_jobs,
                    committed_end_us: frontier_us,
                    archive_bytes,
                    pending_media_us,
                    needs_recovery,
                    next: NextEncodeJob::WaitingForBoundary,
                });
            }
            return Ok(RecordingEncodePlan {
                channel,
                completed_utc_us,
                committed_jobs,
                committed_end_us: frontier_us,
                archive_bytes,
                pending_media_us,
                needs_recovery,
                next: NextEncodeJob::HeldAtGap,
            });
        }
        let a_ticks = first_cov.1.ticks_per_second;
        let (anchor_start_us, anchor_pts) = separate_anchors
            .get(&(track_id.clone(), disc))
            .copied()
            .unwrap_or((first_cov.0.span.start, first_cov.1.first_pts));
        let s_t0 = anchor_pts
            .checked_add(round_ticks(job_start_us - anchor_start_us, a_ticks)?)
            .ok_or("audio PTS start overflow")?;
        let s_t1 = anchor_pts
            .checked_add(round_ticks(job_end_us - anchor_start_us, a_ticks)?)
            .ok_or("audio PTS end overflow")?;
        if s_t1 <= s_t0 {
            return Err("non-positive separate audio PTS window".into());
        }
        let itsoffset_seconds = (t0 as f64 / f64::from(first_frag.ticks_per_second))
            - (s_t0 as f64 / f64::from(a_ticks));
        let mut files = Vec::with_capacity(same_disc.len());
        for (f, _) in same_disc {
            if f.span.start >= job_start_us && f.span.end <= job_end_us {
                source_fragments.push(f.file_name()?);
            }
            source_bytes = source_bytes.saturating_add(f.bytes);
            files.push(f.clone());
        }
        separate_audio.push(SeparateAudioInput {
            track_id: track_id.clone(),
            tracks: first_cov.1.tracks.clone(),
            ticks_per_second: a_ticks,
            pts_window: s_t0..s_t1,
            itsoffset_seconds,
            files,
        });
    }

    let planned = PlannedEncodeJob {
        job_spec: JobSpec {
            source_span_us: job_start_us..job_end_us,
            source_fragments,
            allow_gap_before,
        },
        video: first_frag.video.clone(),
        muxed_audio: first_frag.audio.clone(),
        ticks_per_second: first_frag.ticks_per_second,
        pts_window: t0..t1,
        video_files: video_job_files,
        audio_lookahead_file,
        separate_audio,
        source_bytes,
    };

    Ok(RecordingEncodePlan {
        channel,
        completed_utc_us,
        committed_jobs,
        committed_end_us: frontier_us,
        archive_bytes,
        pending_media_us,
        needs_recovery,
        next: NextEncodeJob::Ready(Box::new(planned)),
    })
}
