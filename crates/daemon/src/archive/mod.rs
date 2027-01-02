//! Incremental Matroska archive writer.
//!
//! Streams bounded clusters from FFmpeg stdout into a single growing Segment,
//! validates track configuration, normalizes timestamps, preserves decode order,
//! checks independent starts and audio sample continuity across cuts, isolates
//! late tracks safely into companion files, and finalizes in place without
//! rewriting committed media payloads.

pub mod cluster;
pub mod ebml;
pub mod tracks;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
    ArchiveStreamState, Journal, Result,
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
/// incompatibility and late tracks from I/O or container failures while
/// keeping source originals intact.
#[derive(Debug)]
pub enum ArchiveError {
    IncompatibleTracks(String),
    LateTracks { extra_tracks: Vec<TrackConfig> },
    NonContiguousJob(String),
    NotIndependentStart(String),
    AudioContinuity(String),
    ClusterTooLarge(String),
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
            Self::AudioContinuity(msg) => write!(f, "audio continuity violation: {msg}"),
            Self::ClusterTooLarge(msg) => write!(f, "cluster exceeds bound: {msg}"),
            Self::AlreadyFinalized => write!(f, "archive stream is already finalized"),
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for ArchiveError {}

/// Pending, disk-synced job ready to be committed atomically to SQLite.
/// Dropping without calling [`ArchiveWriter::commit_staged`] leaves the MKV
/// untouched on the next open/abort because the journal has not advanced.
pub struct StagedJob {
    stream_state: ArchiveStreamState,
    job_record: ArchiveJobRecord,
    cues: Vec<ArchiveCuePoint>,
    next_audio_state: BTreeMap<u64, AudioTrackContinuity>,
    next_committed_archive_ns: i128,
    dropped_duplicate_audio_packets: u64,
    staged_companions: Vec<StagedCompanion>,
    write_stats: WriteStats,
}

struct StagedCompanion {
    path: PathBuf,
    previous_len: u64,
    stream_state: ArchiveStreamState,
    job_record: ArchiveJobRecord,
    cues: Vec<ArchiveCuePoint>,
    dropped_duplicate_audio_packets: u64,
}

/// Incremental Matroska writer bound to one recording directory and one stream
/// (`"main"` or a named companion stream).
pub struct ArchiveWriter {
    stream: String,
    file_name: String,
    path: PathBuf,
    file: File,
    config: ArchiveConfig,
    state: Option<ArchiveStreamState>,
    layout: Option<TrackLayout>,
    audio_state: BTreeMap<u64, AudioTrackContinuity>,
    next_job_index: u64,
    committed_archive_ns: i128,
    stats: WriteStats,
}

impl ArchiveWriter {
    /// Open or resume the primary `"main"` archive stream (`archive.mkv`).
    /// Validates any existing checkpoint and truncates only uncommitted tail bytes.
    pub fn open(journal: &mut Journal, config: ArchiveConfig) -> Result<Self> {
        Self::open_stream(journal, MAIN_STREAM, MAIN_FILE_NAME, config)
    }

    /// Open or resume a named archive stream (`"main"` or a companion stream).
    pub fn open_stream(
        journal: &mut Journal,
        stream: &str,
        file_name: &str,
        config: ArchiveConfig,
    ) -> Result<Self> {
        if config.reserved_bytes < 512 {
            return Err("reserved_bytes must be at least 512".into());
        }
        if config.max_cluster_bytes < 4096 || config.max_header_bytes < 4096 {
            return Err("header and cluster limits must be at least 4096 bytes".into());
        }
        let path = journal.directory().join(file_name);
        let existing = journal.archive_stream(stream)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;

        let (state, layout, audio_state, next_job_index, committed_archive_ns) = match existing {
            Some(state) => {
                if state.file_name != file_name {
                    return Err("archive stream file name mismatch".into());
                }
                let actual_len = file.metadata()?.len();
                if actual_len < state.committed_bytes {
                    return Err(format!(
                        "archive file shorter than committed checkpoint ({actual_len} < {})",
                        state.committed_bytes
                    )
                    .into());
                }
                if !state.finalized && actual_len > state.committed_bytes {
                    file.set_len(state.committed_bytes)?;
                    file.sync_all()?;
                }
                // Verify committed Tracks bytes are still intact at tracks_offset.
                let tracks_pos = state.segment_data_offset + state.tracks_offset;
                file.seek(SeekFrom::Start(tracks_pos))?;
                let header = ebml::read_header(&mut file)?
                    .ok_or("missing Tracks element at committed checkpoint")?;
                if header.id != id::TRACKS || header.size != Some(state.tracks_ebml.len() as u64) {
                    return Err("committed Tracks header does not match journal".into());
                }
                let mut disk_tracks = vec![0u8; state.tracks_ebml.len()];
                file.read_exact(&mut disk_tracks)?;
                if disk_tracks != state.tracks_ebml {
                    return Err("committed Tracks payload does not match journal".into());
                }
                file.seek(SeekFrom::Start(state.committed_bytes))?;

                let layout: TrackLayout = serde_json::from_str(&state.track_layout_json)?;
                let audio_state: BTreeMap<u64, AudioTrackContinuity> =
                    serde_json::from_str(&state.audio_state_json)?;
                let jobs = journal.archive_jobs(stream)?;
                let next_job_index = jobs.last().map_or(0, |j| j.job_index + 1);
                let committed_archive_ns: i128 = jobs
                    .iter()
                    .map(|j| i128::from(j.source_end_us - j.source_start_us) * 1000)
                    .sum();
                (
                    Some(state),
                    Some(layout),
                    audio_state,
                    next_job_index,
                    committed_archive_ns,
                )
            }
            None => {
                // No committed jobs yet: discard any partial uncommitted bytes from a crashed job 0.
                if file.metadata()?.len() > 0 {
                    file.set_len(0)?;
                    file.sync_all()?;
                }
                file.seek(SeekFrom::Start(0))?;
                (None, None, BTreeMap::new(), 0, 0)
            }
        };

        Ok(Self {
            stream: stream.to_owned(),
            file_name: file_name.to_owned(),
            path,
            file,
            config,
            state,
            layout,
            audio_state,
            next_job_index,
            committed_archive_ns,
            stats: WriteStats::default(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn stream(&self) -> &str {
        &self.stream
    }

    pub fn committed_bytes(&self) -> u64 {
        self.state.as_ref().map_or(0, |s| s.committed_bytes)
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

    /// Stream bounded clusters from `reader` (e.g. FFmpeg stdout), validate
    /// tracks, rebase timestamps, check independent starts & audio continuity,
    /// flush bytes to disk, and return a `StagedJob` ready for SQLite commit.
    ///
    /// On any error, uncommitted bytes are truncated immediately so the archive
    /// and source originals remain intact.
    pub fn stage_job_from_reader<R: Read>(
        &mut self,
        journal: &mut Journal,
        reader: R,
        job: &JobSpec,
    ) -> Result<StagedJob> {
        match self.stage_job_inner(journal, reader, job) {
            Ok(staged) => Ok(staged),
            Err(err) => {
                self.rollback_uncommitted();
                Err(err)
            }
        }
    }

    fn stage_job_inner<R: Read>(
        &mut self,
        journal: &mut Journal,
        reader: R,
        job: &JobSpec,
    ) -> Result<StagedJob> {
        if self.state.as_ref().is_some_and(|s| s.finalized) {
            return Err(Box::new(ArchiveError::AlreadyFinalized));
        }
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
        let mut dropped_duplicate_audio = 0u64;

        let mut local_origin_ticks: Option<i64> = None;
        let mut first_video_checked = false;
        let mut max_video_pts_ticks: Option<i64> = None;
        let mut job_byte_start: Option<u64> = None;
        let mut cluster_count = 0u64;
        let mut job_cues: Vec<ArchiveCuePoint> = Vec::new();
        let mut write_stats = WriteStats::default();

        self.file.seek(SeekFrom::Start(self.committed_bytes()))?;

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

                    // Determine job's local origin from the first video block (or first block
                    // for an audio-only stream) and verify independent keyframe start.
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
                            first_video_checked = true;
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

                            let final_pts = if route.track_config.track_type == TrackType::Audio {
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
                                    timestamp_scale_ns,
                                    self.config.audio_gap_tolerance_ns,
                                    at_cut,
                                    job.allow_gap_before,
                                ) {
                                    Ok(AudioDecision::Keep(ts)) => {
                                        comp.audio_at_cut
                                            .insert(route.remapped_track_number, false);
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
                            } else {
                                comp_pts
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
                                // Enforce closed-GOP independent start: no B-frame may present
                                // earlier than the job's leading keyframe.
                                if block.local_pts_ticks < local_origin {
                                    return Err(Box::new(ArchiveError::NotIndependentStart(
                                        format!(
                                            "video frame PTS {} precedes job keyframe PTS {} (open GOP)",
                                            block.local_pts_ticks, local_origin
                                        ),
                                    )));
                                }
                                max_video_pts_ticks = Some(
                                    max_video_pts_ticks.map_or(archive_pts, |m| m.max(archive_pts)),
                                );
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
                                    timestamp_scale_ns,
                                    self.config.audio_gap_tolerance_ns,
                                    at_cut,
                                    job.allow_gap_before,
                                ) {
                                    Ok(AudioDecision::Keep(ts)) => {
                                        audio_at_cut.insert(track.track_number, false);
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
                        for (cluster_bytes, cues) in encoded {
                            let cluster_pos = comp.file.stream_position()?;
                            if comp.job_byte_start.is_none() {
                                comp.job_byte_start = Some(cluster_pos);
                            }
                            let cluster_rel = cluster_pos
                                .checked_sub(comp.segment_data_offset)
                                .ok_or("companion cluster precedes Segment start")?;
                            comp.file.write_all(&cluster_bytes)?;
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
        if final_layout.primary_video().is_some() && !first_video_checked {
            return Err(Box::new(ArchiveError::NotIndependentStart(
                "job contained no video frames".into(),
            )));
        }
        let byte_start = job_byte_start.ok_or("job produced no committed clusters")?;
        let byte_end = self.file.stream_position()?;
        if byte_end <= byte_start || cluster_count == 0 {
            return Err("job wrote no cluster payload".into());
        }

        // Flush media bytes to stable storage BEFORE any journal commit.
        self.file.sync_all()?;

        let job_duration_ns = i128::from(job.source_span_us.end - job.source_span_us.start) * 1000;
        let next_committed_archive_ns = archive_origin_ns + job_duration_ns;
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

        // Flush companion files and build their commit records.
        let mut staged_companions = Vec::new();
        for mut comp in companion_states {
            if comp.cluster_count == 0 {
                // Drop guard truncates untouched companion back to previous_len.
                continue;
            }
            comp.file.sync_all()?;
            let comp_end = comp.file.stream_position()?;
            let comp_start_ticks = u64::try_from(
                round_div_i128(comp.archive_origin_ns, i128::from(timestamp_scale_ns)).max(0),
            )?;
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
                reserved_bytes: self.config.reserved_bytes,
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
            comp.disarm_rollback = true;
            staged_companions.push(StagedCompanion {
                path: comp.path.clone(),
                previous_len: comp.previous_len,
                stream_state: comp_state,
                job_record: comp_job,
                cues: std::mem::take(&mut comp.cues),
                dropped_duplicate_audio_packets: comp.dropped_duplicate_audio,
            });
        }

        Ok(StagedJob {
            stream_state,
            job_record,
            cues: job_cues,
            next_audio_state: work_audio,
            next_committed_archive_ns,
            dropped_duplicate_audio_packets: dropped_duplicate_audio,
            staged_companions,
            write_stats,
        })
    }

    /// Atomically commit a flushed `StagedJob` (and any companion commits) to the journal.
    pub fn commit_staged(
        &mut self,
        journal: &mut Journal,
        staged: StagedJob,
    ) -> Result<CommitOutcome> {
        let mut batch: Vec<(&ArchiveStreamState, &ArchiveJobRecord, &[ArchiveCuePoint])> =
            Vec::with_capacity(1 + staged.staged_companions.len());
        batch.push((&staged.stream_state, &staged.job_record, &staged.cues));
        for comp in &staged.staged_companions {
            batch.push((&comp.stream_state, &comp.job_record, &comp.cues));
        }
        if let Err(err) = journal.commit_archive_batch(&batch) {
            self.rollback_uncommitted();
            for comp in &staged.staged_companions {
                if let Ok(file) = OpenOptions::new().write(true).open(&comp.path) {
                    let _ = file.set_len(comp.previous_len);
                    let _ = file.sync_all();
                }
            }
            return Err(err);
        }

        let layout: TrackLayout = serde_json::from_str(&staged.stream_state.track_layout_json)?;
        self.state = Some(staged.stream_state);
        self.layout = Some(layout);
        self.audio_state = staged.next_audio_state;
        self.next_job_index = staged.job_record.job_index + 1;
        self.committed_archive_ns = staged.next_committed_archive_ns;
        self.stats.payload_bytes_written += staged.write_stats.payload_bytes_written;
        self.stats.header_bytes_written += staged.write_stats.header_bytes_written;
        self.stats.tail_bytes_written += staged.write_stats.tail_bytes_written;

        let companion_commits = staged
            .staged_companions
            .into_iter()
            .map(|c| CompanionCommit {
                stream: c.stream_state.stream,
                file_name: c.stream_state.file_name,
                job_index: c.job_record.job_index,
                byte_range: c.job_record.byte_start..c.job_record.byte_end,
                cluster_count: c.job_record.cluster_count,
                cues_recorded: c.cues.len(),
                dropped_duplicate_audio_packets: c.dropped_duplicate_audio_packets,
            })
            .collect();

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

    /// Discard a staged job and truncate uncommitted tail bytes back to the last checkpoint.
    pub fn abort_staged(&mut self, staged: StagedJob) -> Result<()> {
        self.rollback_uncommitted();
        for comp in &staged.staged_companions {
            if let Ok(file) = OpenOptions::new().write(true).open(&comp.path) {
                let _ = file.set_len(comp.previous_len);
                let _ = file.sync_all();
            }
        }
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
        let state = self
            .state
            .clone()
            .ok_or("cannot finalize an archive with no committed jobs")?;
        if state.finalized {
            return Err(Box::new(ArchiveError::AlreadyFinalized));
        }
        let cues = journal.archive_cues(&self.stream)?;
        let jobs = journal.archive_jobs(&self.stream)?;

        let tail_start = state.committed_bytes;
        self.file.seek(SeekFrom::Start(tail_start))?;

        let mut seek_entries: Vec<(u32, u64)> = Vec::new();
        let mut tail_bytes_written = 0u64;

        // 1. Append Cues at tail with fixed 8-byte CueClusterPosition (tagpatch compatible).
        let cues_rel = tail_start - state.segment_data_offset;
        let cues_elem = encode_cues(&cues)?;
        if !cues_elem.is_empty() {
            self.file.write_all(&cues_elem)?;
            tail_bytes_written += cues_elem.len() as u64;
            seek_entries.push((id::CUES, cues_rel));
        }

        // 2. Append Attachments at tail (before Tags so later tag edits remain strictly in-place).
        if !options.attachments.is_empty() {
            let att_pos = self.file.stream_position()? - state.segment_data_offset;
            let att_elem = encode_attachments(&options.attachments)?;
            self.file.write_all(&att_elem)?;
            tail_bytes_written += att_elem.len() as u64;
            seek_entries.push((id::ATTACHMENTS, att_pos));
        }

        // 3. Append global Tags at the very end of the Segment.
        if !options.tags.is_empty() {
            let tags_pos = self.file.stream_position()? - state.segment_data_offset;
            let tags_elem = encode_global_tags(&options.tags)?;
            self.file.write_all(&tags_elem)?;
            tail_bytes_written += tags_elem.len() as u64;
            seek_entries.push((id::TAGS, tags_pos));
        }

        let final_bytes = self.file.stream_position()?;
        self.file.sync_all()?;

        // Journal tail completion before touching front header bytes.
        journal.set_archive_header_journal(
            &ArchiveHeaderJournal {
                stream: self.stream.clone(),
                phase: ArchiveHeaderPhase::TailAppended,
                tail_offset: tail_start,
                final_bytes,
            },
            false,
        )?;

        // Compute duration in TimestampScale ticks from committed archive duration.
        let duration_ticks = if self.committed_archive_ns > 0 {
            self.committed_archive_ns as f64 / state.timestamp_scale_ns as f64
        } else {
            jobs.last().map_or(0.0, |j| j.archive_end_ticks as f64)
        };

        let segment_uid = deterministic_segment_uid(&self.stream, &state.tracks_ebml);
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

        // Journal header-patching phase before overwriting Segment size + front region.
        journal.set_archive_header_journal(
            &ArchiveHeaderJournal {
                stream: self.stream.clone(),
                phase: ArchiveHeaderPhase::HeaderPatching,
                tail_offset: tail_start,
                final_bytes,
            },
            false,
        )?;

        let segment_payload_len = final_bytes
            .checked_sub(state.segment_data_offset)
            .ok_or("invalid Segment payload length")?;
        let seg_header = segment_header_known(segment_payload_len)?;
        let seg_start = state
            .segment_data_offset
            .checked_sub(UNKNOWN_SEGMENT_HEADER.len() as u64)
            .ok_or("invalid Segment header start")?;

        self.file.seek(SeekFrom::Start(seg_start))?;
        self.file.write_all(&seg_header)?;
        self.file.write_all(&front_patch)?;
        self.file.sync_all()?;

        let header_bytes_written = seg_header.len() as u64 + front_patch.len() as u64;
        self.stats.header_bytes_written += header_bytes_written;
        self.stats.tail_bytes_written += tail_bytes_written;

        journal.set_archive_header_journal(
            &ArchiveHeaderJournal {
                stream: self.stream.clone(),
                phase: ArchiveHeaderPhase::Finalized,
                tail_offset: tail_start,
                final_bytes,
            },
            true,
        )?;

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

struct InitialHeaderInfo {
    segment_data_offset: u64,
    tracks_offset: u64,
    total_bytes: u64,
}

fn deterministic_segment_uid(stream: &str, tracks_ebml: &[u8]) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(b"ephemera-segment-uid-v1:");
    hasher.update(stream.as_bytes());
    hasher.update(tracks_ebml);
    let digest = hasher.finalize();
    let mut uid = [0u8; 16];
    uid.copy_from_slice(&digest[..16]);
    uid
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

    let info_elem = encode_info(timestamp_scale_ns, None, None, None)?;
    let info_rel = reserved_bytes
        .checked_sub(info_elem.len() as u64)
        .ok_or("reserved_bytes too small for preliminary Info")?;
    let seekhead_elem = encode_seekhead(&[(id::INFO, info_rel), (id::TRACKS, reserved_bytes)])?;
    let void_len = info_rel
        .checked_sub(seekhead_elem.len() as u64)
        .filter(|&v| v >= 2)
        .ok_or("reserved_bytes too small for preliminary SeekHead + Void + Info")?;
    let void_elem = void_element(void_len)?;

    file.write_all(&seekhead_elem)?;
    file.write_all(&void_elem)?;
    file.write_all(&info_elem)?;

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
    path: PathBuf,
    file: File,
    previous_len: u64,
    segment_data_offset: u64,
    tracks_offset: u64,
    origin_broadcast_us: i64,
    archive_origin_ns: i128,
    tracks_ebml: Vec<u8>,
    layout: TrackLayout,
    audio_state: BTreeMap<u64, AudioTrackContinuity>,
    audio_at_cut: HashMap<u64, bool>,
    next_job_index: u64,
    job_byte_start: Option<u64>,
    cluster_count: u64,
    cues: Vec<ArchiveCuePoint>,
    dropped_duplicate_audio: u64,
    disarm_rollback: bool,
}

impl Drop for CompanionStaging {
    fn drop(&mut self) {
        if !self.disarm_rollback {
            let _ = self.file.set_len(self.previous_len);
            let _ = self.file.sync_all();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_companions(
    journal: &Journal,
    raw_ebml: &[u8],
    timestamp_scale_ns: u64,
    reserved_bytes: u64,
    job: &JobSpec,
    extra_tracks: &[TrackConfig],
    routes: &mut HashMap<u64, CompanionTarget>,
    companions: &mut Vec<CompanionStaging>,
) -> Result<()> {
    for track in extra_tracks {
        let stream = track.companion_key();
        let file_name = format!("{stream}.mkv");
        let path = journal.directory().join(&file_name);
        let comp_tracks_ebml = build_companion_tracks_body(std::slice::from_ref(track))?;
        let comp_layout = parse_tracks(&comp_tracks_ebml)?;
        let existing = journal.archive_stream(&stream)?;

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;

        let staging = match existing {
            Some(state) => {
                if state.finalized {
                    return Err(Box::new(ArchiveError::AlreadyFinalized));
                }
                let locked: TrackLayout = serde_json::from_str(&state.track_layout_json)?;
                if compare_tracks(&locked, &comp_layout) != TrackMatch::Exact {
                    return Err(Box::new(ArchiveError::IncompatibleTracks(format!(
                        "late track {} incompatible with existing companion stream {stream}",
                        track.track_number
                    ))));
                }
                if file.metadata()?.len() > state.committed_bytes {
                    file.set_len(state.committed_bytes)?;
                    file.sync_all()?;
                }
                file.seek(SeekFrom::Start(state.committed_bytes))?;
                let audio_state: BTreeMap<u64, AudioTrackContinuity> =
                    serde_json::from_str(&state.audio_state_json)?;
                let audio_at_cut = audio_state.keys().map(|&k| (k, true)).collect();
                let jobs = journal.archive_jobs(&stream)?;
                let next_job_index = jobs.last().map_or(0, |j| j.job_index + 1);
                let archive_origin_ns: i128 = jobs
                    .iter()
                    .map(|j| i128::from(j.source_end_us - j.source_start_us) * 1000)
                    .sum();
                CompanionStaging {
                    stream,
                    file_name,
                    path,
                    file,
                    previous_len: state.committed_bytes,
                    segment_data_offset: state.segment_data_offset,
                    tracks_offset: state.tracks_offset,
                    origin_broadcast_us: state.origin_broadcast_us,
                    archive_origin_ns,
                    tracks_ebml: state.tracks_ebml,
                    layout: locked,
                    audio_state,
                    audio_at_cut,
                    next_job_index,
                    job_byte_start: None,
                    cluster_count: 0,
                    cues: Vec::new(),
                    dropped_duplicate_audio: 0,
                    disarm_rollback: false,
                }
            }
            None => {
                if file.metadata()?.len() > 0 {
                    file.set_len(0)?;
                    file.sync_all()?;
                }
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
                    path,
                    file,
                    previous_len: 0,
                    segment_data_offset: init.segment_data_offset,
                    tracks_offset: init.tracks_offset,
                    origin_broadcast_us: job.source_span_us.start,
                    archive_origin_ns: 0,
                    tracks_ebml: comp_tracks_ebml,
                    layout: comp_layout,
                    audio_state,
                    audio_at_cut,
                    next_job_index: 0,
                    job_byte_start: None,
                    cluster_count: 0,
                    cues: Vec::new(),
                    dropped_duplicate_audio: 0,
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
