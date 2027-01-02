//! Incremental Matroska archive writer.
//!
//! Streams bounded clusters from FFmpeg stdout into a single growing Segment,
//! validates track configuration, normalizes timestamps, preserves decode order,
//! checks independent starts, media coverage, and audio sample continuity across
//! cuts, isolates late tracks safely into companion files, and finalizes in place
//! without rewriting committed media payloads.

pub mod cluster;
pub mod ebml;
pub mod tracks;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use sha2::{Digest, Sha256};

use self::cluster::{
    AudioDecision, AudioTrackContinuity, RebasedBlock, encode_clusters, encode_info,
    encode_seekhead, parse_cluster, round_div_i128,
};
use self::ebml::{
    EbmlStreamReader, SegmentElement, UNKNOWN_SEGMENT_HEADER, element_bytes, id, read_uint,
    scan_slice, segment_header_known, uint_element, uint8_element, void_element,
};
use self::tracks::{
    TrackConfig, TrackLayout, TrackMatch, TrackType, build_companion_tracks_body, compare_tracks,
    parse_tracks,
};
use crate::recording::{
    ArchiveCuePoint, ArchiveHeaderJournal, ArchiveHeaderPhase, ArchiveJobRecord,
    ArchiveStreamState, Journal, Recording, Result, validate_archive_file_name,
};

pub const MAIN_STREAM: &str = "main";
pub const MAIN_FILE_NAME: &str = "archive.mkv";

/// 4 KiB reserved front region for `SeekHead` + `Void` + `Info`.
/// Aligns with filesystem 4 KiB blocks and leaves ample `Void` padding behind
/// `SeekHead` so finalization and subsequent in-place `tagpatch` edits never
/// move `Info`, `Tracks`, or any `Cluster`.
pub const DEFAULT_RESERVED_BYTES: u64 = 4096;
pub const DEFAULT_MAX_CLUSTER_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_MAX_HEADER_BYTES: usize = 1024 * 1024;
/// Covers ±1 ms Matroska tick rounding on each side of a cut while rejecting
/// even a single missing 20 ms Opus or 21.3 ms AAC packet.
pub const DEFAULT_AUDIO_GAP_TOLERANCE_NS: i64 = 3_000_000;

static NEXT_WRITER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LateTrackPolicy {
    /// Reject jobs that introduce tracks absent from the locked MKV header.
    Reject,
    /// Commit compatible base tracks into the main MKV and route late tracks
    /// into dedicated companion Matroska files recorded in the journal.
    IsolateCompanion,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveConfig {
    pub reserved_bytes: u64,
    pub max_cluster_bytes: usize,
    pub max_header_bytes: usize,
    pub audio_gap_tolerance_ns: i64,
    pub late_track_policy: LateTrackPolicy,
}

impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            reserved_bytes: DEFAULT_RESERVED_BYTES,
            max_cluster_bytes: DEFAULT_MAX_CLUSTER_BYTES,
            max_header_bytes: DEFAULT_MAX_HEADER_BYTES,
            audio_gap_tolerance_ns: DEFAULT_AUDIO_GAP_TOLERANCE_NS,
            late_track_policy: LateTrackPolicy::Reject,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobSpec {
    /// Half-open broadcast microsecond span covered by this job.
    pub source_span_us: Range<i64>,
    /// Stable identifiers of the source fragments covered by this job.
    pub source_fragments: Vec<String>,
    /// Set true only when advancing past a recorded irrecoverable broadcast gap.
    pub allow_gap_before: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriteStats {
    pub payload_bytes_written: u64,
    pub header_bytes_written: u64,
    pub tail_bytes_written: u64,
}

impl WriteStats {
    pub fn total_bytes_written(&self) -> u64 {
        self.payload_bytes_written + self.header_bytes_written + self.tail_bytes_written
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionCommit {
    pub stream: String,
    pub file_name: String,
    pub job_index: u64,
    pub byte_range: Range<u64>,
    pub cluster_count: u64,
    pub cues_recorded: usize,
    pub dropped_duplicate_audio_packets: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitOutcome {
    pub stream: String,
    pub job_index: u64,
    pub byte_range: Range<u64>,
    pub cluster_count: u64,
    pub cues_recorded: usize,
    pub dropped_duplicate_audio_packets: u64,
    pub companion_commits: Vec<CompanionCommit>,
    pub stats: WriteStats,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentSpec {
    pub name: String,
    pub media_type: String,
    pub description: Option<String>,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FinalizeOptions {
    pub title: Option<String>,
    pub attachments: Vec<AttachmentSpec>,
    /// Global Matroska tags (`TargetTypeValue = 50`).
    pub tags: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinalizeReport {
    pub final_bytes: u64,
    pub header_bytes_written: u64,
    pub tail_bytes_written: u64,
    pub cues_count: usize,
    pub attachments_count: usize,
    pub segment_data_offset: u64,
    pub tracks_offset: u64,
}

/// Structured archive writer errors so callers can distinguish track
/// incompatibility, late tracks, coverage shortfalls, locking conflicts, and
/// staging errors from I/O or container failures while keeping originals safe.
#[derive(Debug)]
pub enum ArchiveError {
    IncompatibleTracks(String),
    LateTracks { extra_tracks: Vec<TrackConfig> },
    NonContiguousJob(String),
    NotIndependentStart(String),
    IncompleteCoverage(String),
    AudioContinuity(String),
    ClusterTooLarge(String),
    StreamLocked(String),
    JournalMismatch,
    StagedJobPending,
    StagedJobMismatch,
    AlreadyFinalized,
    Other(String),
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompatibleTracks(msg) => write!(f, "incompatible tracks: {msg}"),
            Self::LateTracks { extra_tracks } => {
                write!(
                    f,
                    "late tracks detected ({} new track(s))",
                    extra_tracks.len()
                )
            }
            Self::NonContiguousJob(msg) => write!(f, "non-contiguous job: {msg}"),
            Self::NotIndependentStart(msg) => write!(f, "job does not start independently: {msg}"),
            Self::IncompleteCoverage(msg) => write!(f, "incomplete media coverage: {msg}"),
            Self::AudioContinuity(msg) => write!(f, "audio continuity violation: {msg}"),
            Self::ClusterTooLarge(msg) => write!(f, "cluster exceeds bound: {msg}"),
            Self::StreamLocked(msg) => write!(f, "archive stream is locked: {msg}"),
            Self::JournalMismatch => {
                write!(f, "journal does not match this archive writer's recording")
            }
            Self::StagedJobPending => {
                write!(f, "another staged job is already pending on this writer")
            }
            Self::StagedJobMismatch => {
                write!(
                    f,
                    "staged job does not match this writer or its current checkpoint"
                )
            }
            Self::AlreadyFinalized => write!(f, "archive stream is already finalized"),
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for ArchiveError {}

/// Pending, disk-synced job ready to be committed atomically to SQLite.
/// Bound to the exact [`ArchiveWriter`] and checkpoint that staged it, and
/// holds exclusive locks plus armed rollback guards on any staged companions
/// until [`ArchiveWriter::commit_staged`] succeeds.
pub struct StagedJob {
    writer_id: u64,
    token: u64,
    expected_committed_bytes: u64,
    expected_job_index: u64,
    stream_state: ArchiveStreamState,
    job_record: ArchiveJobRecord,
    cues: Vec<ArchiveCuePoint>,
    next_audio_state: BTreeMap<u64, AudioTrackContinuity>,
    next_committed_archive_ns: i128,
    dropped_duplicate_audio_packets: u64,
    staged_companions: Vec<StagedCompanion>,
    write_stats: WriteStats,
    dir_synced: bool,
}

/// OS-locked file handle. Calls `unlock()` explicitly on drop so
/// a concurrent `fork()`/`exec()` in another thread (spawning FFmpeg/ffprobe)
/// can never keep the open file description's `flock` alive past close.
struct LockedFile(File);

impl LockedFile {
    fn lock(file: File, stream: &str) -> Result<Self> {
        file.try_lock().map_err(|err| match err {
            TryLockError::WouldBlock => Box::new(ArchiveError::StreamLocked(format!(
                "stream '{stream}' is already open by another writer"
            ))) as Box<dyn std::error::Error + Send + Sync>,
            TryLockError::Error(io_err) => {
                Box::new(io_err) as Box<dyn std::error::Error + Send + Sync>
            }
        })?;
        Ok(Self(file))
    }
}

impl std::ops::Deref for LockedFile {
    type Target = File;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for LockedFile {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Armed companion rollback guard holding the companion's exclusive file lock
/// from staging through SQLite commit (or automatic truncation on drop/error).
struct StagedCompanion {
    file: LockedFile,
    previous_len: u64,
    armed: bool,
    stream_state: ArchiveStreamState,
    job_record: ArchiveJobRecord,
    cues: Vec<ArchiveCuePoint>,
    dropped_duplicate_audio_packets: u64,
}

impl Drop for StagedCompanion {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.file.set_len(self.previous_len);
            let _ = self.file.sync_all();
        }
    }
}

/// Incremental Matroska writer bound to one recording directory and one stream
/// (`"main"` or a named companion stream). Holds an exclusive OS file lock on
/// the underlying MKV for its entire lifetime.
pub struct ArchiveWriter {
    writer_id: u64,
    recording: Recording,
    dir_identity: (u64, u64),
    _recording_lease: LockedFile,
    stream: String,
    file_name: String,
    path: PathBuf,
    file: LockedFile,
    needs_dir_sync: bool,
    dir_sync_count: u64,
    config: ArchiveConfig,
    state: Option<ArchiveStreamState>,
    layout: Option<TrackLayout>,
    audio_state: BTreeMap<u64, AudioTrackContinuity>,
    next_job_index: u64,
    committed_archive_ns: i128,
    next_stage_token: u64,
    pending_stage_token: Option<u64>,
    stats: WriteStats,
}

impl Drop for ArchiveWriter {
    fn drop(&mut self) {
        if self.pending_stage_token.take().is_some() {
            self.rollback_uncommitted();
        }
    }
}

fn sync_directory(directory: &Path) -> Result<()> {
    File::open(directory)?.sync_all()?;
    Ok(())
}

const INTENT_MARKER: &str = "user.ephemera.archive";

// Bind the creation marker to this inode and recording. Copying the file
// (including its xattrs) cannot transfer ownership to a replacement inode.
fn intent_marker(journal: &Journal, stream: &str, name: &str, inode: u64) -> [u8; 32] {
    let rec = journal.recording();
    let mut hash = Sha256::new();
    for field in [
        rec.broadcast.platform.as_str(),
        rec.broadcast.id.as_str(),
        stream,
        name,
    ] {
        hash.update(field.as_bytes());
        hash.update([0]);
    }
    hash.update(rec.capture_start_utc_us.to_be_bytes());
    hash.update(inode.to_be_bytes());
    hash.finalize().into()
}

/// A filename reservation alone never authorizes truncation or deletion.
fn lock_intent_file(
    journal: &Journal,
    stream: &str,
    file_name: &str,
    path: &Path,
) -> Result<LockedFile> {
    use rustix::fs::{Mode, OFlags, fgetxattr, open};

    let raw = open(
        path,
        OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let file = LockedFile::lock(raw.into(), stream)?;
    let held = file.metadata()?;
    let current = path.symlink_metadata()?;
    let mut marker = [0u8; 32];
    if !current.is_file()
        || held.nlink() != 1
        || (held.dev(), held.ino()) != (current.dev(), current.ino())
        || fgetxattr(&*file, INTENT_MARKER, &mut marker[..])? != marker.len()
        || marker != intent_marker(journal, stream, file_name, held.ino())
    {
        return Err(format!("unowned archive intent file '{file_name}'").into());
    }
    // Re-read the journal after locking so we never reset a new checkpoint.
    if journal.archive_stream(stream)?.is_some()
        || journal.archive_stream_by_file(file_name)?.is_some()
        || journal.archive_intent(stream)?.as_deref() != Some(file_name)
    {
        return Err(format!("ownership of '{file_name}' changed before lock acquisition").into());
    }
    Ok(file)
}

fn unlink_abandoned_intent(
    journal: &mut Journal,
    stream: &str,
    file_name: &str,
    skip_busy_or_foreign: bool,
) -> Result<bool> {
    use rustix::fs::{AtFlags, unlinkat};

    if journal.archive_stream(stream)?.is_some()
        || journal.archive_stream_by_file(file_name)?.is_some()
    {
        return Ok(false);
    }
    let path = journal.directory().join(file_name);
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            journal.clear_archive_intent(stream)?;
            return Ok(true);
        }
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    let locked = match lock_intent_file(journal, stream, file_name, &path) {
        Ok(file) => file,
        Err(_) if skip_busy_or_foreign => return Ok(false),
        Err(err) => return Err(err),
    };
    let dir_fd = File::open(journal.directory())?;
    let dir_meta = dir_fd.metadata()?;
    let cur_dir = journal.directory().symlink_metadata()?;
    if !cur_dir.is_dir() || (dir_meta.dev(), dir_meta.ino()) != (cur_dir.dev(), cur_dir.ino()) {
        return Err("recording directory changed during intent cleanup".into());
    }
    let held = locked.metadata()?;
    let current = path.symlink_metadata()?;
    if !current.is_file()
        || held.nlink() != 1
        || (held.dev(), held.ino()) != (current.dev(), current.ino())
    {
        if skip_busy_or_foreign {
            return Ok(false);
        }
        return Err(format!("archive intent file '{file_name}' changed before unlink").into());
    }
    unlinkat(&dir_fd, file_name, AtFlags::empty())?;
    dir_fd.sync_all()?;
    journal.clear_archive_intent(stream)?;
    drop(locked);
    Ok(true)
}

fn committed_stream_archive_ns(
    journal: &Journal,
    state: &ArchiveStreamState,
    jobs: &[ArchiveJobRecord],
) -> Result<i128> {
    let own_sum_ns: i128 = jobs
        .iter()
        .map(|j| i128::from(j.source_end_us - j.source_start_us) * 1000)
        .sum();
    let own_end_ns = jobs.last().map_or(0, |j| {
        i128::from(j.archive_end_ticks) * i128::from(state.timestamp_scale_ns)
    });
    if state.stream != MAIN_STREAM && !jobs.is_empty() {
        let main_jobs = journal.archive_jobs(MAIN_STREAM)?;
        if !main_jobs.is_empty() {
            let main_span_ns: i128 = main_jobs
                .iter()
                .filter(|mj| {
                    mj.source_start_us >= state.origin_broadcast_us
                        && mj.source_end_us <= state.committed_end_us
                })
                .map(|mj| i128::from(mj.source_end_us - mj.source_start_us) * 1000)
                .sum();
            if main_span_ns >= own_sum_ns {
                return Ok(main_span_ns.max(own_end_ns));
            }
        }
    }
    Ok(own_sum_ns.max(own_end_ns))
}

fn open_or_create_intent_file(
    journal: &mut Journal,
    stream: &str,
    file_name: &str,
    path: &Path,
) -> Result<(LockedFile, bool)> {
    use rustix::fs::{AtFlags, Mode, OFlags, XattrFlags, fsetxattr, linkat, openat};

    match path.symlink_metadata() {
        Ok(meta) => {
            if !meta.is_file()
                || meta.nlink() != 1
                || journal.archive_intent(stream)?.as_deref() != Some(file_name)
            {
                return Err(format!(
                    "unowned file already exists at archive destination '{file_name}'"
                )
                .into());
            }
            let file = lock_intent_file(journal, stream, file_name, path)?;
            if file.metadata()?.len() > 0 {
                file.set_len(0)?;
                file.sync_all()?;
            }
            return Ok((file, true));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    // Publish only a locked, durably marked inode. A crash before linkat
    // discards the unnamed file and leaves no ambiguous destination.
    let directory = File::open(journal.directory())?;
    let raw = openat(
        &directory,
        ".",
        OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    let file = LockedFile::lock(raw.into(), stream)?;
    let marker = intent_marker(journal, stream, file_name, file.metadata()?.ino());
    fsetxattr(&*file, INTENT_MARKER, &marker, XattrFlags::CREATE)?;
    file.sync_all()?;
    journal.record_archive_intent_and_publish(
        stream,
        file_name,
        || {
            linkat(&*file, "", &directory, file_name, AtFlags::EMPTY_PATH)?;
            directory.sync_all()?;
            Ok(())
        },
        || {
            let _ = rustix::fs::unlinkat(&directory, file_name, AtFlags::empty());
            let _ = directory.sync_all();
        },
    )?;
    Ok((file, true))
}

/// Open an existing journal-committed archive stream without creating it,
/// acquire an exclusive OS lock BEFORE touching or recovering bytes, revalidate
/// ownership and the latest checkpoint UNDER the lock, recover any interrupted
/// header mutation recorded in `archive_header_journal` and truncate only
/// uncommitted tail bytes after verifying the immutable `Tracks` header.
fn open_and_verify_existing_stream(
    journal: &mut Journal,
    stream: &str,
    path: &Path,
    expected: &ArchiveStreamState,
) -> Result<(LockedFile, ArchiveStreamState)> {
    let meta = path
        .symlink_metadata()
        .map_err(|_| format!("committed archive file '{}' is missing", expected.file_name))?;
    if !meta.is_file() {
        return Err(format!(
            "committed archive path '{}' is not a regular file",
            expected.file_name
        )
        .into());
    }
    let raw = OpenOptions::new().read(true).write(true).open(path)?;
    // Acquire exclusive ownership BEFORE any recovery, truncation, or inspection.
    let mut file = LockedFile::lock(raw, stream)?;
    let fmeta = file.metadata()?;
    let current = path.symlink_metadata()?;
    if !current.is_file()
        || fmeta.nlink() != 1
        || (current.dev(), current.ino()) != (fmeta.dev(), fmeta.ino())
    {
        return Err(format!(
            "committed archive file '{}' changed before lock was acquired",
            expected.file_name
        )
        .into());
    }

    // Revalidate ownership and reload the authoritative checkpoint UNDER the lock
    // so a concurrent commit before lock acquisition can never be truncated.
    let state = journal
        .archive_stream(stream)?
        .ok_or("archive stream disappeared before lock was acquired")?;
    if state.file_name != expected.file_name
        || journal.archive_stream_by_file(&state.file_name)?.as_deref() != Some(stream)
    {
        return Err("archive stream file ownership changed before lock was acquired".into());
    }
    if state.reserved_bytes < 512 || state.tracks_offset < state.reserved_bytes {
        return Err("invalid archive reservation metadata in journal".into());
    }

    let actual_len = fmeta.len();
    if actual_len < state.committed_bytes {
        return Err(format!(
            "archive file '{}' shorter than committed checkpoint ({actual_len} < {})",
            state.file_name, state.committed_bytes
        )
        .into());
    }

    // Header repair and tail truncation are destructive.
    verify_checkpoint_tracks(&mut file, &state)?;
    if !state.finalized {
        if let Some(hj) = journal.archive_header_journal(stream)? {
            match hj.phase {
                ArchiveHeaderPhase::Idle => {}
                ArchiveHeaderPhase::Finalized => {
                    return Err(
                        "inconsistent archive header journal: finalized phase on unfinalized stream"
                            .into(),
                    );
                }
                ArchiveHeaderPhase::TailAppended | ArchiveHeaderPhase::HeaderPatching => {
                    if hj.tail_offset != state.committed_bytes {
                        return Err(
                            "archive header journal tail offset does not match checkpoint".into(),
                        );
                    }
                    if actual_len > state.committed_bytes {
                        file.set_len(state.committed_bytes)?;
                    }
                    if hj.phase == ArchiveHeaderPhase::HeaderPatching {
                        restore_growing_header(&mut file, &state)?;
                    }
                    file.sync_all()?;
                    journal.set_archive_header_journal(
                        &ArchiveHeaderJournal {
                            stream: stream.to_owned(),
                            phase: ArchiveHeaderPhase::Idle,
                            tail_offset: state.committed_bytes,
                            final_bytes: state.committed_bytes,
                        },
                        false,
                    )?;
                }
            }
        }
        if file.metadata()?.len() > state.committed_bytes {
            file.set_len(state.committed_bytes)?;
            file.sync_all()?;
        }
    }

    file.seek(SeekFrom::Start(state.committed_bytes))?;
    Ok((file, state))
}

fn verify_checkpoint_tracks(file: &mut File, state: &ArchiveStreamState) -> Result<()> {
    let tracks_pos = state
        .segment_data_offset
        .checked_add(state.tracks_offset)
        .ok_or("invalid Tracks offset")?;
    file.seek(SeekFrom::Start(tracks_pos))?;
    let header =
        ebml::read_header(&mut *file)?.ok_or("missing Tracks element at committed checkpoint")?;
    if header.id != id::TRACKS || header.size != Some(state.tracks_ebml.len() as u64) {
        return Err("committed Tracks header does not match journal".into());
    }
    let mut disk_tracks = vec![0u8; state.tracks_ebml.len()];
    file.read_exact(&mut disk_tracks)?;
    if file.stream_position()? > state.committed_bytes || disk_tracks != state.tracks_ebml {
        return Err("committed Tracks payload does not match journal".into());
    }
    Ok(())
}

/// Restore the unknown-size Segment header and preliminary growing front region
/// (`SeekHead` + `Void` + `Info`) after a crash during `HeaderPatching`.
fn restore_growing_header(file: &mut File, state: &ArchiveStreamState) -> Result<()> {
    let seg_start = state
        .segment_data_offset
        .checked_sub(UNKNOWN_SEGMENT_HEADER.len() as u64)
        .ok_or("invalid Segment header offset")?;
    let front = build_growing_front_region(
        state.reserved_bytes,
        state.tracks_offset,
        state.timestamp_scale_ns,
    )?;
    file.seek(SeekFrom::Start(seg_start))?;
    file.write_all(&UNKNOWN_SEGMENT_HEADER)?;
    file.write_all(&front)?;
    debug_assert_eq!(
        file.stream_position()?,
        state.segment_data_offset + state.reserved_bytes
    );
    Ok(())
}

impl ArchiveWriter {
    /// Open or resume the primary `"main"` archive stream (`archive.mkv`).
    /// Acquires exclusive ownership, validates any existing checkpoint, recovers
    /// interrupted header patches, and truncates only uncommitted tail bytes.
    pub fn open(journal: &mut Journal, config: ArchiveConfig) -> Result<Self> {
        Self::open_stream(journal, MAIN_STREAM, MAIN_FILE_NAME, config)
    }

    /// Open or resume a named archive stream (`"main"` or a companion stream).
    pub fn open_stream(
        journal: &mut Journal,
        stream: &str,
        file_name: &str,
        mut config: ArchiveConfig,
    ) -> Result<Self> {
        if config.reserved_bytes < 512 {
            return Err("reserved_bytes must be at least 512".into());
        }
        if config.max_cluster_bytes < 4096 || config.max_header_bytes < 4096 {
            return Err("header and cluster limits must be at least 4096 bytes".into());
        }
        validate_archive_file_name(file_name)?;
        // Retirement locks source exclusively before scanning ownership. Share
        // the playback lease so capture can still hold the parent directory.
        let source = journal.directory().join("source");
        let lease = File::open(&source)?;
        lease.try_lock_shared()?;
        let lease = LockedFile(lease);
        let held = lease.metadata()?;
        let current = source.symlink_metadata()?;
        if !current.is_dir() || (current.dev(), current.ino()) != (held.dev(), held.ino()) {
            return Err("recording source changed while acquiring archive lease".into());
        }
        let dir_meta = journal.directory().symlink_metadata()?;
        if !dir_meta.is_dir() {
            return Err("recording path is not a directory".into());
        }
        let dir_identity = (dir_meta.dev(), dir_meta.ino());

        let existing = journal.archive_stream(stream)?;
        if let Some(owner) = journal.archive_stream_by_file(file_name)?
            && owner != stream
        {
            return Err(
                format!("archive file '{file_name}' is already owned by stream '{owner}'").into(),
            );
        }
        let path = journal.directory().join(file_name);

        let (file, needs_dir_sync, state, layout, audio_state, next_job_index, committed_ns) =
            match existing {
                Some(state) => {
                    if state.file_name != file_name {
                        return Err("archive stream file name mismatch".into());
                    }
                    let (file, state) =
                        open_and_verify_existing_stream(journal, stream, &path, &state)?;
                    // Preserve the original header reservation from the revalidated checkpoint
                    // so reopening with a larger config cannot overwrite Tracks or Clusters.
                    config.reserved_bytes = state.reserved_bytes;
                    let layout: TrackLayout = serde_json::from_str(&state.track_layout_json)?;
                    let audio_state: BTreeMap<u64, AudioTrackContinuity> =
                        serde_json::from_str(&state.audio_state_json)?;
                    let jobs = journal.archive_jobs(stream)?;
                    let next_job_index = jobs.last().map_or(0, |j| j.job_index + 1);
                    let committed_archive_ns = committed_stream_archive_ns(journal, &state, &jobs)?;
                    (
                        file,
                        false,
                        Some(state),
                        Some(layout),
                        audio_state,
                        next_job_index,
                        committed_archive_ns,
                    )
                }
                None => {
                    let (file, needs_sync) =
                        open_or_create_intent_file(journal, stream, file_name, &path)?;
                    (file, needs_sync, None, None, BTreeMap::new(), 0, 0)
                }
            };

        Ok(Self {
            writer_id: NEXT_WRITER_ID.fetch_add(1, Ordering::Relaxed),
            recording: journal.recording().clone(),
            dir_identity,
            _recording_lease: lease,
            stream: stream.to_owned(),
            file_name: file_name.to_owned(),
            path,
            file,
            needs_dir_sync,
            dir_sync_count: 0,
            config,
            state,
            layout,
            audio_state,
            next_job_index,
            committed_archive_ns: committed_ns,
            next_stage_token: 1,
            pending_stage_token: None,
            stats: WriteStats::default(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn stream(&self) -> &str {
        &self.stream
    }

    pub fn reserved_bytes(&self) -> u64 {
        self.config.reserved_bytes
    }

    pub fn committed_bytes(&self) -> u64 {
        self.state.as_ref().map_or(0, |s| s.committed_bytes)
    }

    pub fn has_pending_stage(&self) -> bool {
        self.pending_stage_token.is_some()
    }

    pub fn dir_sync_count(&self) -> u64 {
        self.dir_sync_count
    }

    pub fn stats(&self) -> WriteStats {
        self.stats
    }

    pub fn track_layout(&self) -> Option<&TrackLayout> {
        self.layout.as_ref()
    }

    fn rollback_uncommitted(&mut self) {
        let target = self.committed_bytes();
        let _ = self.file.set_len(target);
        let _ = self.file.seek(SeekFrom::Start(target));
        let _ = self.file.sync_all();
    }

    /// Discard any outstanding staged bytes (e.g. if a [`StagedJob`] handle was
    /// dropped without calling [`Self::commit_staged`] or [`Self::abort_staged`]).
    pub fn discard_pending_stage(&mut self) -> Result<()> {
        if self.pending_stage_token.take().is_some() {
            self.rollback_uncommitted();
        }
        Ok(())
    }

    /// Reconcile any uncommitted archive creation intents that are not currently
    /// held open by an active writer, unlinking verified pre-checkpoint intent
    /// files and clearing their `archive_intents` rows.
    pub fn reconcile_archive_intents(journal: &mut Journal) -> Result<usize> {
        let mut cleaned = 0usize;
        for (stream, file_name) in journal.archive_intents()? {
            if unlink_abandoned_intent(journal, &stream, &file_name, false)? {
                cleaned += 1;
            }
        }
        Ok(cleaned)
    }

    fn reconcile_companion_intents(&self, journal: &mut Journal) -> Result<()> {
        if self.stream != MAIN_STREAM {
            return Ok(());
        }
        for (stream, file_name) in journal.archive_intents()? {
            if stream != MAIN_STREAM {
                let _ = unlink_abandoned_intent(journal, &stream, &file_name, true)?;
            }
        }
        Ok(())
    }

    fn verify_journal(&self, journal: &Journal) -> Result<()> {
        if journal.recording() != &self.recording {
            return Err(Box::new(ArchiveError::JournalMismatch));
        }
        let meta = journal.directory().symlink_metadata()?;
        if !meta.is_dir() || (meta.dev(), meta.ino()) != self.dir_identity {
            return Err(Box::new(ArchiveError::JournalMismatch));
        }
        Ok(())
    }

    /// Stream bounded clusters from `reader` (e.g. FFmpeg stdout), validate
    /// tracks, rebase timestamps, check independent starts, coverage & audio
    /// continuity, flush bytes (and new directory entries) to disk, and return
    /// a [`StagedJob`] ready for SQLite commit.
    pub fn stage_job_from_reader<R: Read>(
        &mut self,
        journal: &mut Journal,
        reader: R,
        job: &JobSpec,
    ) -> Result<StagedJob> {
        self.verify_journal(journal)?;
        if self.pending_stage_token.is_some() {
            return Err(Box::new(ArchiveError::StagedJobPending));
        }
        match self.stage_job_inner(journal, reader, job) {
            Ok(staged) => {
                self.pending_stage_token = Some(staged.token);
                Ok(staged)
            }
            Err(err) => {
                self.rollback_uncommitted();
                Err(err)
            }
        }
    }

    fn ensure_appendable(&self, journal: &Journal) -> Result<()> {
        if self.state.as_ref().is_some_and(|s| s.finalized) {
            return Err(Box::new(ArchiveError::AlreadyFinalized));
        }
        if self.state.is_some()
            && let Some(hj) = journal.archive_header_journal(&self.stream)?
            && hj.phase != ArchiveHeaderPhase::Idle
        {
            return Err(format!(
                "archive stream '{}' has an unrecovered finalization state ({:?})",
                self.stream, hj.phase
            )
            .into());
        }
        Ok(())
    }

    fn stage_job_inner<R: Read>(
        &mut self,
        journal: &mut Journal,
        reader: R,
        job: &JobSpec,
    ) -> Result<StagedJob> {
        self.ensure_appendable(journal)?;
        if job.source_span_us.start < 0 || job.source_span_us.is_empty() {
            return Err(Box::new(ArchiveError::NonContiguousJob(
                "invalid empty or negative source span".into(),
            )));
        }

        // Enforce contiguous chronological order against the committed frontier.
        let (origin_broadcast_us, archive_origin_ns) = if let Some(state) = &self.state {
            if job.source_span_us.start < state.committed_end_us {
                return Err(Box::new(ArchiveError::NonContiguousJob(format!(
                    "job start {} precedes committed end {}",
                    job.source_span_us.start, state.committed_end_us
                ))));
            }
            if job.source_span_us.start > state.committed_end_us && !job.allow_gap_before {
                return Err(Box::new(ArchiveError::NonContiguousJob(format!(
                    "job start {} skips uncommitted span after {}",
                    job.source_span_us.start, state.committed_end_us
                ))));
            }
            (state.origin_broadcast_us, self.committed_archive_ns)
        } else {
            (job.source_span_us.start, 0i128)
        };

        let mut stream = EbmlStreamReader::new(
            BufReader::new(reader),
            self.config.max_header_bytes,
            self.config.max_cluster_bytes,
        );
        let raw_ebml = stream.read_ebml_and_segment()?;

        let mut buf = Vec::new();
        let mut incoming_ts_scale_ns = 1_000_000u64;
        let mut incoming_tracks_raw: Option<Vec<u8>> = None;
        let mut incoming_layout: Option<TrackLayout> = None;

        // Track routing decisions once Tracks arrives.
        let mut base_tracks_layout: Option<TrackLayout> = self.layout.clone();
        let mut extra_track_routes: HashMap<u64, CompanionTarget> = HashMap::new();
        let mut companion_states: Vec<CompanionStaging> = Vec::new();

        // Streaming state for this job.
        let mut header_written_this_job = false;
        let mut seg_data_offset = self.state.as_ref().map_or(0, |s| s.segment_data_offset);
        let mut tracks_offset = self.state.as_ref().map_or(0, |s| s.tracks_offset);
        let mut tracks_ebml = self
            .state
            .as_ref()
            .map_or_else(Vec::new, |s| s.tracks_ebml.clone());
        let mut timestamp_scale_ns = self.state.as_ref().map_or(0, |s| s.timestamp_scale_ns);

        let mut work_audio = self.audio_state.clone();
        let mut audio_at_cut: HashMap<u64, bool> = work_audio
            .keys()
            .map(|&tn| (tn, self.next_job_index > 0))
            .collect();
        let mut audio_kept_this_job: HashMap<u64, u64> = HashMap::new();
        let mut dropped_duplicate_audio = 0u64;

        let mut local_origin_ticks: Option<i64> = None;
        let mut video_states: HashMap<u64, BaseVideoState> = HashMap::new();
        let mut job_byte_start: Option<u64> = None;
        let mut cluster_count = 0u64;
        let mut job_cues: Vec<ArchiveCuePoint> = Vec::new();
        let mut write_stats = WriteStats::default();

        let committed_pos = self.committed_bytes();
        self.file.seek(SeekFrom::Start(committed_pos))?;

        while let Some(elem) = stream.next_segment_child(&mut buf)? {
            match elem {
                SegmentElement::Info => {
                    for field in scan_slice(&buf)? {
                        if field.id == id::TIMESTAMP_SCALE {
                            incoming_ts_scale_ns = read_uint(field.body(&buf))?;
                            if incoming_ts_scale_ns == 0 {
                                return Err("invalid zero TimestampScale".into());
                            }
                        }
                    }
                }
                SegmentElement::Tracks => {
                    if incoming_layout.is_some() {
                        return Err("duplicate Tracks element in single job".into());
                    }
                    let parsed = parse_tracks(&buf)?;
                    if let Some(locked) = &self.layout {
                        if incoming_ts_scale_ns != timestamp_scale_ns {
                            return Err(Box::new(ArchiveError::IncompatibleTracks(format!(
                                "TimestampScale changed ({timestamp_scale_ns} -> {incoming_ts_scale_ns})"
                            ))));
                        }
                        match compare_tracks(locked, &parsed) {
                            TrackMatch::Exact => {}
                            TrackMatch::Incompatible(reason) => {
                                return Err(Box::new(ArchiveError::IncompatibleTracks(reason)));
                            }
                            TrackMatch::LateTracks { extra_tracks, .. } => {
                                match self.config.late_track_policy {
                                    LateTrackPolicy::Reject => {
                                        return Err(Box::new(ArchiveError::LateTracks {
                                            extra_tracks,
                                        }));
                                    }
                                    LateTrackPolicy::IsolateCompanion => {
                                        prepare_companions(
                                            journal,
                                            &self.stream,
                                            archive_origin_ns,
                                            &raw_ebml,
                                            incoming_ts_scale_ns,
                                            self.config.reserved_bytes,
                                            job,
                                            &extra_tracks,
                                            &mut extra_track_routes,
                                            &mut companion_states,
                                        )?;
                                    }
                                }
                            }
                        }
                    } else {
                        // First job locks the archive header, TimestampScale, and TrackLayout.
                        timestamp_scale_ns = incoming_ts_scale_ns;
                        tracks_ebml = buf.clone();
                        base_tracks_layout = Some(parsed.clone());
                        for audio in parsed.audio_tracks() {
                            work_audio.insert(audio.track_number, AudioTrackContinuity::new(audio));
                            audio_at_cut.insert(audio.track_number, false);
                        }
                    }
                    incoming_tracks_raw = Some(buf.clone());
                    incoming_layout = Some(parsed);
                }
                SegmentElement::Cluster => {
                    let Some(locked_layout) = base_tracks_layout.as_ref() else {
                        return Err("Cluster appeared before Tracks".into());
                    };
                    if incoming_tracks_raw.is_none() {
                        return Err("Cluster appeared before job Tracks validation".into());
                    }

                    // Write initial header + reserved front region + Tracks once on job 0.
                    if self.state.is_none() && !header_written_this_job {
                        let written = write_initial_header(
                            &mut self.file,
                            &raw_ebml,
                            self.config.reserved_bytes,
                            timestamp_scale_ns,
                            &tracks_ebml,
                        )?;
                        seg_data_offset = written.segment_data_offset;
                        tracks_offset = written.tracks_offset;
                        write_stats.header_bytes_written += written.total_bytes;
                        header_written_this_job = true;
                    }

                    let (_local_cluster_ts, parsed_blocks) = parse_cluster(&buf)?;
                    if parsed_blocks.is_empty() {
                        continue;
                    }

                    let primary_video_track = locked_layout.primary_video().map(|t| t.track_number);

                    // Determine job's local origin from the first primary video block (or first
                    // block for an audio-only stream) and verify its independent keyframe start.
                    if local_origin_ticks.is_none() {
                        if let Some(vtrack) = primary_video_track {
                            let first_video = parsed_blocks
                                .iter()
                                .find(|b| b.track_number == vtrack)
                                .ok_or_else(|| {
                                    ArchiveError::NotIndependentStart(
                                        "first cluster contains no video frame".into(),
                                    )
                                })?;
                            if !first_video.is_keyframe {
                                return Err(Box::new(ArchiveError::NotIndependentStart(
                                    "first video frame of job is not a keyframe".into(),
                                )));
                            }
                            local_origin_ticks = Some(first_video.local_pts_ticks);
                        } else {
                            let first_block = parsed_blocks.first().ok_or_else(|| {
                                ArchiveError::NotIndependentStart("empty first cluster".into())
                            })?;
                            local_origin_ticks = Some(first_block.local_pts_ticks);
                        }
                    }

                    let local_origin = local_origin_ticks.unwrap();
                    let archive_origin_ticks =
                        round_div_i128(archive_origin_ns, i128::from(timestamp_scale_ns));

                    let mut main_blocks: Vec<RebasedBlock> =
                        Vec::with_capacity(parsed_blocks.len());
                    let mut companion_buckets: Vec<Vec<RebasedBlock>> =
                        vec![Vec::new(); companion_states.len()];

                    for block in parsed_blocks {
                        let rel_from_origin = block
                            .local_pts_ticks
                            .checked_sub(local_origin)
                            .ok_or("local timestamp delta overflow")?;
                        let archive_pts = archive_origin_ticks
                            .checked_add(rel_from_origin)
                            .ok_or("archive timestamp overflow")?;

                        // Route late track blocks to their isolated companion stream.
                        if let Some(route) = extra_track_routes.get(&block.track_number) {
                            let comp = &mut companion_states[route.companion_idx];
                            let comp_origin_ticks = round_div_i128(
                                comp.archive_origin_ns,
                                i128::from(timestamp_scale_ns),
                            );
                            let comp_pts = comp_origin_ticks
                                .checked_add(rel_from_origin)
                                .ok_or("companion timestamp overflow")?;

                            let final_pts = match route.track_config.track_type {
                                TrackType::Video => {
                                    // Enforce independent keyframe start & closed-GOP order for
                                    // companion video tracks identically to the main video track.
                                    if comp.video_local_origin.is_none() {
                                        if !block.is_keyframe {
                                            return Err(Box::new(
                                                ArchiveError::NotIndependentStart(format!(
                                                    "first video frame of companion '{}' is not a keyframe",
                                                    comp.stream
                                                )),
                                            ));
                                        }
                                        comp.video_local_origin = Some(block.local_pts_ticks);
                                    }
                                    let comp_vid_origin = comp.video_local_origin.unwrap();
                                    if block.local_pts_ticks < comp_vid_origin {
                                        return Err(Box::new(ArchiveError::NotIndependentStart(
                                            format!(
                                                "companion '{}' video frame PTS {} precedes keyframe PTS {} (open GOP)",
                                                comp.stream, block.local_pts_ticks, comp_vid_origin
                                            ),
                                        )));
                                    }
                                    let block_dur =
                                        block.block_duration.map(i64::try_from).transpose()?;
                                    comp.video_frames.push((comp_pts, block_dur));
                                    comp_pts
                                }
                                TrackType::Audio => {
                                    let at_cut = *comp
                                        .audio_at_cut
                                        .get(&route.remapped_track_number)
                                        .unwrap_or(&false);
                                    let cont = comp
                                        .audio_state
                                        .get_mut(&route.remapped_track_number)
                                        .ok_or("missing companion audio state")?;
                                    match cont.evaluate_block(
                                        &route.track_config,
                                        &block,
                                        comp_pts,
                                        i64::try_from(comp.archive_origin_ns)?,
                                        timestamp_scale_ns,
                                        self.config.audio_gap_tolerance_ns,
                                        at_cut,
                                        comp.gap_before,
                                    ) {
                                        Ok(AudioDecision::Keep(ts)) => {
                                            comp.audio_at_cut
                                                .insert(route.remapped_track_number, false);
                                            *comp
                                                .audio_kept_this_job
                                                .entry(route.remapped_track_number)
                                                .or_insert(0) += 1;
                                            ts
                                        }
                                        Ok(AudioDecision::DropDuplicate) => {
                                            comp.dropped_duplicate_audio += 1;
                                            continue;
                                        }
                                        Err(err) => {
                                            return Err(Box::new(ArchiveError::AudioContinuity(
                                                err.to_string(),
                                            )));
                                        }
                                    }
                                }
                                TrackType::Subtitle | TrackType::Other(_) => comp_pts,
                            };

                            companion_buckets[route.companion_idx].push(RebasedBlock {
                                track_number: route.remapped_track_number,
                                archive_pts_ticks: final_pts,
                                flags: block.flags,
                                is_keyframe: block.is_keyframe,
                                is_block_group: block.is_block_group,
                                block_duration: block.block_duration,
                                discard_padding_ns: block.discard_padding_ns,
                                extra_group_children: block.extra_group_children,
                                payload: block.payload,
                            });
                            continue;
                        }

                        let Some(track) = locked_layout.track(block.track_number) else {
                            return Err(format!(
                                "block references unknown TrackNumber {}",
                                block.track_number
                            )
                            .into());
                        };

                        let output_pts = match track.track_type {
                            TrackType::Video => {
                                // Enforce independent keyframe start and closed-GOP ordering for
                                // EVERY declared video track in the archive layout.
                                let vstate = video_states.entry(track.track_number).or_default();
                                if vstate.local_origin.is_none() {
                                    if !block.is_keyframe {
                                        return Err(Box::new(ArchiveError::NotIndependentStart(
                                            format!(
                                                "first video frame of track {} is not a keyframe",
                                                track.track_number
                                            ),
                                        )));
                                    }
                                    vstate.local_origin = Some(block.local_pts_ticks);
                                }
                                let track_origin = vstate.local_origin.unwrap();
                                if block.local_pts_ticks < track_origin {
                                    return Err(Box::new(ArchiveError::NotIndependentStart(
                                        format!(
                                            "video track {} frame PTS {} precedes keyframe PTS {} (open GOP)",
                                            track.track_number, block.local_pts_ticks, track_origin
                                        ),
                                    )));
                                }
                                let dur = block.block_duration.map(i64::try_from).transpose()?;
                                vstate.frames.push((archive_pts, dur));
                                archive_pts
                            }
                            TrackType::Audio => {
                                let at_cut =
                                    *audio_at_cut.get(&track.track_number).unwrap_or(&false);
                                let cont = work_audio
                                    .get_mut(&track.track_number)
                                    .ok_or("missing audio continuity state")?;
                                match cont.evaluate_block(
                                    track,
                                    &block,
                                    archive_pts,
                                    i64::try_from(archive_origin_ns)?,
                                    timestamp_scale_ns,
                                    self.config.audio_gap_tolerance_ns,
                                    at_cut,
                                    job.allow_gap_before,
                                ) {
                                    Ok(AudioDecision::Keep(ts)) => {
                                        audio_at_cut.insert(track.track_number, false);
                                        *audio_kept_this_job
                                            .entry(track.track_number)
                                            .or_insert(0) += 1;
                                        ts
                                    }
                                    Ok(AudioDecision::DropDuplicate) => {
                                        dropped_duplicate_audio += 1;
                                        continue;
                                    }
                                    Err(err) => {
                                        return Err(Box::new(ArchiveError::AudioContinuity(
                                            err.to_string(),
                                        )));
                                    }
                                }
                            }
                            TrackType::Subtitle | TrackType::Other(_) => archive_pts,
                        };

                        main_blocks.push(RebasedBlock {
                            track_number: block.track_number,
                            archive_pts_ticks: output_pts,
                            flags: block.flags,
                            is_keyframe: block.is_keyframe,
                            is_block_group: block.is_block_group,
                            block_duration: block.block_duration,
                            discard_padding_ns: block.discard_padding_ns,
                            extra_group_children: block.extra_group_children,
                            payload: block.payload,
                        });
                    }

                    // Write main stream cluster(s) immediately (bounded memory).
                    if !main_blocks.is_empty() {
                        let encoded = encode_clusters(
                            &main_blocks,
                            primary_video_track,
                            primary_video_track.is_none(),
                        )?;
                        for (cluster_bytes, cues) in encoded {
                            let cluster_pos = self.file.stream_position()?;
                            if job_byte_start.is_none() {
                                job_byte_start = Some(cluster_pos);
                            }
                            let cluster_rel = cluster_pos
                                .checked_sub(seg_data_offset)
                                .ok_or("cluster precedes Segment data start")?;
                            self.file.write_all(&cluster_bytes)?;
                            write_stats.payload_bytes_written += cluster_bytes.len() as u64;
                            cluster_count += 1;
                            for cue in cues {
                                job_cues.push(ArchiveCuePoint {
                                    stream: self.stream.clone(),
                                    cue_ticks: cue.cue_ticks,
                                    track_number: cue.track_number,
                                    cluster_rel_offset: cluster_rel,
                                    relative_position: cue.relative_position,
                                    job_index: self.next_job_index,
                                });
                            }
                        }
                    }

                    // Write companion cluster(s) immediately for any isolated late tracks.
                    for (idx, bucket) in companion_buckets.into_iter().enumerate() {
                        if bucket.is_empty() {
                            continue;
                        }
                        let comp = &mut companion_states[idx];
                        let primary_vid = comp.layout.primary_video().map(|t| t.track_number);
                        let encoded = encode_clusters(&bucket, primary_vid, primary_vid.is_none())?;
                        let comp_file =
                            comp.file.as_mut().ok_or("companion file handle missing")?;
                        for (cluster_bytes, cues) in encoded {
                            let cluster_pos = comp_file.stream_position()?;
                            if comp.job_byte_start.is_none() {
                                comp.job_byte_start = Some(cluster_pos);
                            }
                            let cluster_rel = cluster_pos
                                .checked_sub(comp.segment_data_offset)
                                .ok_or("companion cluster precedes Segment start")?;
                            comp_file.write_all(&cluster_bytes)?;
                            comp.payload_bytes_written += cluster_bytes.len() as u64;
                            comp.cluster_count += 1;
                            for cue in cues {
                                comp.cues.push(ArchiveCuePoint {
                                    stream: comp.stream.clone(),
                                    cue_ticks: cue.cue_ticks,
                                    track_number: cue.track_number,
                                    cluster_rel_offset: cluster_rel,
                                    relative_position: cue.relative_position,
                                    job_index: comp.next_job_index,
                                });
                            }
                        }
                    }
                }
                SegmentElement::Skipped(_) => {}
            }
        }

        let Some(final_layout) = base_tracks_layout else {
            return Err("input stream missing Tracks element".into());
        };
        let byte_start = job_byte_start.ok_or("job produced no committed clusters")?;
        let byte_end = self.file.stream_position()?;
        if byte_end <= byte_start || cluster_count == 0 {
            return Err("job wrote no cluster payload".into());
        }

        let job_duration_ns = i128::from(job.source_span_us.end - job.source_span_us.start) * 1000;
        let next_committed_archive_ns = archive_origin_ns + job_duration_ns;

        // Verify independent start and full interior/boundary coverage for EVERY
        // declared video track in the archive layout before syncing/committing.
        for video_track in final_layout
            .tracks
            .iter()
            .filter(|t| t.track_type == TrackType::Video)
        {
            let Some(vstate) = video_states.get(&video_track.track_number) else {
                return Err(Box::new(ArchiveError::NotIndependentStart(format!(
                    "video track {} produced no frames in job",
                    video_track.track_number
                ))));
            };
            if vstate.local_origin.is_none() {
                return Err(Box::new(ArchiveError::NotIndependentStart(format!(
                    "video track {} produced no frames in job",
                    video_track.track_number
                ))));
            }
            validate_video_coverage(
                video_track,
                archive_origin_ns,
                &vstate.frames,
                job_duration_ns,
                timestamp_scale_ns,
            )?;
        }
        validate_audio_coverage(
            &final_layout,
            &work_audio,
            &audio_kept_this_job,
            next_committed_archive_ns,
            timestamp_scale_ns,
            self.config.audio_gap_tolerance_ns,
        )?;

        // Validate and sync EVERY companion while keeping armed rollback guards active
        // on every already-processed companion until commit_staged succeeds!
        let mut staged_companions = Vec::with_capacity(companion_states.len());
        let mut any_new_companion = false;
        for comp in companion_states {
            let comp_origin_ticks =
                round_div_i128(comp.archive_origin_ns, i128::from(timestamp_scale_ns));
            if let Some(vtrack) = comp.layout.primary_video() {
                if comp.video_local_origin.is_none() {
                    return Err(Box::new(ArchiveError::NotIndependentStart(format!(
                        "companion '{}' produced no video frames",
                        comp.stream
                    ))));
                }
                validate_video_coverage(
                    vtrack,
                    comp.archive_origin_ns,
                    &comp.video_frames,
                    job_duration_ns,
                    timestamp_scale_ns,
                )?;
            }
            validate_audio_coverage(
                &comp.layout,
                &comp.audio_state,
                &comp.audio_kept_this_job,
                comp.archive_origin_ns + job_duration_ns,
                timestamp_scale_ns,
                self.config.audio_gap_tolerance_ns,
            )?;
            if comp.cluster_count == 0 {
                return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                    "late companion stream '{}' produced no clusters",
                    comp.stream
                ))));
            }
            let staged_comp = finalize_companion_staging(
                comp,
                job,
                timestamp_scale_ns,
                job_duration_ns,
                comp_origin_ticks,
                &mut write_stats,
                &mut any_new_companion,
                |f| f.sync_all(),
            )?;
            staged_companions.push(staged_comp);
        }

        // Flush main media bytes to stable storage BEFORE any journal commit.
        self.file.sync_all()?;

        // Sync the containing directory after syncing newly created media files
        // and before allowing their first SQLite checkpoint to commit.
        let dir_synced = if self.needs_dir_sync || any_new_companion {
            sync_directory(journal.directory())?;
            true
        } else {
            false
        };

        let archive_start_ticks = u64::try_from(
            round_div_i128(archive_origin_ns, i128::from(timestamp_scale_ns)).max(0),
        )?;
        let archive_end_ticks = u64::try_from(
            round_div_i128(next_committed_archive_ns, i128::from(timestamp_scale_ns))
                .max(i64::try_from(archive_start_ticks)? + 1),
        )?;

        let stream_state = ArchiveStreamState {
            stream: self.stream.clone(),
            file_name: self.file_name.clone(),
            segment_data_offset: seg_data_offset,
            reserved_bytes: self.config.reserved_bytes,
            tracks_offset,
            timestamp_scale_ns,
            origin_broadcast_us,
            committed_bytes: byte_end,
            committed_end_us: job.source_span_us.end,
            tracks_ebml,
            track_layout_json: serde_json::to_string(&final_layout)?,
            audio_state_json: serde_json::to_string(&work_audio)?,
            finalized: false,
        };
        let job_record = ArchiveJobRecord {
            stream: self.stream.clone(),
            job_index: self.next_job_index,
            source_start_us: job.source_span_us.start,
            source_end_us: job.source_span_us.end,
            archive_start_ticks,
            archive_end_ticks,
            byte_start,
            byte_end,
            cluster_count,
            source_fragments: job.source_fragments.clone(),
        };

        let token = self.next_stage_token;
        self.next_stage_token = self.next_stage_token.wrapping_add(1).max(1);

        Ok(StagedJob {
            writer_id: self.writer_id,
            token,
            expected_committed_bytes: self.committed_bytes(),
            expected_job_index: self.next_job_index,
            stream_state,
            job_record,
            cues: job_cues,
            next_audio_state: work_audio,
            next_committed_archive_ns,
            dropped_duplicate_audio_packets: dropped_duplicate_audio,
            staged_companions,
            write_stats,
            dir_synced,
        })
    }

    fn verify_staged_handle(&self, staged: &StagedJob) -> Result<()> {
        if staged.writer_id != self.writer_id
            || self.pending_stage_token != Some(staged.token)
            || staged.expected_committed_bytes != self.committed_bytes()
            || staged.expected_job_index != self.next_job_index
        {
            return Err(Box::new(ArchiveError::StagedJobMismatch));
        }
        Ok(())
    }

    /// Atomically commit a flushed [`StagedJob`] (and any companion commits) to the journal.
    pub fn commit_staged(
        &mut self,
        journal: &mut Journal,
        mut staged: StagedJob,
    ) -> Result<CommitOutcome> {
        self.verify_journal(journal)?;
        self.verify_staged_handle(&staged)?;
        self.pending_stage_token = None;

        let commit_res = {
            let mut batch: Vec<(&ArchiveStreamState, &ArchiveJobRecord, &[ArchiveCuePoint])> =
                Vec::with_capacity(1 + staged.staged_companions.len());
            batch.push((&staged.stream_state, &staged.job_record, &staged.cues));
            for comp in &staged.staged_companions {
                batch.push((&comp.stream_state, &comp.job_record, &comp.cues));
            }
            journal.commit_archive_batch(&batch)
        };
        if let Err(err) = commit_res {
            self.rollback_uncommitted();
            // Dropping `staged` runs StagedCompanion::drop on every armed companion.
            drop(staged);
            let _ = self.reconcile_companion_intents(journal);
            return Err(err);
        }

        // Disarm companion rollback guards ONLY AFTER SQLite commit succeeded.
        for comp in &mut staged.staged_companions {
            comp.armed = false;
        }
        if staged.dir_synced {
            self.dir_sync_count += 1;
        }
        self.needs_dir_sync = false;

        let layout: TrackLayout = serde_json::from_str(&staged.stream_state.track_layout_json)?;
        self.state = Some(staged.stream_state);
        self.layout = Some(layout);
        self.audio_state = staged.next_audio_state;
        self.next_job_index = staged.job_record.job_index + 1;
        self.committed_archive_ns = staged.next_committed_archive_ns;
        self.stats.payload_bytes_written += staged.write_stats.payload_bytes_written;
        self.stats.header_bytes_written += staged.write_stats.header_bytes_written;
        self.stats.tail_bytes_written += staged.write_stats.tail_bytes_written;

        let companion_commits: Vec<CompanionCommit> = staged
            .staged_companions
            .into_iter()
            .map(|c| CompanionCommit {
                stream: c.stream_state.stream.clone(),
                file_name: c.stream_state.file_name.clone(),
                job_index: c.job_record.job_index,
                byte_range: c.job_record.byte_start..c.job_record.byte_end,
                cluster_count: c.job_record.cluster_count,
                cues_recorded: c.cues.len(),
                dropped_duplicate_audio_packets: c.dropped_duplicate_audio_packets,
            })
            .collect();
        self.reconcile_companion_intents(journal)?;

        Ok(CommitOutcome {
            stream: self.stream.clone(),
            job_index: staged.job_record.job_index,
            byte_range: staged.job_record.byte_start..staged.job_record.byte_end,
            cluster_count: staged.job_record.cluster_count,
            cues_recorded: staged.cues.len(),
            dropped_duplicate_audio_packets: staged.dropped_duplicate_audio_packets,
            companion_commits,
            stats: staged.write_stats,
        })
    }

    /// Discard a staged job, unlink any brand-new uncommitted companion files
    /// created by the aborted stage, and truncate uncommitted tail bytes back
    /// to the last checkpoint.
    pub fn abort_staged(&mut self, mut staged: StagedJob) -> Result<()> {
        use rustix::fs::{AtFlags, unlinkat};

        self.verify_staged_handle(&staged)?;
        self.pending_stage_token = None;
        self.rollback_uncommitted();
        if let Some(parent_dir) = self.path.parent()
            && let Ok(dir_fd) = File::open(parent_dir)
            && let Ok(dir_meta) = dir_fd.metadata()
            && (dir_meta.dev(), dir_meta.ino()) == self.dir_identity
        {
            let mut unlinked_any = false;
            for comp in &mut staged.staged_companions {
                if comp.previous_len == 0 {
                    let comp_path = parent_dir.join(&comp.stream_state.file_name);
                    if let (Ok(held), Ok(cur)) =
                        (comp.file.metadata(), comp_path.symlink_metadata())
                        && cur.is_file()
                        && held.nlink() == 1
                        && (held.dev(), held.ino()) == (cur.dev(), cur.ino())
                        && unlinkat(
                            &dir_fd,
                            comp.stream_state.file_name.as_str(),
                            AtFlags::empty(),
                        )
                        .is_ok()
                    {
                        comp.armed = false;
                        unlinked_any = true;
                    }
                }
            }
            if unlinked_any {
                let _ = dir_fd.sync_all();
            }
        }
        // Dropping `staged` truncates any remaining armed companions while holding locks.
        drop(staged);
        Ok(())
    }

    /// Stream, flush, and commit one job from a `Read` source in a single call.
    pub fn commit_job_from_reader<R: Read>(
        &mut self,
        journal: &mut Journal,
        reader: R,
        job: &JobSpec,
    ) -> Result<CommitOutcome> {
        let staged = self.stage_job_from_reader(journal, reader, job)?;
        self.commit_staged(journal, staged)
    }

    /// Spawn an FFmpeg command with piped stdout, stream bounded clusters directly
    /// into the archive, verify exit status 0, and only then commit to SQLite.
    pub fn commit_job_from_command(
        &mut self,
        journal: &mut Journal,
        cmd: &mut Command,
        job: &JobSpec,
    ) -> Result<CommitOutcome> {
        let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let stdout = child.stdout.take().ok_or("missing child stdout pipe")?;
        let stderr = child.stderr.take().ok_or("missing child stderr pipe")?;

        // Drain stderr concurrently (keeping up to 64 KiB for error diagnostics)
        // so verbose encoder banners (e.g. SVT-AV1) never deadlock the pipe.
        let stderr_task = thread::spawn(move || -> Vec<u8> {
            let mut captured = Vec::new();
            let mut reader = stderr;
            let _ = reader.by_ref().take(64 * 1024).read_to_end(&mut captured);
            let _ = io::copy(&mut reader, &mut io::sink());
            captured
        });

        let staged_res = self.stage_job_from_reader(journal, stdout, job);
        let status = child.wait()?;
        let stderr_bytes = stderr_task.join().unwrap_or_default();

        match staged_res {
            Ok(staged) => {
                if !status.success() {
                    self.abort_staged(staged)?;
                    self.reconcile_companion_intents(journal)?;
                    let detail = String::from_utf8_lossy(&stderr_bytes);
                    return Err(
                        format!("FFmpeg job exited with {status}: {}", detail.trim()).into(),
                    );
                }
                self.commit_staged(journal, staged)
            }
            Err(err) => Err(err),
        }
    }

    /// Append Cues, Attachments, and Tags at the tail, patch the reserved front
    /// region (`SeekHead` + `Void` + `Info` with `Duration`) and known 8-byte
    /// `Segment` size in place, journal header mutations, and never rewrite any
    /// committed Cluster payload.
    pub fn finalize(
        &mut self,
        journal: &mut Journal,
        options: &FinalizeOptions,
    ) -> Result<FinalizeReport> {
        self.verify_journal(journal)?;
        if self.pending_stage_token.is_some() {
            return Err(Box::new(ArchiveError::StagedJobPending));
        }
        let state = self
            .state
            .clone()
            .ok_or("cannot finalize an archive with no committed jobs")?;
        self.ensure_appendable(journal)?;
        self.reconcile_companion_intents(journal)?;
        let cues = journal.archive_cues(&self.stream)?;
        let jobs = journal.archive_jobs(&self.stream)?;

        let tail_start = state.committed_bytes;

        // Pre-encode and validate ALL tail elements AND the front header patch
        // in memory BEFORE touching disk or archive_header_journal so invalid
        // options (such as an oversized title) fail cleanly with zero I/O.
        let mut seek_entries: Vec<(u32, u64)> = Vec::new();
        let mut tail_payload = Vec::new();

        // 1. Cues at tail with fixed 8-byte CueClusterPosition (tagpatch compatible).
        let cues_elem = encode_cues(&cues)?;
        if !cues_elem.is_empty() {
            let cues_rel = tail_start - state.segment_data_offset;
            tail_payload.extend_from_slice(&cues_elem);
            seek_entries.push((id::CUES, cues_rel));
        }

        // 2. Attachments at tail (before Tags so later tag edits remain strictly in-place).
        if !options.attachments.is_empty() {
            let att_pos = (tail_start + tail_payload.len() as u64) - state.segment_data_offset;
            let att_elem = encode_attachments(&options.attachments)?;
            tail_payload.extend_from_slice(&att_elem);
            seek_entries.push((id::ATTACHMENTS, att_pos));
        }

        // 3. Global Tags at the very end of the Segment.
        if !options.tags.is_empty() {
            let tags_pos = (tail_start + tail_payload.len() as u64) - state.segment_data_offset;
            let tags_elem = encode_global_tags(&options.tags)?;
            tail_payload.extend_from_slice(&tags_elem);
            seek_entries.push((id::TAGS, tags_pos));
        }

        let tail_bytes_written = tail_payload.len() as u64;
        let final_bytes = tail_start
            .checked_add(tail_bytes_written)
            .ok_or("finalized archive size overflow")?;

        // Compute duration in TimestampScale ticks from committed archive duration.
        let duration_ticks = if self.committed_archive_ns > 0 {
            self.committed_archive_ns as f64 / state.timestamp_scale_ns as f64
        } else {
            jobs.last().map_or(0.0, |j| j.archive_end_ticks as f64)
        };

        let segment_uid =
            deterministic_segment_uid(&self.recording, &self.stream, &state.tracks_ebml);
        let info_elem = encode_info(
            state.timestamp_scale_ns,
            Some(duration_ticks),
            options.title.as_deref(),
            Some(segment_uid),
        )?;
        let info_len = info_elem.len() as u64;
        if info_len + 64 > state.reserved_bytes {
            return Err("Info element exceeds reserved front space".into());
        }
        let info_rel = state.reserved_bytes - info_len;

        let mut all_seeks = vec![(id::INFO, info_rel), (id::TRACKS, state.tracks_offset)];
        all_seeks.extend(seek_entries);
        let seekhead_elem = encode_seekhead(&all_seeks)?;
        let void_len = info_rel
            .checked_sub(seekhead_elem.len() as u64)
            .filter(|&v| v >= 2)
            .ok_or("reserved front space too small for SeekHead + Void + Info")?;
        let void_elem = void_element(void_len)?;

        let mut front_patch = Vec::with_capacity(usize::try_from(state.reserved_bytes)?);
        front_patch.extend_from_slice(&seekhead_elem);
        front_patch.extend_from_slice(&void_elem);
        front_patch.extend_from_slice(&info_elem);
        if front_patch.len() as u64 != state.reserved_bytes {
            return Err("front header patch size mismatch".into());
        }

        let segment_payload_len = final_bytes
            .checked_sub(state.segment_data_offset)
            .ok_or("invalid Segment payload length")?;
        let seg_header = segment_header_known(segment_payload_len)?;
        let seg_start = state
            .segment_data_offset
            .checked_sub(UNKNOWN_SEGMENT_HEADER.len() as u64)
            .ok_or("invalid Segment header start")?;

        if self.file.metadata()?.len() < tail_start {
            return Err("archive shorter than committed checkpoint".into());
        }
        verify_checkpoint_tracks(&mut self.file, &state)?;

        // Execute disk & header-journal mutations; recover back to the growing
        // checkpoint on any error so failed finalizations never leave stale tail
        // bytes or a pending header journal blocking future appends.
        let mut header_patching_started = false;
        let io_result: Result<()> = (|| {
            if self.file.metadata()?.len() > tail_start {
                self.file.set_len(tail_start)?;
            }
            self.file.seek(SeekFrom::Start(tail_start))?;
            if !tail_payload.is_empty() {
                self.file.write_all(&tail_payload)?;
            }
            if self.file.metadata()?.len() != final_bytes {
                self.file.set_len(final_bytes)?;
            }
            self.file.sync_all()?;

            journal.set_archive_header_journal(
                &ArchiveHeaderJournal {
                    stream: self.stream.clone(),
                    phase: ArchiveHeaderPhase::TailAppended,
                    tail_offset: tail_start,
                    final_bytes,
                },
                false,
            )?;

            header_patching_started = true;
            journal.set_archive_header_journal(
                &ArchiveHeaderJournal {
                    stream: self.stream.clone(),
                    phase: ArchiveHeaderPhase::HeaderPatching,
                    tail_offset: tail_start,
                    final_bytes,
                },
                false,
            )?;

            self.file.seek(SeekFrom::Start(seg_start))?;
            self.file.write_all(&seg_header)?;
            self.file.write_all(&front_patch)?;
            self.file.sync_all()?;

            // Re-read the actual container and its seek/cue targets before
            // publishing the finalized checkpoint. Skip encoded media payloads.
            let verified = ebml::verify_mkv_file(&mut *self.file)?;
            if verified.layout.file_len != final_bytes
                || verified.layout.segment_data_offset != state.segment_data_offset
                || verified.layout.segment_known_size != Some(segment_payload_len)
                || verified.timestamp_scale_ns != state.timestamp_scale_ns
                || verified.duration_ticks != Some(duration_ticks)
                || verified.seekhead_entries != all_seeks
                || verified.cue_count != cues.len()
                || !verified.fixed_width_cue_positions
            {
                return Err("finalized Matroska layout does not match the archive plan".into());
            }
            let mut clusters = verified
                .layout
                .children
                .iter()
                .filter(|e| e.id == id::CLUSTER);
            for job in &jobs {
                let mut pos = job.byte_start;
                for _ in 0..job.cluster_count {
                    let cluster = clusters.next().ok_or("missing committed Cluster")?;
                    if cluster.start != pos {
                        return Err("Cluster offset does not match committed job".into());
                    }
                    pos = cluster.end();
                }
                if pos != job.byte_end {
                    return Err("Cluster extent does not match committed job".into());
                }
            }
            if clusters.next().is_some() || jobs.last().map(|j| j.byte_end) != Some(tail_start) {
                return Err("unexpected Cluster count or final job boundary".into());
            }

            journal.set_archive_header_journal(
                &ArchiveHeaderJournal {
                    stream: self.stream.clone(),
                    phase: ArchiveHeaderPhase::Finalized,
                    tail_offset: tail_start,
                    final_bytes,
                },
                true,
            )?;
            Ok(())
        })();

        if let Err(err) = io_result {
            // Only clear the header recovery marker back to Idle if BOTH
            // restoration/truncation AND sync_all succeed; otherwise keep
            // TailAppended / HeaderPatching pending so reopen repairs it.
            let rollback_ok = (|| -> io::Result<()> {
                if header_patching_started {
                    restore_growing_header(&mut self.file, &state)
                        .map_err(|e| io::Error::other(e.to_string()))?;
                }
                self.file.set_len(tail_start)?;
                self.file.seek(SeekFrom::Start(tail_start))?;
                self.file.sync_all()?;
                Ok(())
            })()
            .is_ok();
            if rollback_ok {
                let _ = journal.set_archive_header_journal(
                    &ArchiveHeaderJournal {
                        stream: self.stream.clone(),
                        phase: ArchiveHeaderPhase::Idle,
                        tail_offset: tail_start,
                        final_bytes: tail_start,
                    },
                    false,
                );
            }
            return Err(err);
        }

        let header_bytes_written = seg_header.len() as u64 + front_patch.len() as u64;
        self.stats.header_bytes_written += header_bytes_written;
        self.stats.tail_bytes_written += tail_bytes_written;

        let mut updated = state;
        updated.finalized = true;
        updated.committed_bytes = final_bytes;
        self.state = Some(updated);

        Ok(FinalizeReport {
            final_bytes,
            header_bytes_written,
            tail_bytes_written,
            cues_count: cues.len(),
            attachments_count: options.attachments.len(),
            segment_data_offset: seg_start + UNKNOWN_SEGMENT_HEADER.len() as u64,
            tracks_offset: self.state.as_ref().unwrap().tracks_offset,
        })
    }
}

#[derive(Default)]
struct BaseVideoState {
    local_origin: Option<i64>,
    frames: Vec<(i64, Option<i64>)>,
}

/// Validate video coverage across the entire requested span in presentation
/// order (allowing arbitrary B-frame decode reordering):
/// - Constant-rate tracks (`DefaultDuration` present): checks frame count,
///   every consecutive presentation gap, and total covered span against the
///   declared cadence.
/// - Variable-rate tracks (`DefaultDuration` absent): validates explicit
///   `BlockDuration` intervals (or inferred cadence) in presentation order so
///   missing interior intervals cannot hide behind first/last frame timestamps.
fn validate_video_coverage(
    video_track: &TrackConfig,
    archive_origin_ns: i128,
    frames: &[(i64, Option<i64>)],
    job_duration_ns: i128,
    timestamp_scale_ns: u64,
) -> Result<()> {
    if frames.is_empty() {
        return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
            "video track {} produced no frames",
            video_track.track_number
        ))));
    }
    let mut sorted = frames.to_vec();
    sorted.sort_unstable_by_key(|&(pts, _)| pts);

    for pair in sorted.windows(2) {
        if pair[1].0 <= pair[0].0 {
            return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                "video track {} has duplicate presentation timestamp {}",
                video_track.track_number, pair[1].0
            ))));
        }
    }

    let scale = i128::from(timestamp_scale_ns);
    let archive_origin_ticks = round_div_i128(archive_origin_ns, scale);
    let job_end_ticks = round_div_i128(archive_origin_ns + job_duration_ns, scale);
    let expected_ticks = round_div_i128(job_duration_ns, scale);

    if sorted[0].0 < archive_origin_ticks {
        return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
            "video track {} starts at {} ticks before job start {archive_origin_ticks}",
            video_track.track_number, sorted[0].0
        ))));
    }
    // Every video frame must start strictly before the job's exclusive end so
    // it can never duplicate or overlap the first frame of the following job.
    let last_pts = sorted.last().unwrap().0;
    if last_pts >= job_end_ticks {
        return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
            "video track {} frame at {} ticks reaches or exceeds job exclusive end {}",
            video_track.track_number, last_pts, job_end_ticks
        ))));
    }

    if let Some(def_ns) = video_track.default_duration_ns
        && def_ns > 0
    {
        let def_ticks_ceil = ((i128::from(def_ns) + scale - 1) / scale) as i64;
        let def_ticks_round = round_div_i128(i128::from(def_ns), scale).max(1);

        // A whole number of frames needs only timestamp rounding slack.
        // DefaultDuration itself may be rounded to integral nanoseconds.
        let expected_frames = round_div_i128(job_duration_ns, i128::from(def_ns)).max(1);
        let cadence_error = job_duration_ns - i128::from(expected_frames) * i128::from(def_ns);
        let aligned = cadence_error.abs() <= scale / 2 + i128::from(expected_frames);
        let slack = if aligned { 2 } else { def_ticks_ceil + 2 };
        if sorted[0].0 - archive_origin_ticks > slack {
            return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                "video track {} starts at {} ticks instead of {}",
                video_track.track_number, sorted[0].0, archive_origin_ticks
            ))));
        }

        let actual_frames = i64::try_from(sorted.len())?;
        if (actual_frames - expected_frames).abs() > i64::from(!aligned) {
            return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                "video track {} has {actual_frames} frames, expected ~{expected_frames} for {expected_ticks}-tick span",
                video_track.track_number
            ))));
        }

        // Check every consecutive presentation interval for interior missing frames,
        // respecting explicit BlockDurations whenever present.
        let max_gap = def_ticks_ceil + 2;
        for pair in sorted.windows(2) {
            let gap = pair[1].0 - pair[0].0;
            let max_pair_gap = match pair[0].1 {
                Some(explicit_dur) => explicit_dur + 2,
                None => max_gap,
            };
            if gap > max_pair_gap {
                return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                    "video track {} missing interior frames (gap {gap} ticks > max {max_pair_gap} ticks)",
                    video_track.track_number
                ))));
            }
        }

        let last = sorted.last().unwrap();
        let (last_dur, end_slack) = match last.1 {
            Some(explicit_dur) => (explicit_dur, 2),
            None => (def_ticks_round, slack),
        };
        let covered_ticks = (last.0 - archive_origin_ticks) + last_dur;
        if covered_ticks + end_slack < expected_ticks || covered_ticks > expected_ticks + slack {
            return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                "video track {} covers {covered_ticks} ticks, expected {expected_ticks} ticks",
                video_track.track_number
            ))));
        }
        return Ok(());
    }

    // Variable-rate video track (no DefaultDuration).
    if (sorted[0].0 - archive_origin_ticks).abs() > 2 {
        return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
            "variable-rate video track {} starts at {} ticks instead of {}",
            video_track.track_number, sorted[0].0, archive_origin_ticks
        ))));
    }
    let implicit_deltas: Vec<i64> = sorted
        .windows(2)
        .filter(|p| p[0].1.is_none())
        .map(|p| p[1].0 - p[0].0)
        .collect();
    let min_implicit_delta = implicit_deltas.iter().copied().min().unwrap_or(0);
    let max_implicit_delta = implicit_deltas.iter().copied().max().unwrap_or(0);
    for pair in sorted.windows(2) {
        let gap = pair[1].0 - pair[0].0;
        if let Some(dur) = pair[0].1 {
            if gap > dur + 2 {
                return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                    "variable-rate video track {} has uncovered interior gap ({gap} ticks > BlockDuration {dur})",
                    video_track.track_number
                ))));
            }
        } else {
            // Without BlockDuration, reject large unrepresented gaps between frames.
            let allowed = (min_implicit_delta * 2).max(2);
            if gap > allowed || gap > 100 {
                return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                    "variable-rate video track {} has unrepresented interior gap of {gap} ticks",
                    video_track.track_number
                ))));
            }
        }
    }

    let last = sorted.last().unwrap();
    let last_offset = last.0 - archive_origin_ticks;
    match last.1 {
        Some(explicit_dur) => {
            let covered_ticks = last_offset + explicit_dur;
            let max_overrun = explicit_dur.clamp(2, 100) + 2;
            if covered_ticks + 2 < expected_ticks || covered_ticks > expected_ticks + max_overrun {
                return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                    "variable-rate video track {} covers {covered_ticks} ticks, expected {expected_ticks} ticks",
                    video_track.track_number
                ))));
            }
        }
        None => {
            let (min_last_dur, max_last_dur) =
                if !implicit_deltas.is_empty() && max_implicit_delta <= 100 {
                    (min_implicit_delta, max_implicit_delta)
                } else {
                    (0, 0)
                };
            let min_covered = last_offset + min_last_dur;
            let max_covered = last_offset + max_last_dur;
            if max_covered + 2 < expected_ticks || min_covered > expected_ticks + max_last_dur + 2 {
                return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                    "variable-rate video track {} covers {max_covered} ticks, expected {expected_ticks} ticks",
                    video_track.track_number
                ))));
            }
        }
    }
    Ok(())
}

fn validate_audio_coverage(
    layout: &TrackLayout,
    audio_state: &BTreeMap<u64, AudioTrackContinuity>,
    kept_this_job: &HashMap<u64, u64>,
    expected_end_ns: i128,
    timestamp_scale_ns: u64,
    gap_tolerance_ns: i64,
) -> Result<()> {
    for audio in layout.audio_tracks() {
        let kept = *kept_this_job.get(&audio.track_number).unwrap_or(&0);
        if kept == 0 {
            return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                "declared audio track {} received zero packets in job",
                audio.track_number
            ))));
        }
        let Some((next_ns, last_pts)) = audio_state
            .get(&audio.track_number)
            .and_then(|cont| cont.expected_next_ns.zip(cont.last_pts_ticks))
        else {
            return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                "audio track {} coverage cannot be established (unknown packet duration)",
                audio.track_number
            ))));
        };
        // Matroska stores block timestamps before subtracting CodecDelay.
        // Compare both edges of the final packet on the presentation timeline.
        let delay = i128::from(audio.codec_delay_ns);
        let presented_start_ns = i128::from(last_pts) * i128::from(timestamp_scale_ns) - delay;
        let presented_end_ns = i128::from(next_ns) - delay;
        if presented_start_ns >= expected_end_ns {
            return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                "audio track {} has a packet at {presented_start_ns} ns at or beyond job end {expected_end_ns} ns",
                audio.track_number
            ))));
        }
        // A cut may fall between packets. Base the allowance on the
        // actual final packet after discard padding, plus tick rounding.
        let packet_ns = (presented_end_ns - presented_start_ns).max(0);
        let rounding_ns = i128::from(gap_tolerance_ns).min(i128::from(timestamp_scale_ns));
        if presented_end_ns + packet_ns + rounding_ns < expected_end_ns {
            return Err(Box::new(ArchiveError::IncompleteCoverage(format!(
                "audio track {} ends at {} ms, short of requested {} ms",
                audio.track_number,
                presented_end_ns / 1_000_000,
                expected_end_ns / 1_000_000
            ))));
        }
    }
    Ok(())
}

struct InitialHeaderInfo {
    segment_data_offset: u64,
    tracks_offset: u64,
    total_bytes: u64,
}

fn deterministic_segment_uid(recording: &Recording, stream: &str, tracks_ebml: &[u8]) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(b"ephemera-segment-uid-v2:");
    hasher.update(recording.capture_start_utc_us.to_be_bytes());
    for field in [
        recording.broadcast.platform.as_str(),
        recording.broadcast.id.as_str(),
        stream,
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hasher.update(tracks_ebml);
    let digest = hasher.finalize();
    let mut uid = [0u8; 16];
    uid.copy_from_slice(&digest[..16]);
    uid
}

fn build_growing_front_region(
    reserved_bytes: u64,
    tracks_offset: u64,
    timestamp_scale_ns: u64,
) -> Result<Vec<u8>> {
    let info_elem = encode_info(timestamp_scale_ns, None, None, None)?;
    let info_rel = reserved_bytes
        .checked_sub(info_elem.len() as u64)
        .ok_or("reserved_bytes too small for preliminary Info")?;
    let seekhead_elem = encode_seekhead(&[(id::INFO, info_rel), (id::TRACKS, tracks_offset)])?;
    let void_len = info_rel
        .checked_sub(seekhead_elem.len() as u64)
        .filter(|&v| v >= 2)
        .ok_or("reserved_bytes too small for preliminary SeekHead + Void + Info")?;
    let void_elem = void_element(void_len)?;

    let mut front = Vec::with_capacity(usize::try_from(reserved_bytes)?);
    front.extend_from_slice(&seekhead_elem);
    front.extend_from_slice(&void_elem);
    front.extend_from_slice(&info_elem);
    if front.len() as u64 != reserved_bytes {
        return Err("growing front header size mismatch".into());
    }
    Ok(front)
}

/// Write EBML header + unknown-size Segment + preliminary SeekHead/Void/Info
/// inside `reserved_bytes` + Tracks so even the growing MKV is valid Matroska.
fn write_initial_header(
    file: &mut File,
    raw_ebml: &[u8],
    reserved_bytes: u64,
    timestamp_scale_ns: u64,
    tracks_ebml: &[u8],
) -> Result<InitialHeaderInfo> {
    file.seek(SeekFrom::Start(0))?;
    file.write_all(raw_ebml)?;
    file.write_all(&UNKNOWN_SEGMENT_HEADER)?;
    let segment_data_offset = file.stream_position()?;

    let front = build_growing_front_region(reserved_bytes, reserved_bytes, timestamp_scale_ns)?;
    file.write_all(&front)?;

    let tracks_pos = file.stream_position()?;
    let tracks_offset = tracks_pos - segment_data_offset;
    debug_assert_eq!(tracks_offset, reserved_bytes);

    let tracks_elem = element_bytes(id::TRACKS, tracks_ebml)?;
    file.write_all(&tracks_elem)?;
    let total_bytes = file.stream_position()?;
    Ok(InitialHeaderInfo {
        segment_data_offset,
        tracks_offset,
        total_bytes,
    })
}

fn encode_cues(cues: &[ArchiveCuePoint]) -> Result<Vec<u8>> {
    if cues.is_empty() {
        return Ok(Vec::new());
    }
    let mut body = Vec::new();
    for cue in cues {
        let mut tpos = uint_element(id::CUE_TRACK, cue.track_number)?;
        // Fixed 8-byte CueClusterPosition keeps Cues size invariant for tagpatch.
        tpos.extend(uint8_element(
            id::CUE_CLUSTER_POSITION,
            cue.cluster_rel_offset,
        ));
        tpos.extend(uint_element(
            id::CUE_RELATIVE_POSITION,
            cue.relative_position,
        )?);
        let mut point = uint_element(id::CUE_TIME, cue.cue_ticks)?;
        point.extend(element_bytes(id::CUE_TRACK_POSITIONS, &tpos)?);
        body.extend(element_bytes(id::CUE_POINT, &point)?);
    }
    element_bytes(id::CUES, &body)
}

fn encode_attachments(attachments: &[AttachmentSpec]) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    for (idx, att) in attachments.iter().enumerate() {
        if att.name.is_empty() || att.media_type.is_empty() {
            return Err("attachment requires non-empty name and media_type".into());
        }
        let mut item = Vec::new();
        if let Some(desc) = &att.description {
            item.extend(element_bytes(id::FILE_DESCRIPTION, desc.as_bytes())?);
        }
        item.extend(element_bytes(id::FILE_NAME, att.name.as_bytes())?);
        item.extend(element_bytes(
            id::FILE_MEDIA_TYPE,
            att.media_type.as_bytes(),
        )?);
        item.extend(element_bytes(id::FILE_DATA, &att.data)?);
        item.extend(uint8_element(id::FILE_UID, (idx as u64) + 1));
        body.extend(element_bytes(id::ATTACHED_FILE, &item)?);
    }
    element_bytes(id::ATTACHMENTS, &body)
}

fn encode_global_tags(tags: &[(String, String)]) -> Result<Vec<u8>> {
    let targets = element_bytes(id::TARGETS, &uint_element(id::TARGET_TYPE_VALUE, 50)?)?;
    let mut tag_body = targets;
    for (name, value) in tags {
        if name.is_empty() {
            return Err("tag name cannot be empty".into());
        }
        let mut st = element_bytes(id::TAG_NAME, name.as_bytes())?;
        st.extend(element_bytes(id::TAG_STRING, value.as_bytes())?);
        tag_body.extend(element_bytes(id::SIMPLE_TAG, &st)?);
    }
    element_bytes(id::TAGS, &element_bytes(id::TAG, &tag_body)?)
}

struct CompanionTarget {
    companion_idx: usize,
    remapped_track_number: u64,
    track_config: TrackConfig,
}

struct CompanionStaging {
    stream: String,
    file_name: String,
    file: Option<LockedFile>,
    previous_len: u64,
    created_new: bool,
    gap_before: bool,
    segment_data_offset: u64,
    reserved_bytes: u64,
    tracks_offset: u64,
    origin_broadcast_us: i64,
    archive_origin_ns: i128,
    tracks_ebml: Vec<u8>,
    layout: TrackLayout,
    video_local_origin: Option<i64>,
    video_frames: Vec<(i64, Option<i64>)>,
    audio_state: BTreeMap<u64, AudioTrackContinuity>,
    audio_at_cut: HashMap<u64, bool>,
    audio_kept_this_job: HashMap<u64, u64>,
    next_job_index: u64,
    job_byte_start: Option<u64>,
    cluster_count: u64,
    cues: Vec<ArchiveCuePoint>,
    dropped_duplicate_audio: u64,
    header_bytes_written: u64,
    payload_bytes_written: u64,
    disarm_rollback: bool,
}

impl Drop for CompanionStaging {
    fn drop(&mut self) {
        if !self.disarm_rollback
            && let Some(file) = self.file.as_ref()
        {
            let _ = file.set_len(self.previous_len);
            let _ = file.sync_all();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_companions(
    journal: &mut Journal,
    base_stream: &str,
    base_archive_origin_ns: i128,
    raw_ebml: &[u8],
    timestamp_scale_ns: u64,
    reserved_bytes: u64,
    job: &JobSpec,
    extra_tracks: &[TrackConfig],
    routes: &mut HashMap<u64, CompanionTarget>,
    companions: &mut Vec<CompanionStaging>,
) -> Result<()> {
    let base_jobs = journal.archive_jobs(base_stream)?;
    for track in extra_tracks {
        let stream = track.companion_key();
        let file_name = format!("{stream}.mkv");
        validate_archive_file_name(&file_name)?;
        if let Some(owner) = journal.archive_stream_by_file(&file_name)?
            && owner != stream
        {
            return Err(format!(
                "companion file '{file_name}' is already owned by stream '{owner}'"
            )
            .into());
        }
        let path = journal.directory().join(&file_name);
        let comp_tracks_ebml = build_companion_tracks_body(std::slice::from_ref(track))?;
        let comp_layout = parse_tracks(&comp_tracks_ebml)?;
        let existing = journal.archive_stream(&stream)?;

        let staging = match existing {
            Some(state) => {
                if state.file_name != file_name {
                    return Err("companion stream file name mismatch".into());
                }
                let (file, state) =
                    open_and_verify_existing_stream(journal, &stream, &path, &state)?;
                if state.finalized {
                    return Err(Box::new(ArchiveError::AlreadyFinalized));
                }
                if state.timestamp_scale_ns != timestamp_scale_ns {
                    return Err(Box::new(ArchiveError::IncompatibleTracks(format!(
                        "companion stream {stream} TimestampScale mismatch ({} -> {timestamp_scale_ns})",
                        state.timestamp_scale_ns
                    ))));
                }
                if job.source_span_us.start < state.committed_end_us {
                    return Err(Box::new(ArchiveError::NonContiguousJob(format!(
                        "job start {} precedes companion '{stream}' committed end {}",
                        job.source_span_us.start, state.committed_end_us
                    ))));
                }
                let locked: TrackLayout = serde_json::from_str(&state.track_layout_json)?;
                if compare_tracks(&locked, &comp_layout) != TrackMatch::Exact {
                    return Err(Box::new(ArchiveError::IncompatibleTracks(format!(
                        "late track {} incompatible with existing companion stream {stream}",
                        track.track_number
                    ))));
                }
                let audio_state: BTreeMap<u64, AudioTrackContinuity> =
                    serde_json::from_str(&state.audio_state_json)?;
                let audio_at_cut = audio_state.keys().map(|&k| (k, true)).collect();
                let jobs = journal.archive_jobs(&stream)?;
                let next_job_index = jobs.last().map_or(0, |j| j.job_index + 1);
                let base_before_comp_ns: i128 = base_jobs
                    .iter()
                    .filter(|bj| bj.source_end_us <= state.origin_broadcast_us)
                    .map(|bj| i128::from(bj.source_end_us - bj.source_start_us) * 1000)
                    .sum();
                let own_sum_ns: i128 = jobs
                    .iter()
                    .map(|j| i128::from(j.source_end_us - j.source_start_us) * 1000)
                    .sum();
                let own_end_ns = jobs.last().map_or(0, |j| {
                    i128::from(j.archive_end_ticks) * i128::from(state.timestamp_scale_ns)
                });
                let archive_origin_ns = (base_archive_origin_ns - base_before_comp_ns)
                    .max(own_sum_ns)
                    .max(own_end_ns);
                let gap_before =
                    job.allow_gap_before || job.source_span_us.start > state.committed_end_us;
                CompanionStaging {
                    stream,
                    file_name,
                    file: Some(file),
                    previous_len: state.committed_bytes,
                    created_new: false,
                    gap_before,
                    segment_data_offset: state.segment_data_offset,
                    reserved_bytes: state.reserved_bytes,
                    tracks_offset: state.tracks_offset,
                    origin_broadcast_us: state.origin_broadcast_us,
                    archive_origin_ns,
                    tracks_ebml: state.tracks_ebml,
                    layout: locked,
                    video_local_origin: None,
                    video_frames: Vec::new(),
                    audio_state,
                    audio_at_cut,
                    audio_kept_this_job: HashMap::new(),
                    next_job_index,
                    job_byte_start: None,
                    cluster_count: 0,
                    cues: Vec::new(),
                    dropped_duplicate_audio: 0,
                    header_bytes_written: 0,
                    payload_bytes_written: 0,
                    disarm_rollback: false,
                }
            }
            None => {
                let (mut file, created_new) =
                    open_or_create_intent_file(journal, &stream, &file_name, &path)?;
                let init = write_initial_header(
                    &mut file,
                    raw_ebml,
                    reserved_bytes,
                    timestamp_scale_ns,
                    &comp_tracks_ebml,
                )?;
                let mut audio_state = BTreeMap::new();
                let mut audio_at_cut = HashMap::new();
                for audio in comp_layout.audio_tracks() {
                    audio_state.insert(audio.track_number, AudioTrackContinuity::new(audio));
                    audio_at_cut.insert(audio.track_number, false);
                }
                CompanionStaging {
                    stream,
                    file_name,
                    file: Some(file),
                    previous_len: 0,
                    created_new,
                    gap_before: false,
                    segment_data_offset: init.segment_data_offset,
                    reserved_bytes,
                    tracks_offset: init.tracks_offset,
                    origin_broadcast_us: job.source_span_us.start,
                    archive_origin_ns: 0,
                    tracks_ebml: comp_tracks_ebml,
                    layout: comp_layout,
                    video_local_origin: None,
                    video_frames: Vec::new(),
                    audio_state,
                    audio_at_cut,
                    audio_kept_this_job: HashMap::new(),
                    next_job_index: 0,
                    job_byte_start: None,
                    cluster_count: 0,
                    cues: Vec::new(),
                    dropped_duplicate_audio: 0,
                    header_bytes_written: init.total_bytes,
                    payload_bytes_written: 0,
                    disarm_rollback: false,
                }
            }
        };

        let comp_idx = companions.len();
        let remapped_cfg = staging.layout.tracks[0].clone();
        companions.push(staging);
        routes.insert(
            track.track_number,
            CompanionTarget {
                companion_idx: comp_idx,
                remapped_track_number: 1,
                track_config: remapped_cfg,
            },
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finalize_companion_staging(
    mut comp: CompanionStaging,
    job: &JobSpec,
    timestamp_scale_ns: u64,
    job_duration_ns: i128,
    comp_origin_ticks: i64,
    write_stats: &mut WriteStats,
    any_new_companion: &mut bool,
    sync_fn: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<StagedCompanion> {
    // Borrow the file while syncing and building commit records so
    // CompanionStaging::drop keeps rollback armed on any sync/position error.
    let comp_end = {
        let comp_file = comp
            .file
            .as_mut()
            .ok_or("companion file handle missing during sync")?;
        sync_fn(&mut *comp_file)?;
        comp_file.stream_position()?
    };
    let comp_start_ticks = u64::try_from(comp_origin_ticks.max(0))?;
    let comp_end_ticks = u64::try_from(
        round_div_i128(
            comp.archive_origin_ns + job_duration_ns,
            i128::from(timestamp_scale_ns),
        )
        .max(i64::try_from(comp_start_ticks)? + 1),
    )?;
    let comp_state = ArchiveStreamState {
        stream: comp.stream.clone(),
        file_name: comp.file_name.clone(),
        segment_data_offset: comp.segment_data_offset,
        reserved_bytes: comp.reserved_bytes,
        tracks_offset: comp.tracks_offset,
        timestamp_scale_ns,
        origin_broadcast_us: comp.origin_broadcast_us,
        committed_bytes: comp_end,
        committed_end_us: job.source_span_us.end,
        tracks_ebml: std::mem::take(&mut comp.tracks_ebml),
        track_layout_json: serde_json::to_string(&comp.layout)?,
        audio_state_json: serde_json::to_string(&comp.audio_state)?,
        finalized: false,
    };
    let comp_job = ArchiveJobRecord {
        stream: comp.stream.clone(),
        job_index: comp.next_job_index,
        source_start_us: job.source_span_us.start,
        source_end_us: job.source_span_us.end,
        archive_start_ticks: comp_start_ticks,
        archive_end_ticks: comp_end_ticks,
        byte_start: comp.job_byte_start.unwrap(),
        byte_end: comp_end,
        cluster_count: comp.cluster_count,
        source_fragments: job.source_fragments.clone(),
    };
    write_stats.header_bytes_written += comp.header_bytes_written;
    write_stats.payload_bytes_written += comp.payload_bytes_written;
    if comp.created_new {
        *any_new_companion = true;
    }

    // Infallible handoff: transfer ownership from CompanionStaging into
    // StagedCompanion so rollback stays armed continuously with zero gap.
    let comp_file = comp.file.take().unwrap();
    comp.disarm_rollback = true;
    Ok(StagedCompanion {
        file: comp_file,
        previous_len: comp.previous_len,
        armed: true,
        stream_state: comp_state,
        job_record: comp_job,
        cues: std::mem::take(&mut comp.cues),
        dropped_duplicate_audio_packets: comp.dropped_duplicate_audio,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::{BroadcastId, Recording};
    use std::io::Cursor;
    use tempfile::tempdir;

    fn sample_recording() -> Recording {
        Recording {
            broadcast: BroadcastId {
                platform: "kick".into(),
                id: "unit-lock-reval".into(),
            },
            platform_start_utc_us: 1_800_000_000_000_000,
            capture_start_utc_us: 1_800_000_000_000_000,
        }
    }

    #[test]
    fn segment_uid_distinguishes_recordings_with_identical_tracks() {
        let mut recording = sample_recording();
        let uid = |rec: &Recording| deterministic_segment_uid(rec, "audio-2", b"same tracks");
        let original = uid(&recording);
        assert_eq!(original, uid(&recording.clone()));
        recording.broadcast.id.push('2');
        assert_ne!(original, uid(&recording));
    }

    fn minimal_mkv_bytes() -> Result<Vec<u8>> {
        let mut vinfo = uint_element(id::PIXEL_WIDTH, 160)?;
        vinfo.extend(uint_element(id::PIXEL_HEIGHT, 96)?);
        let mut entry = uint_element(id::TRACK_NUMBER, 1)?;
        entry.extend(uint_element(id::TRACK_UID, 1)?);
        entry.extend(uint_element(id::TRACK_TYPE, 1)?);
        entry.extend(element_bytes(id::CODEC_ID, b"V_AV1")?);
        entry.extend(uint_element(id::DEFAULT_DURATION, 40_000_000)?);
        entry.extend(element_bytes(id::VIDEO, &vinfo)?);
        let tracks = element_bytes(id::TRACK_ENTRY, &entry)?;

        let ebml_body = element_bytes(id::DOC_TYPE, b"matroska")?;
        let mut out = element_bytes(id::EBML, &ebml_body)?;
        out.extend_from_slice(&UNKNOWN_SEGMENT_HEADER);
        out.extend(encode_info(1_000_000, None, None, None)?);
        out.extend(element_bytes(id::TRACKS, &tracks)?);
        let mut cbody = uint_element(id::TIMESTAMP, 0)?;
        for (rel, flags) in [(0i16, 0x80u8), (40i16, 0x00u8)] {
            let mut b = Vec::new();
            ebml::push_vint(&mut b, 1)?;
            b.extend_from_slice(&rel.to_be_bytes());
            b.push(flags);
            b.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
            cbody.extend(element_bytes(id::SIMPLE_BLOCK, &b)?);
        }
        out.extend(element_bytes(id::CLUSTER, &cbody)?);
        Ok(out)
    }

    #[test]
    fn recovery_preserves_a_replacement_even_with_a_pending_patch() -> Result<()> {
        let dir = tempdir()?;
        let mut journal = Journal::create(dir.path(), sample_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(minimal_mkv_bytes()?),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["first".into()],
                allow_gap_before: false,
            },
        )?;
        let path = writer.path().to_owned();
        let committed = writer.committed_bytes();
        drop(writer);

        let foreign = vec![0x55; committed as usize + 512];
        std::fs::rename(&path, dir.path().join("original.mkv"))?;
        std::fs::write(&path, &foreign)?;
        for phase in [ArchiveHeaderPhase::Idle, ArchiveHeaderPhase::HeaderPatching] {
            journal.set_archive_header_journal(
                &ArchiveHeaderJournal {
                    stream: MAIN_STREAM.into(),
                    phase,
                    tail_offset: committed,
                    final_bytes: foreign.len() as u64,
                },
                false,
            )?;
            assert!(ArchiveWriter::open(&mut journal, ArchiveConfig::default()).is_err());
            assert_eq!(std::fs::read(&path)?, foreign);
            assert_eq!(
                journal.archive_header_journal(MAIN_STREAM)?.unwrap().phase,
                phase
            );
        }
        Ok(())
    }

    #[test]
    fn stale_checkpoint_revalidates_under_lock_without_truncating_new_commits() -> Result<()> {
        let dir = tempdir()?;
        let mut journal = Journal::create(dir.path(), sample_recording())?;
        let mkv = minimal_mkv_bytes()?;

        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(mkv.clone()),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["seg-0".into()],
                allow_gap_before: false,
            },
        )?;
        let stale_state_0 = journal.archive_stream("main")?.unwrap();

        // A second job commits before another opener acquires the lock.
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(mkv),
            &JobSpec {
                source_span_us: 80_000..160_000,
                source_fragments: vec!["seg-1".into()],
                allow_gap_before: false,
            },
        )?;
        let committed_1 = writer.committed_bytes();
        let path = writer.path().to_path_buf();
        assert!(committed_1 > stale_state_0.committed_bytes);
        drop(writer);

        // Passing the stale pre-lock checkpoint must NOT truncate Job 1 after locking!
        let (_locked, fresh_state) =
            open_and_verify_existing_stream(&mut journal, "main", &path, &stale_state_0)?;
        assert_eq!(fresh_state.committed_bytes, committed_1);
        assert_eq!(
            std::fs::metadata(&path)?.len(),
            committed_1,
            "stale checkpoint truncated committed Job 1 bytes"
        );
        Ok(())
    }

    #[test]
    fn stale_creation_intent_does_not_truncate_newly_committed_archive() -> Result<()> {
        let dir = tempdir()?;
        let mut journal = Journal::create(dir.path(), sample_recording())?;
        let mkv = minimal_mkv_bytes()?;

        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(mkv),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["seg-0".into()],
                allow_gap_before: false,
            },
        )?;
        let committed_0 = writer.committed_bytes();
        let path = writer.path().to_path_buf();
        drop(writer);

        // Simulate stale intent view racing with a committed stream on the same file.
        assert!(
            journal
                .record_archive_intent("main", "archive.mkv")
                .is_err()
        );
        let res = open_or_create_intent_file(&mut journal, "main", "archive.mkv", &path);
        assert!(
            res.is_err(),
            "intent recovery must refuse or re-check when stream is already committed"
        );
        assert_eq!(
            std::fs::metadata(&path)?.len(),
            committed_0,
            "stale intent recovery truncated a committed archive to zero"
        );
        Ok(())
    }

    #[test]
    fn finalize_verifies_committed_clusters_and_cue_targets_before_publication() -> Result<()> {
        let dir = tempdir()?;
        let mut journal = Journal::create(dir.path(), sample_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let job = writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(minimal_mkv_bytes()?),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["first".into()],
                allow_gap_before: false,
            },
        )?;
        let path = writer.path().to_owned();
        let original = std::fs::read(&path)?;
        let cluster = job.byte_range.start as usize;
        let cue = journal.archive_cues(MAIN_STREAM)?.remove(0);
        let header = ebml::read_header(&mut &original[cluster..])?.unwrap();
        let block = cluster + (header.header_len + cue.relative_position) as usize;
        drop(writer);

        for offset in [cluster, block] {
            let mut corrupt = original.clone();
            corrupt[offset] = 0;
            std::fs::write(&path, &corrupt)?;
            let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
            assert!(
                writer
                    .finalize(&mut journal, &FinalizeOptions::default())
                    .is_err()
            );
            assert!(!journal.archive_stream(MAIN_STREAM)?.unwrap().finalized);
            assert_eq!(
                journal.archive_header_journal(MAIN_STREAM)?.unwrap().phase,
                ArchiveHeaderPhase::Idle
            );
            assert_eq!(std::fs::read(&path)?, corrupt);
        }
        std::fs::write(&path, original)?;
        ArchiveWriter::open(&mut journal, ArchiveConfig::default())?
            .finalize(&mut journal, &FinalizeOptions::default())?;
        Ok(())
    }

    #[test]
    fn pending_header_patch_blocks_finalize_retry() -> Result<()> {
        let dir = tempdir()?;
        let mut journal = Journal::create(dir.path(), sample_recording())?;
        let mkv = minimal_mkv_bytes()?;

        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(mkv),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["seg-0".into()],
                allow_gap_before: false,
            },
        )?;
        let tail_start = writer.committed_bytes();
        journal.set_archive_header_journal(
            &ArchiveHeaderJournal {
                stream: "main".into(),
                phase: ArchiveHeaderPhase::HeaderPatching,
                tail_offset: tail_start,
                final_bytes: tail_start + 64,
            },
            false,
        )?;
        assert!(
            writer
                .finalize(&mut journal, &FinalizeOptions::default())
                .is_err()
        );
        assert_eq!(
            journal.archive_header_journal("main")?.unwrap().phase,
            ArchiveHeaderPhase::HeaderPatching,
            "failed rollback erased the HeaderPatching recovery marker"
        );
        Ok(())
    }

    #[test]
    fn companion_rollback_stays_armed_on_sync_failure() -> Result<()> {
        let dir = tempdir()?;
        let comp_path = dir.path().join("companion-audio-2-und.mkv");
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&comp_path)?;
        f.write_all(&[0x11; 64])?;
        f.sync_all()?;
        let previous_len = 64u64;
        // Write uncommitted tail bytes for the new job.
        f.write_all(&[0x22; 128])?;
        let locked = LockedFile::lock(f, "companion-audio-2-und")?;

        let comp = CompanionStaging {
            stream: "companion-audio-2-und".into(),
            file_name: "companion-audio-2-und.mkv".into(),
            file: Some(locked),
            previous_len,
            created_new: false,
            gap_before: false,
            segment_data_offset: 12,
            reserved_bytes: 512,
            tracks_offset: 512,
            origin_broadcast_us: 0,
            archive_origin_ns: 0,
            tracks_ebml: Vec::new(),
            layout: TrackLayout { tracks: Vec::new() },
            video_local_origin: None,
            video_frames: Vec::new(),
            audio_state: BTreeMap::new(),
            audio_at_cut: HashMap::new(),
            audio_kept_this_job: HashMap::new(),
            next_job_index: 1,
            job_byte_start: Some(previous_len),
            cluster_count: 1,
            cues: Vec::new(),
            dropped_duplicate_audio: 0,
            header_bytes_written: 0,
            payload_bytes_written: 128,
            disarm_rollback: false,
        };
        let spec = JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        };
        let mut stats = WriteStats::default();
        let mut any_new = false;
        let res = finalize_companion_staging(
            comp,
            &spec,
            1_000_000,
            80_000_000,
            0,
            &mut stats,
            &mut any_new,
            |_| Err(io::Error::other("simulated delayed sync EIO")),
        );
        assert!(res.is_err());
        assert_eq!(
            std::fs::metadata(&comp_path)?.len(),
            previous_len,
            "companion uncommitted tail was not rolled back after sync_all failure"
        );
        Ok(())
    }
}
