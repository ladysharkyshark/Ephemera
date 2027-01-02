//! Cluster parsing, timestamp rebasing, decode-order & independent-start checks,
//! and sample-accurate audio continuity tracking across cuts.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::ebml::{
    self, element_bytes, id, parse_vint_slice, push_vint, read_sint, read_uint, scan_slice,
    uint_element,
};
use super::tracks::{TrackConfig, TrackType};
use crate::recording::Result;

#[derive(Clone, Debug)]
pub struct ParsedBlock {
    pub track_number: u64,
    pub local_pts_ticks: i64,
    pub flags: u8,
    pub is_keyframe: bool,
    pub is_block_group: bool,
    pub block_duration: Option<u64>,
    pub discard_padding_ns: Option<i64>,
    /// Other BlockGroup children (such as ReferenceBlock) preserved verbatim.
    pub extra_group_children: Vec<Vec<u8>>,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct RebasedBlock {
    pub track_number: u64,
    pub archive_pts_ticks: i64,
    pub flags: u8,
    pub is_keyframe: bool,
    pub is_block_group: bool,
    pub block_duration: Option<u64>,
    pub discard_padding_ns: Option<i64>,
    pub extra_group_children: Vec<Vec<u8>>,
    pub payload: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedCue {
    pub cue_ticks: u64,
    pub track_number: u64,
    pub relative_position: u64,
}

fn parse_block_header(body: &[u8]) -> Result<(u64, i16, u8, &[u8])> {
    let (track_number, vint_len) = parse_vint_slice(body)?;
    if track_number == 0 {
        return Err("Matroska block has zero TrackNumber".into());
    }
    if body.len() < vint_len + 3 {
        return Err("truncated Matroska block header".into());
    }
    let rel_ts = i16::from_be_bytes([body[vint_len], body[vint_len + 1]]);
    let flags = body[vint_len + 2];
    Ok((track_number, rel_ts, flags, &body[vint_len + 3..]))
}

pub fn parse_cluster(cluster_body: &[u8]) -> Result<(u64, Vec<ParsedBlock>)> {
    let mut cluster_ts: Option<u64> = None;
    let mut blocks = Vec::new();
    for elem in scan_slice(cluster_body)? {
        let body = elem.body(cluster_body);
        match elem.id {
            id::TIMESTAMP => {
                cluster_ts = Some(read_uint(body)?);
            }
            id::SIMPLE_BLOCK => {
                let base_ts = cluster_ts.ok_or("SimpleBlock appeared before Cluster Timestamp")?;
                let (track_number, rel_ts, flags, payload) = parse_block_header(body)?;
                let local_pts_ticks = i64::try_from(base_ts)?
                    .checked_add(i64::from(rel_ts))
                    .ok_or("block timestamp overflow")?;
                blocks.push(ParsedBlock {
                    track_number,
                    local_pts_ticks,
                    flags,
                    is_keyframe: (flags & 0x80) != 0,
                    is_block_group: false,
                    block_duration: None,
                    discard_padding_ns: None,
                    extra_group_children: Vec::new(),
                    payload: payload.to_vec(),
                });
            }
            id::BLOCK_GROUP => {
                let base_ts = cluster_ts.ok_or("BlockGroup appeared before Cluster Timestamp")?;
                let mut parsed_header = None;
                let mut block_duration = None;
                let mut discard_padding_ns = None;
                let mut has_reference = false;
                let mut extra_group_children = Vec::new();

                for child in scan_slice(body)? {
                    let cbody = child.body(body);
                    match child.id {
                        id::BLOCK => {
                            let (track_number, rel_ts, flags, payload) = parse_block_header(cbody)?;
                            parsed_header = Some((track_number, rel_ts, flags, payload.to_vec()));
                        }
                        id::BLOCK_DURATION => {
                            block_duration = Some(read_uint(cbody)?);
                        }
                        id::DISCARD_PADDING => {
                            discard_padding_ns = Some(read_sint(cbody)?);
                        }
                        id::REFERENCE_BLOCK => {
                            has_reference = true;
                            extra_group_children.push(child.whole(body).to_vec());
                        }
                        id::CRC32 | id::VOID => {}
                        _ => {
                            extra_group_children.push(child.whole(body).to_vec());
                        }
                    }
                }
                let (track_number, rel_ts, flags, payload) =
                    parsed_header.ok_or("BlockGroup missing Block element")?;
                let local_pts_ticks = i64::try_from(base_ts)?
                    .checked_add(i64::from(rel_ts))
                    .ok_or("block timestamp overflow")?;
                blocks.push(ParsedBlock {
                    track_number,
                    local_pts_ticks,
                    flags,
                    is_keyframe: !has_reference,
                    is_block_group: true,
                    block_duration,
                    discard_padding_ns,
                    extra_group_children,
                    payload,
                });
            }
            id::POSITION | id::PREV_SIZE | id::VOID | id::CRC32 => {}
            _ => {}
        }
    }
    let ts = cluster_ts.ok_or("Cluster missing Timestamp element")?;
    Ok((ts, blocks))
}

fn encode_sint_element(eid: u32, value: i64) -> Result<Vec<u8>> {
    let raw = value.to_be_bytes();
    let mut start = 0usize;
    while start < 7 {
        let sign_ext = if (raw[start + 1] & 0x80) != 0 {
            0xFF
        } else {
            0x00
        };
        if raw[start] == sign_ext {
            start += 1;
        } else {
            break;
        }
    }
    element_bytes(eid, &raw[start..])
}

/// Encode rebased blocks into one or more finite-size Matroska Clusters,
/// splitting automatically if the block timestamps would exceed signed `i16`.
/// Returns `(cluster_bytes, cues)` for each emitted Cluster.
pub fn encode_clusters(
    blocks: &[RebasedBlock],
    cue_track: Option<u64>,
    cue_every_first_audio: bool,
) -> Result<Vec<(Vec<u8>, Vec<EncodedCue>)>> {
    if blocks.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut slice_start = 0usize;
    while slice_start < blocks.len() {
        let mut min_ts = blocks[slice_start].archive_pts_ticks;
        let mut max_ts = min_ts;
        let mut slice_end = slice_start + 1;
        while slice_end < blocks.len() {
            let candidate = blocks[slice_end].archive_pts_ticks;
            let next_min = min_ts.min(candidate);
            let next_max = max_ts.max(candidate);
            let next_cluster_ts = next_min.max(0);
            let fits_low = next_min - next_cluster_ts >= i64::from(i16::MIN);
            let fits_high = next_max - next_cluster_ts <= i64::from(i16::MAX);
            if !fits_low || !fits_high {
                break;
            }
            min_ts = next_min;
            max_ts = next_max;
            slice_end += 1;
        }

        let chunk = &blocks[slice_start..slice_end];
        let cluster_ts = u64::try_from(min_ts.max(0))?;
        let mut body = uint_element(id::TIMESTAMP, cluster_ts)?;
        let mut cues = Vec::new();

        for (idx, block) in chunk.iter().enumerate() {
            let rel_i64 = block.archive_pts_ticks - i64::try_from(cluster_ts)?;
            let rel_i16 = i16::try_from(rel_i64)
                .map_err(|_| "block relative timestamp exceeds Matroska i16 range")?;
            let relative_position = body.len() as u64;

            let mut block_bytes = Vec::with_capacity(block.payload.len() + 8);
            push_vint(&mut block_bytes, block.track_number)?;
            block_bytes.extend_from_slice(&rel_i16.to_be_bytes());
            block_bytes.push(block.flags);
            block_bytes.extend_from_slice(&block.payload);

            if block.is_block_group {
                let mut group_body = element_bytes(id::BLOCK, &block_bytes)?;
                if let Some(dur) = block.block_duration {
                    group_body.extend(uint_element(id::BLOCK_DURATION, dur)?);
                }
                if let Some(discard) = block.discard_padding_ns {
                    group_body.extend(encode_sint_element(id::DISCARD_PADDING, discard)?);
                }
                for extra in &block.extra_group_children {
                    group_body.extend_from_slice(extra);
                }
                body.extend(element_bytes(id::BLOCK_GROUP, &group_body)?);
            } else {
                body.extend(element_bytes(id::SIMPLE_BLOCK, &block_bytes)?);
            }

            let is_cue = if let Some(target_track) = cue_track {
                block.track_number == target_track
                    && block.is_keyframe
                    && block.archive_pts_ticks >= 0
            } else {
                cue_every_first_audio && idx == 0 && block.archive_pts_ticks >= 0
            };
            if is_cue {
                cues.push(EncodedCue {
                    cue_ticks: u64::try_from(block.archive_pts_ticks)?,
                    track_number: block.track_number,
                    relative_position,
                });
            }
        }

        let cluster_elem = element_bytes(id::CLUSTER, &body)?;
        out.push((cluster_elem, cues));
        slice_start = slice_end;
    }
    Ok(out)
}

/// Exact Opus packet sample count at 48 kHz per RFC 6716 Section 3.1.
fn opus_packet_samples(payload: &[u8]) -> Option<u64> {
    let toc = *payload.first()?;
    let config = toc >> 3;
    let frame_samples: u64 = match config {
        0..=11 => match config % 4 {
            0 => 480,
            1 => 960,
            2 => 1920,
            _ => 2880,
        },
        12..=15 => match config % 2 {
            0 => 480,
            _ => 960,
        },
        _ => match config % 4 {
            0 => 120,
            1 => 240,
            2 => 480,
            _ => 960,
        },
    };
    let frame_count: u64 = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(*payload.get(1)? & 0x3F),
    };
    (frame_count > 0).then_some(frame_samples * frame_count)
}

fn laced_frame_count(flags: u8, payload: &[u8]) -> u64 {
    match (flags >> 1) & 3 {
        0 => 1,
        _ => payload.first().map_or(1, |&b| u64::from(b) + 1),
    }
}

/// Estimate decoded audio samples covered by one block (after `DiscardPadding`).
pub fn estimate_audio_samples(
    track: &TrackConfig,
    block: &ParsedBlock,
    timestamp_scale_ns: u64,
) -> Option<u64> {
    if track.track_type != TrackType::Audio {
        return None;
    }
    let sample_rate = u64::from(track.audio.as_ref()?.effective_sample_rate());
    if sample_rate == 0 {
        return None;
    }
    let raw_samples = if track.codec_id == "A_OPUS" {
        let frames = laced_frame_count(block.flags, &block.payload);
        if frames == 1 {
            opus_packet_samples(&block.payload)
        } else {
            track.default_duration_ns.map(|d| {
                (((u128::from(d) * u128::from(sample_rate)) + 500_000_000) / 1_000_000_000) as u64
                    * frames
            })
        }
    } else if track.codec_id.starts_with("A_AAC") {
        let frames = laced_frame_count(block.flags, &block.payload);
        let per_frame = if let Some(dur_ns) = track.default_duration_ns {
            (((u128::from(dur_ns) * u128::from(sample_rate)) + 500_000_000) / 1_000_000_000) as u64
        } else if track
            .audio
            .as_ref()
            .and_then(|a| a.output_sampling_frequency())
            .is_some_and(|out_sr| {
                let base_sr = track.audio.as_ref().unwrap().sampling_frequency();
                (out_sr - 2.0 * base_sr).abs() < 1.0
            })
        {
            2048
        } else {
            1024
        };
        Some(per_frame * frames)
    } else if matches!(
        track.codec_id.as_str(),
        "A_PCM/INT/LIT" | "A_PCM/INT/BIG" | "A_PCM/FLOAT/IEEE"
    ) {
        let lacing = (block.flags >> 1) & 3;
        if lacing == 0
            && let Some(audio) = track.audio.as_ref()
            && let Some(bit_depth) = audio.bit_depth
            && bit_depth > 0
            && bit_depth.is_multiple_of(8)
            && (track.codec_id != "A_PCM/FLOAT/IEEE" || matches!(bit_depth, 32 | 64))
            && audio.channels > 0
        {
            let bytes_per_sample_frame =
                usize::try_from(audio.channels.checked_mul(bit_depth / 8)?).ok()?;
            if bytes_per_sample_frame > 0
                && !block.payload.is_empty()
                && block.payload.len().is_multiple_of(bytes_per_sample_frame)
            {
                Some((block.payload.len() / bytes_per_sample_frame) as u64)
            } else {
                None
            }
        } else {
            None
        }
    } else if let Some(block_dur) = block.block_duration {
        let dur_ns = u128::from(block_dur) * u128::from(timestamp_scale_ns);
        Some(((dur_ns * u128::from(sample_rate) + 500_000_000) / 1_000_000_000) as u64)
    } else {
        track.default_duration_ns.map(|d| {
            (((u128::from(d) * u128::from(sample_rate)) + 500_000_000) / 1_000_000_000) as u64
        })
    }?;

    if let Some(discard_ns) = block.discard_padding_ns
        && discard_ns > 0
    {
        let discard_samples = ((u128::from(discard_ns as u64) * u128::from(sample_rate)
            + 500_000_000)
            / 1_000_000_000) as u64;
        return Some(raw_samples.saturating_sub(discard_samples));
    }
    Some(raw_samples)
}

pub fn round_div_i128(num: i128, den: i128) -> i64 {
    debug_assert!(den > 0);
    if num >= 0 {
        ((num + den / 2) / den) as i64
    } else {
        ((num - den / 2) / den) as i64
    }
}

fn samples_to_ns(samples: u64, sample_rate: u32) -> i64 {
    round_div_i128(i128::from(samples) * 1_000_000_000, i128::from(sample_rate))
}

/// Persisted per-audio-track continuity cursor across jobs and restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrackContinuity {
    pub track_number: u64,
    pub codec_id: String,
    pub sample_rate: u32,
    pub codec_delay_ns: u64,
    pub default_duration_ns: Option<u64>,
    pub base_pts_ns: Option<i64>,
    pub samples_committed: u64,
    pub last_pts_ticks: Option<i64>,
    pub expected_next_ns: Option<i64>,
    pub packets_committed: u64,
    pub last_packet_hash: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioDecision {
    /// Keep the block at the returned normalized archive timestamp (in ticks).
    Keep(i64),
    /// Overlapping duplicate packet at a cut boundary — drop to avoid duplicate audio samples.
    DropDuplicate,
}

impl AudioTrackContinuity {
    pub fn new(track: &TrackConfig) -> Self {
        let sample_rate = track
            .audio
            .as_ref()
            .map_or(48_000, |a| a.effective_sample_rate());
        Self {
            track_number: track.track_number,
            codec_id: track.codec_id.clone(),
            sample_rate,
            codec_delay_ns: track.codec_delay_ns,
            default_duration_ns: track.default_duration_ns,
            base_pts_ns: None,
            samples_committed: 0,
            last_pts_ticks: None,
            expected_next_ns: None,
            packets_committed: 0,
            last_packet_hash: None,
        }
    }

    /// Validate and advance audio continuity for one incoming block.
    ///
    /// - On job boundaries (`at_cut == true`), drops overlapping duplicate packets
    ///   that are already covered by committed audio, rejects partial overlaps,
    ///   and rejects missing-sample gaps unless `allow_gap` is set.
    /// - Within a job (`at_cut == false`), enforces monotonic non-decreasing timestamps.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_block(
        &mut self,
        track: &TrackConfig,
        block: &ParsedBlock,
        archive_pts_ticks: i64,
        job_origin_ns: i64,
        timestamp_scale_ns: u64,
        tolerance_ns: i64,
        at_cut: bool,
        allow_gap: bool,
    ) -> Result<AudioDecision> {
        let scale = i64::try_from(timestamp_scale_ns)?;
        let delay_i64 = i64::try_from(self.codec_delay_ns)?;
        let block_ns = archive_pts_ticks
            .checked_mul(scale)
            .ok_or("audio timestamp overflow")?;
        let presented_start_ns = block_ns
            .checked_sub(delay_i64)
            .ok_or("audio presentation timestamp overflow")?;
        let frame_samples =
            estimate_audio_samples(track, block, timestamp_scale_ns).ok_or_else(|| {
                format!(
                    "audio track {} has unknown packet duration",
                    self.track_number
                )
            })?;
        let frame_dur_ns = samples_to_ns(frame_samples, self.sample_rate);
        let digest: [u8; 32] = Sha256::digest(&block.payload).into();

        // A broadcast gap precedes the rebased job. Even when re-anchoring
        // an existing track, the first kept packet must cover this job in
        // Matroska presentation time (stored block timestamp minus CodecDelay).
        if self.packets_committed == 0 || (at_cut && allow_gap) {
            let max_lead_slack_ns = frame_dur_ns
                .checked_add(tolerance_ns.min(scale))
                .ok_or("audio lead tolerance overflow")?;
            let max_allowed_ns = job_origin_ns
                .checked_add(max_lead_slack_ns)
                .ok_or("audio start bound overflow")?;
            if presented_start_ns > max_allowed_ns {
                return Err(format!(
                    "audio track {} first packet starts too late ({} ms after job start {} ms)",
                    self.track_number,
                    (presented_start_ns - job_origin_ns) / 1_000_000,
                    job_origin_ns / 1_000_000
                )
                .into());
            }
        }

        // First audio packet ever written on this track: bound both leading
        // CodecDelay pre-roll and any missing leading audio after job start.
        if self.packets_committed == 0 {
            let min_allowed_ns = job_origin_ns - delay_i64 - scale;
            if block_ns < min_allowed_ns && !at_cut {
                return Err(format!(
                    "audio track {} starts before CodecDelay ({} ns < {} ns)",
                    self.track_number, block_ns, min_allowed_ns
                )
                .into());
            }
            let expected_delayed_start = job_origin_ns - delay_i64;
            let base_ns =
                if self.codec_delay_ns > 0 && (block_ns - expected_delayed_start).abs() <= scale {
                    expected_delayed_start
                } else {
                    block_ns
                };
            self.base_pts_ns = Some(base_ns);
            self.samples_committed = frame_samples;
            self.expected_next_ns = Some(base_ns + frame_dur_ns);
            self.last_pts_ticks = Some(archive_pts_ticks);
            self.packets_committed = 1;
            self.last_packet_hash = Some(digest);
            return Ok(AudioDecision::Keep(archive_pts_ticks));
        }

        let last_pts = self.last_pts_ticks.unwrap_or(i64::MIN);

        if at_cut && let Some(expected_ns) = self.expected_next_ns {
            // Exact duplicate of the last committed packet at the cut boundary.
            if archive_pts_ticks <= last_pts && self.last_packet_hash == Some(digest) {
                return Ok(AudioDecision::DropDuplicate);
            }
            // Incoming packet lies before the already-committed frontier.
            if block_ns < expected_ns - tolerance_ns {
                let packet_end_ns = block_ns.checked_add(frame_dur_ns);
                if packet_end_ns.is_some_and(|end| end <= expected_ns + tolerance_ns) {
                    return Ok(AudioDecision::DropDuplicate);
                }
                return Err(format!(
                    "audio track {} partially overlaps committed audio at cut \
                     (block={} ns, expected_next={} ns)",
                    self.track_number, block_ns, expected_ns
                )
                .into());
            }
            // Missing audio samples at cut boundary.
            if block_ns > expected_ns + tolerance_ns {
                if !allow_gap {
                    return Err(format!(
                        "audio track {} missing samples at cut boundary \
                         (expected {} ns, got {} ns, gap {} ms)",
                        self.track_number,
                        expected_ns,
                        block_ns,
                        (block_ns - expected_ns) / 1_000_000
                    )
                    .into());
                }
                let min_reanchor_ns = job_origin_ns
                    .saturating_sub(delay_i64)
                    .saturating_sub(frame_dur_ns)
                    .saturating_sub(tolerance_ns.max(scale));
                if presented_start_ns < min_reanchor_ns {
                    return Err(format!(
                        "audio track {} packet precedes rebased job start ({} ns < {} ns)",
                        self.track_number, presented_start_ns, min_reanchor_ns
                    )
                    .into());
                }
                // Explicit broadcast or companion dropout gap: re-anchor cleanly.
                let expected_delayed_start = job_origin_ns - delay_i64;
                let base_ns = if self.codec_delay_ns > 0
                    && (block_ns - expected_delayed_start).abs() <= scale
                {
                    expected_delayed_start
                } else {
                    block_ns
                };
                self.base_pts_ns = Some(base_ns);
                self.samples_committed = frame_samples;
                self.expected_next_ns = Some(base_ns + frame_dur_ns);
                self.last_pts_ticks = Some(archive_pts_ticks);
                self.packets_committed += 1;
                self.last_packet_hash = Some(digest);
                return Ok(AudioDecision::Keep(archive_pts_ticks));
            }

            // Continuous cut! Snap output PTS to exact sample-accumulated tick so
            // unaligned video cut rounding never introduces millisecond drift.
            let snapped_ticks = round_div_i128(i128::from(expected_ns), i128::from(scale));
            if let Some(base_ns) = self.base_pts_ns {
                self.samples_committed = self.samples_committed.saturating_add(frame_samples);
                self.expected_next_ns =
                    Some(base_ns + samples_to_ns(self.samples_committed, self.sample_rate));
            } else {
                self.expected_next_ns = Some(expected_ns + frame_dur_ns);
            }
            self.last_pts_ticks = Some(snapped_ticks);
            self.packets_committed += 1;
            self.last_packet_hash = Some(digest);
            return Ok(AudioDecision::Keep(snapped_ticks));
        }

        // Within-job monotonic and interior continuity check: never silently
        // hide missing or overlapping audio samples inside a job.
        if archive_pts_ticks < last_pts {
            return Err(format!(
                "non-monotonic audio timestamp on track {} ({} < {})",
                self.track_number, archive_pts_ticks, last_pts
            )
            .into());
        }

        let output_ticks = if let Some(expected_ns) = self.expected_next_ns {
            if block_ns > expected_ns + tolerance_ns {
                return Err(format!(
                    "audio track {} missing interior samples \
                     (expected {} ns, got {} ns, gap {} ms)",
                    self.track_number,
                    expected_ns,
                    block_ns,
                    (block_ns - expected_ns) / 1_000_000
                )
                .into());
            }
            if block_ns < expected_ns - tolerance_ns {
                return Err(format!(
                    "audio track {} overlapping interior samples \
                     (expected {} ns, got {} ns)",
                    self.track_number, expected_ns, block_ns
                )
                .into());
            }
            let snapped = round_div_i128(i128::from(expected_ns), i128::from(scale));
            if let Some(base_ns) = self.base_pts_ns {
                self.samples_committed = self.samples_committed.saturating_add(frame_samples);
                self.expected_next_ns =
                    Some(base_ns + samples_to_ns(self.samples_committed, self.sample_rate));
            } else {
                self.expected_next_ns = Some(expected_ns + frame_dur_ns);
            }
            snapped
        } else {
            return Err("missing previous audio packet duration".into());
        };

        self.last_pts_ticks = Some(output_ticks);
        self.packets_committed += 1;
        self.last_packet_hash = Some(digest);
        Ok(AudioDecision::Keep(output_ticks))
    }
}

/// Build the canonical `SeekHead` element with fixed 8-byte `SeekPosition`s
/// so later updates (and Lewdex `tagpatch`) never change SeekHead size for a
/// given set of indexed elements.
pub fn encode_seekhead(entries: &[(u32, u64)]) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    for &(eid, rel_pos) in entries {
        let mut seek = element_bytes(id::SEEK_ID, &ebml::id_bytes(eid))?;
        seek.extend(ebml::uint8_element(id::SEEK_POSITION, rel_pos));
        body.extend(element_bytes(id::SEEK, &seek)?);
    }
    element_bytes(id::SEEKHEAD, &body)
}

pub fn encode_info(
    timestamp_scale_ns: u64,
    duration_ticks: Option<f64>,
    title: Option<&str>,
    segment_uid: Option<[u8; 16]>,
) -> Result<Vec<u8>> {
    let mut body = uint_element(id::TIMESTAMP_SCALE, timestamp_scale_ns)?;
    if let Some(duration) = duration_ticks {
        body.extend(ebml::float64_element(id::DURATION, duration));
    }
    if let Some(title) = title {
        body.extend(element_bytes(id::TITLE, title.as_bytes())?);
    }
    body.extend(element_bytes(id::MUXING_APP, b"Ephemera")?);
    body.extend(element_bytes(id::WRITING_APP, b"ephemerad")?);
    if let Some(uid) = segment_uid {
        body.extend(element_bytes(id::SEGMENT_UID, &uid)?);
    }
    element_bytes(id::INFO, &body)
}
