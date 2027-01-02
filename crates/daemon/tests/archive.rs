use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use ephemerad::archive::ebml::{
    self, UNKNOWN_SEGMENT_HEADER, element_bytes, id, scan_mkv_file, uint_element, verify_mkv_file,
};
use ephemerad::archive::{
    ArchiveConfig, ArchiveError, ArchiveWriter, AttachmentSpec, FinalizeOptions, JobSpec,
    LateTrackPolicy,
};
use ephemerad::recording::{
    BroadcastId, Journal, Recording, Result, archive_snapshot, recording_usage,
};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

const START_UTC: i64 = 1_800_000_000_000_000;

fn test_recording() -> Recording {
    Recording {
        broadcast: BroadcastId {
            platform: "kick".into(),
            id: "archive-test-1".into(),
        },
        platform_start_utc_us: START_UTC,
        capture_start_utc_us: START_UTC,
    }
}

/// Generate a continuous 48 kHz AAC ADTS stream and return `(adts_bytes, packet_boundaries)`.
/// `packet_boundaries[k]..packet_boundaries[k+1]` is packet `k` (1024 samples).
fn make_aac_adts(freq_hz: u32, channels: u32, duration_sec: u32) -> Result<(Vec<u8>, Vec<usize>)> {
    let layout = if channels == 2 {
        format!("sine=f={freq_hz}:r=48000:d={duration_sec},pan=stereo|c0=c0|c1=c0")
    } else {
        format!("sine=f={freq_hz}:r=48000:d={duration_sec}")
    };
    let out = Command::new("ffmpeg")
        .args([
            "-v", "error", "-f", "lavfi", "-i", &layout, "-c:a", "aac", "-f", "adts", "-",
        ])
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut slice = out.stdout.as_slice();
    let mut bounds = vec![0usize];
    while !slice.is_empty() {
        assert_eq!(slice[0], 0xFF);
        assert_eq!(slice[1] & 0xF0, 0xF0);
        let size =
            ((slice[3] as usize & 3) << 11) | ((slice[4] as usize) << 3) | (slice[5] as usize >> 5);
        slice = &slice[size..];
        bounds.push(out.stdout.len() - slice.len());
    }
    Ok((out.stdout, bounds))
}

/// Wrap a slice of ADTS packets into an M4A (with AudioSpecificConfig) so
/// FFmpeg emits `CodecPrivate` before the streaming MKV header.
fn wrap_adts_to_m4a(adts_slice: &[u8], out_path: &Path) -> Result<()> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "aac",
            "-i",
            "pipe:0",
            "-c:a",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
            out_path.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(adts_slice)?;
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn decode_pcm(input: &Path, audio_stream: usize) -> Result<Vec<u8>> {
    let out = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-xerror",
            "-i",
            input.to_str().unwrap(),
            "-map",
            &format!("0:a:{audio_stream}"),
            "-f",
            "s16le",
            "-",
        ])
        .output()?;
    assert!(
        out.status.success(),
        "PCM decode failed for {}: {}",
        input.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn probe_pts(input: &Path, stream_spec: &str, entry: &str) -> Result<Vec<i64>> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            stream_spec,
            "-show_entries",
            entry,
            "-of",
            "csv=p=0",
            input.to_str().unwrap(),
        ])
        .output()?;
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut vals = Vec::new();
    for line in std::str::from_utf8(&out.stdout)?.lines() {
        if !line.trim().is_empty() {
            vals.push(line.trim().parse::<i64>()?);
        }
    }
    Ok(vals)
}

fn ffmpeg_svtav1_job_cmd(
    start_frame: usize,
    end_frame: usize,
    total_sec: u32,
    audio_inputs: &[(&Path, f64, Option<&str>)],
    extra_output_args: &[&str],
) -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        &format!(
            "testsrc2=s=160x96:r=25:d={total_sec},trim=start_frame={start_frame}:end_frame={end_frame},setpts=PTS-STARTPTS"
        ),
    ]);
    for (path, itsoffset, _) in audio_inputs {
        if *itsoffset != 0.0 {
            cmd.args(["-itsoffset", &format!("{itsoffset:.6}")]);
        }
        cmd.args(["-i", path.to_str().unwrap()]);
    }
    cmd.args(["-map", "0:v"]);
    for (i, (_, _, lang)) in audio_inputs.iter().enumerate() {
        cmd.args(["-map", &format!("{}:a:0", i + 1)]);
        if let Some(code) = lang {
            cmd.args([&format!("-metadata:s:a:{i}"), &format!("language={code}")]);
        }
    }
    cmd.args([
        "-c:a",
        "copy",
        "-c:v",
        "libsvtav1",
        "-preset",
        "12",
        "-svtav1-params",
        "lp=2",
        "-flags",
        "+global_header",
        "-g",
        "24",
    ]);
    cmd.args(extra_output_args);
    cmd.args([
        "-f",
        "matroska",
        "-avoid_negative_ts",
        "disabled",
        "-live",
        "1",
        "-write_crc32",
        "0",
        "-",
    ]);
    cmd
}

#[test]
fn unaligned_cuts_duplicate_audio_avoidance_and_pcm_continuity() -> Result<()> {
    let (adts, bounds) = make_aac_adts(621, 1, 6)?;
    // Skip priming packet 0; use 281 packets (281 * 1024 / 48000 = 5.994667 s).
    // Video is 3 jobs x 50 frames @ 25 fps = 2.000 s each (93.75 AAC packets per cut!).
    assert!(bounds.len() > 282);

    for inject_overlap_duplicate in [false, true] {
        let dir = tempdir()?;
        let rec_dir = dir.path().join("rec");
        let work_dir = dir.path().join("work");
        fs::create_dir_all(&work_dir)?;

        let ref_aac = work_dir.join("reference.aac");
        fs::write(&ref_aac, &adts[bounds[1]..bounds[282]])?;
        let ref_pcm = decode_pcm(&ref_aac, 0)?;
        assert_eq!(ref_pcm.len(), 281 * 1024 * 2);

        // Job 0: packets 0..94 (ends at 2.005333 s -> overhangs 2.000 s video cut by +5.333 ms)
        // Job 1: packets 94..188 (or 93..188 with straddling duplicate at -16 ms!)
        // Job 2: packets 188..281 (starts at +10.667 ms after 4.000 s video cut)
        let ranges: [(usize, usize, f64); 3] = [
            (0, 94, 0.0),
            if inject_overlap_duplicate {
                (93, 188, (93.0 * 1024.0 / 48000.0) - 2.0)
            } else {
                (94, 188, (94.0 * 1024.0 / 48000.0) - 2.0)
            },
            (188, 281, (188.0 * 1024.0 / 48000.0) - 4.0),
        ];

        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let mut job_payload_sum = 0u64;

        for (i, &(pkt_start, pkt_end, audio_offset_s)) in ranges.iter().enumerate() {
            let m4a = work_dir.join(format!("audio-{i}.m4a"));
            wrap_adts_to_m4a(&adts[bounds[1 + pkt_start]..bounds[1 + pkt_end]], &m4a)?;
            let mut cmd = ffmpeg_svtav1_job_cmd(
                i * 50,
                (i + 1) * 50,
                6,
                &[(&m4a, audio_offset_s, Some("eng"))],
                &[],
            );
            let spec = JobSpec {
                source_span_us: (i as i64 * 2_000_000)..((i as i64 + 1) * 2_000_000),
                source_fragments: vec![format!("video-{i}"), format!("audio-{i}")],
                allow_gap_before: false,
            };
            let outcome = writer.commit_job_from_command(&mut journal, &mut cmd, &spec)?;
            assert_eq!(outcome.job_index, i as u64);
            assert!(outcome.cluster_count >= 1);
            assert!(outcome.cues_recorded >= 1);
            job_payload_sum += outcome.stats.payload_bytes_written;
            if inject_overlap_duplicate && i == 1 {
                assert_eq!(outcome.dropped_duplicate_audio_packets, 1);
            } else {
                assert_eq!(outcome.dropped_duplicate_audio_packets, 0);
            }
        }

        // Capture cluster offsets BEFORE finalization to prove clusters never move.
        let pre_layout = scan_mkv_file(&mut File::open(writer.path())?)?;
        let pre_clusters: Vec<u64> = pre_layout
            .children
            .iter()
            .filter(|e| e.id == id::CLUSTER)
            .map(|e| e.start)
            .collect();
        assert!(!pre_clusters.is_empty());

        let pre_payload_written = writer.stats().payload_bytes_written;
        assert_eq!(pre_payload_written, job_payload_sum);

        let report = writer.finalize(
            &mut journal,
            &FinalizeOptions {
                title: Some("Unaligned Cut Test".into()),
                attachments: vec![AttachmentSpec {
                    name: "metadata.json".into(),
                    media_type: "application/json".into(),
                    description: Some("Broadcast metadata".into()),
                    data: br#"{"schema":1,"unaligned":true}"#.to_vec(),
                }],
                tags: vec![("TITLE".into(), "Unaligned Cut Test".into())],
            },
        )?;

        // Finalization wrote ONLY the fixed front header + tail metadata, zero payload copies!
        assert_eq!(writer.stats().payload_bytes_written, pre_payload_written);
        assert_eq!(report.header_bytes_written, 4096 + 12);
        assert!(report.tail_bytes_written > 0);
        assert!(report.cues_count >= 3);

        // Verify EBML structure, SeekHead, fixed 8-byte Cues, and invariant cluster offsets.
        let verified = verify_mkv_file(&mut File::open(writer.path())?)?;
        assert_eq!(verified.cluster_offsets, pre_clusters);
        assert!(verified.fixed_width_cue_positions);
        assert_eq!(verified.cue_count, report.cues_count);
        assert_eq!(verified.attachment_names, vec!["metadata.json"]);
        assert_eq!(verified.tag_count, 1);
        assert_eq!(verified.duration_ticks, Some(6000.0));

        // Verify journal records match committed file ranges and cues.
        let snap = archive_snapshot(&rec_dir, &test_recording().broadcast)?;
        assert_eq!(snap.streams.len(), 1);
        assert!(snap.streams[0].finalized);
        assert_eq!(snap.jobs.len(), 3);
        assert_eq!(snap.cues.len(), report.cues_count);
        assert_eq!(snap.jobs[0].source_fragments, vec!["video-0", "audio-0"]);

        // Verify exact continuous video PTS, exact AAC packet PTS, and byte-for-byte PCM match!
        let v_pts = probe_pts(writer.path(), "v:0", "frame=pts")?;
        assert_eq!(v_pts, (0..150).map(|i| i * 40).collect::<Vec<_>>());
        let a_pts = probe_pts(writer.path(), "a:0", "packet=pts")?;
        assert_eq!(
            a_pts,
            (0..281).map(|i| (i * 64 + 1) / 3).collect::<Vec<_>>()
        );
        let actual_pcm = decode_pcm(writer.path(), 0)?;
        assert_eq!(
            actual_pcm, ref_pcm,
            "decoded AAC PCM must match byte-for-byte"
        );

        // Verify cue-based random access seek and attachment extraction via FFmpeg.
        let dumped = work_dir.join("extracted.json");
        let seek_ok = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-xerror",
                "-dump_attachment:t:0",
                dumped.to_str().unwrap(),
                "-ss",
                "4.2",
                "-i",
                writer.path().to_str().unwrap(),
                "-map",
                "0:v",
                "-f",
                "null",
                "-",
            ])
            .status()?;
        assert!(seek_ok.success());
        assert_eq!(fs::read(&dumped)?, br#"{"schema":1,"unaligned":true}"#);
    }
    Ok(())
}

#[test]
fn copied_aac_and_opus_keep_the_padded_packet_at_the_video_cut() -> Result<()> {
    let dir = tempdir()?;
    for codec in ["libopus", "aac"] {
        let src = dir.path().join(format!("{codec}.mkv"));
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x96:r=25:d=1",
                "-f",
                "lavfi",
                "-i",
                "sine=f=550:r=48000:d=1",
                "-c:v",
                "libx264",
                "-c:a",
                codec,
            ])
            .arg(&src)
            .status()?;
        assert!(status.success());

        let mut journal = Journal::create(&dir.path().join(codec), test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-v", "error", "-i"])
            .arg(&src)
            .args(["-c:v", "libx264", "-c:a", "copy", "-f", "matroska", "-"]);
        writer.commit_job_from_command(
            &mut journal,
            &mut cmd,
            &JobSpec {
                source_span_us: 0..1_000_000,
                source_fragments: vec![codec.into()],
                allow_gap_before: false,
            },
        )?;
        assert!(
            writer
                .track_layout()
                .unwrap()
                .audio_tracks()
                .next()
                .unwrap()
                .codec_delay_ns
                > 0
        );
        writer.finalize(&mut journal, &FinalizeOptions::default())?;
        let reference = decode_pcm(&src, 0)?;
        assert_eq!(reference.len(), 48_000 * 2);
        assert!(
            decode_pcm(writer.path(), 0)? == reference,
            "{codec} audio changed at cut"
        );
    }
    Ok(())
}

#[test]
fn multiple_audio_tracks_and_opus_codec_delay_pcm_continuity() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    // Track 1: Continuous stereo 48 kHz AAC (135 packets = 2.88 s, 45 per 960 ms job)
    let (aac_adts, aac_bounds) = make_aac_adts(440, 2, 3)?;
    let ref_aac = work_dir.join("ref_aac.aac");
    fs::write(&ref_aac, &aac_adts[aac_bounds[1]..aac_bounds[136]])?;
    let ref_aac_pcm = decode_pcm(&ref_aac, 0)?;

    // Track 2: Continuous mono 48 kHz Opus with real CodecDelay (312 samples = 6.5 ms)
    // and SeekPreRoll (80 ms). 3 x 960 ms = 2.88 s = 144 x 20 ms packets.
    let ref_opus = work_dir.join("ref_opus.mkv");
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=f=660:r=48000:d=2.88",
            "-c:a",
            "libopus",
            "-f",
            "matroska",
            ref_opus.to_str().unwrap(),
        ])
        .status()?;
    assert!(status.success());

    // Extract the exact 144 Opus packet payloads & PTS from ref_opus.mkv so we can
    // split cleanly into 3 x 48-packet (960 ms) MKV audio fragments preserving CodecDelay!
    let mut ref_opus_stream =
        ebml::EbmlStreamReader::new(File::open(&ref_opus)?, 1 << 20, 16 << 20);
    let raw_ebml = ref_opus_stream.read_ebml_and_segment()?;
    let mut buf = Vec::new();
    let mut opus_tracks_raw = Vec::new();
    let mut opus_blocks = Vec::new();
    while let Some(elem) = ref_opus_stream.next_segment_child(&mut buf)? {
        match elem {
            ebml::SegmentElement::Tracks => opus_tracks_raw = buf.clone(),
            ebml::SegmentElement::Cluster => {
                let (_, blocks) = ephemerad::archive::cluster::parse_cluster(&buf)?;
                opus_blocks.extend(blocks);
            }
            _ => {}
        }
    }
    // Keep the first 144 full 20 ms packets (48 per 960 ms job) and write a clean reference
    // from those exact 144 packets so both reference and archive contain identical Opus packets.
    assert!(opus_blocks.len() >= 144);
    opus_blocks.truncate(144);
    let ref_opus_exact = work_dir.join("ref_opus_exact.mkv");
    write_single_track_mkv(
        &ref_opus_exact,
        &raw_ebml,
        &opus_tracks_raw,
        &opus_blocks,
        0,
    )?;
    let ref_opus_pcm = decode_pcm(&ref_opus_exact, 0)?;

    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;

    for job in 0..3 {
        let aac_m4a = work_dir.join(format!("aac-{job}.m4a"));
        wrap_adts_to_m4a(
            &aac_adts[aac_bounds[1 + 45 * job]..aac_bounds[46 + 45 * job]],
            &aac_m4a,
        )?;
        let opus_part = work_dir.join(format!("opus-{job}.mkv"));
        // Rebase each Opus slice's timestamps relative to this job's 960 ms start,
        // keeping the -6.5 ms CodecDelay offset on every job (or continuous offset)!
        let slice = &opus_blocks[job * 48..(job + 1) * 48];
        write_single_track_mkv(
            &opus_part,
            &raw_ebml,
            &opus_tracks_raw,
            slice,
            -(job as i64 * 960),
        )?;

        let mut cmd = ffmpeg_svtav1_job_cmd(
            job * 24,
            (job + 1) * 24,
            3,
            &[(&aac_m4a, 0.0, Some("eng")), (&opus_part, 0.0, Some("spa"))],
            &[],
        );
        let spec = JobSpec {
            source_span_us: (job as i64 * 960_000)..((job as i64 + 1) * 960_000),
            source_fragments: vec![format!("seg-{job}")],
            allow_gap_before: false,
        };
        let outcome = writer.commit_job_from_command(&mut journal, &mut cmd, &spec)?;
        assert_eq!(outcome.dropped_duplicate_audio_packets, 0);
    }

    // Verify TrackLayout captured both audio tracks and Opus CodecDelay + SeekPreRoll.
    let layout = writer.track_layout().unwrap();
    assert_eq!(layout.tracks.len(), 3);
    assert_eq!(layout.tracks[1].codec_id, "A_AAC");
    assert_eq!(layout.tracks[1].language.as_deref(), Some("eng"));
    assert_eq!(layout.tracks[1].audio.as_ref().unwrap().channels, 2);
    assert_eq!(layout.tracks[2].codec_id, "A_OPUS");
    assert_eq!(layout.tracks[2].language.as_deref(), Some("spa"));
    assert_eq!(layout.tracks[2].codec_delay_ns, 6_500_000);
    assert_eq!(layout.tracks[2].seek_pre_roll_ns, 80_000_000);

    writer.finalize(&mut journal, &FinalizeOptions::default())?;

    // Both copied audio tracks must decode byte-for-byte identically to their continuous references!
    assert_eq!(decode_pcm(writer.path(), 0)?, ref_aac_pcm);
    assert_eq!(decode_pcm(writer.path(), 1)?, ref_opus_pcm);
    let v_pts = probe_pts(writer.path(), "v:0", "frame=pts")?;
    assert_eq!(v_pts, (0..72).map(|i| i * 40).collect::<Vec<_>>());
    Ok(())
}

fn write_single_track_mkv(
    path: &Path,
    raw_ebml: &[u8],
    tracks_body: &[u8],
    blocks: &[ephemerad::archive::cluster::ParsedBlock],
    shift_ticks: i64,
) -> Result<()> {
    let mut file = File::create(path)?;
    file.write_all(raw_ebml)?;
    file.write_all(&UNKNOWN_SEGMENT_HEADER)?;
    let info = ephemerad::archive::cluster::encode_info(1_000_000, None, None, None)?;
    file.write_all(&info)?;
    file.write_all(&element_bytes(id::TRACKS, tracks_body)?)?;
    let rebased: Vec<ephemerad::archive::cluster::RebasedBlock> = blocks
        .iter()
        .map(|b| ephemerad::archive::cluster::RebasedBlock {
            track_number: b.track_number,
            archive_pts_ticks: b.local_pts_ticks + shift_ticks,
            flags: b.flags,
            is_keyframe: b.is_keyframe,
            is_block_group: b.is_block_group,
            block_duration: b.block_duration,
            discard_padding_ns: b.discard_padding_ns,
            extra_group_children: b.extra_group_children.clone(),
            payload: b.payload.clone(),
        })
        .collect();
    for (cluster_bytes, _) in ephemerad::archive::cluster::encode_clusters(&rebased, None, false)? {
        file.write_all(&cluster_bytes)?;
    }
    Ok(())
}

#[test]
fn bframes_preserve_decode_order_and_reject_non_independent_start() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;

    // 3 jobs of H.264 with B-frames (-bf 2) where decode order != presentation order.
    for job in 0..3 {
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!(
                "testsrc2=s=160x96:r=25:d=3,trim=start_frame={}:end_frame={},setpts=PTS-STARTPTS",
                job * 24,
                (job + 1) * 24
            ),
            "-map",
            "0:v",
            "-c:v",
            "libx264",
            "-bf",
            "2",
            "-g",
            "24",
            "-flags",
            "+global_header",
            "-f",
            "matroska",
            "-avoid_negative_ts",
            "disabled",
            "-live",
            "1",
            "-write_crc32",
            "0",
            "-",
        ]);
        let spec = JobSpec {
            source_span_us: (job as i64 * 960_000)..((job as i64 + 1) * 960_000),
            source_fragments: vec![format!("h264-{job}")],
            allow_gap_before: false,
        };
        writer.commit_job_from_command(&mut journal, &mut cmd, &spec)?;
    }

    // Now test rejecting a non-independent start (first video block lacks keyframe flag 0x80).
    let before_len = writer.committed_bytes();
    let tracks_body = journal.archive_stream("main")?.unwrap().tracks_ebml;
    let non_keyframe_stream = build_synthetic_mkv(&tracks_body, 0, &[(1, 0, 0x00), (1, 40, 0x00)])?;
    let err = writer
        .commit_job_from_reader(
            &mut journal,
            Cursor::new(non_keyframe_stream),
            &JobSpec {
                source_span_us: 2_880_000..3_840_000,
                source_fragments: vec!["bad-start".into()],
                allow_gap_before: false,
            },
        )
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::NotIndependentStart(_))
    ));
    assert_eq!(writer.committed_bytes(), before_len);
    assert_eq!(fs::metadata(writer.path())?.len(), before_len);

    // Also reject an open-GOP leading B-frame presenting before the job's keyframe.
    let open_gop_stream = build_synthetic_mkv(&tracks_body, 100, &[(1, 0, 0x80), (1, -40, 0x00)])?;
    let err = writer
        .commit_job_from_reader(
            &mut journal,
            Cursor::new(open_gop_stream),
            &JobSpec {
                source_span_us: 2_880_000..3_840_000,
                source_fragments: vec!["open-gop".into()],
                allow_gap_before: false,
            },
        )
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::NotIndependentStart(_))
    ));
    assert_eq!(fs::metadata(writer.path())?.len(), before_len);

    writer.finalize(&mut journal, &FinalizeOptions::default())?;
    let v_pts = probe_pts(writer.path(), "v:0", "frame=pts")?;
    assert_eq!(v_pts, (0..72).map(|i| i * 40).collect::<Vec<_>>());
    let decode = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-xerror",
            "-i",
            writer.path().to_str().unwrap(),
            "-f",
            "null",
            "-",
        ])
        .status()?;
    assert!(decode.success());
    Ok(())
}

fn build_synthetic_mkv(
    tracks_body: &[u8],
    cluster_ts: u64,
    blocks: &[(u64, i16, u8)],
) -> Result<Vec<u8>> {
    let ebml_body = element_bytes(id::DOC_TYPE, b"matroska")?;
    let mut out = element_bytes(id::EBML, &ebml_body)?;
    out.extend_from_slice(&UNKNOWN_SEGMENT_HEADER);
    out.extend(ephemerad::archive::cluster::encode_info(
        1_000_000, None, None, None,
    )?);
    out.extend(element_bytes(id::TRACKS, tracks_body)?);
    let mut cbody = uint_element(id::TIMESTAMP, cluster_ts)?;
    for &(track, rel, flags) in blocks {
        let mut b = Vec::new();
        ebml::push_vint(&mut b, track)?;
        b.extend_from_slice(&rel.to_be_bytes());
        b.push(flags);
        b.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        cbody.extend(element_bytes(id::SIMPLE_BLOCK, &b)?);
    }
    out.extend(element_bytes(id::CLUSTER, &cbody)?);
    Ok(out)
}

#[test]
fn timestamp_resets_and_non_contiguous_jobs() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let (adts, bounds) = make_aac_adts(523, 1, 3)?;
    let ref_aac = work_dir.join("ref.aac");
    fs::write(&ref_aac, &adts[bounds[1]..bounds[136]])?;
    let ref_pcm = decode_pcm(&ref_aac, 0)?;

    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;

    // Job 0: starts at 0. Job 1: huge forward offset (+123.456 s). Job 2: reset back to +5.0 s!
    let offsets = ["0", "123.456", "5.0"];
    for (job, offset) in offsets.iter().enumerate() {
        let m4a = work_dir.join(format!("a-{job}.m4a"));
        wrap_adts_to_m4a(&adts[bounds[1 + 45 * job]..bounds[46 + 45 * job]], &m4a)?;
        let extra = if *offset == "0" {
            vec![]
        } else {
            vec!["-output_ts_offset", *offset]
        };
        let mut cmd = ffmpeg_svtav1_job_cmd(
            job * 24,
            (job + 1) * 24,
            3,
            &[(&m4a, 0.0, Some("eng"))],
            &extra,
        );
        // Reject out-of-order / skipped-gap commit before committing the contiguous job.
        if job == 1 {
            let err = writer
                .commit_job_from_command(
                    &mut journal,
                    &mut ffmpeg_svtav1_job_cmd(24, 48, 3, &[(&m4a, 0.0, Some("eng"))], &extra),
                    &JobSpec {
                        source_span_us: 1_920_000..2_880_000,
                        source_fragments: vec!["skipped".into()],
                        allow_gap_before: false,
                    },
                )
                .unwrap_err();
            assert!(matches!(
                err.downcast_ref::<ArchiveError>(),
                Some(ArchiveError::NonContiguousJob(_))
            ));
        }
        writer.commit_job_from_command(
            &mut journal,
            &mut cmd,
            &JobSpec {
                source_span_us: (job as i64 * 960_000)..((job as i64 + 1) * 960_000),
                source_fragments: vec![format!("seg-{job}")],
                allow_gap_before: false,
            },
        )?;
    }

    writer.finalize(&mut journal, &FinalizeOptions::default())?;
    let v_pts = probe_pts(writer.path(), "v:0", "frame=pts")?;
    assert_eq!(v_pts, (0..72).map(|i| i * 40).collect::<Vec<_>>());
    assert_eq!(decode_pcm(writer.path(), 0)?, ref_pcm);
    Ok(())
}

#[test]
fn incompatible_track_changes_keep_archive_and_originals_safe() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let (adts_48_mono, b_mono) = make_aac_adts(440, 1, 2)?;
    let (adts_48_stereo, b_stereo) = make_aac_adts(440, 2, 2)?;

    let a0 = work_dir.join("a0.m4a");
    let a1_stereo = work_dir.join("a1_stereo.m4a");
    wrap_adts_to_m4a(&adts_48_mono[b_mono[1]..b_mono[46]], &a0)?;
    wrap_adts_to_m4a(&adts_48_stereo[b_stereo[1]..b_stereo[46]], &a1_stereo)?;

    // Place a source original inside the recording directory and verify it is never touched.
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let original_path = rec_dir.join("source/video-960000.ts");
    fs::write(&original_path, b"precious-original-bytes")?;

    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    let mut cmd0 = ffmpeg_svtav1_job_cmd(0, 24, 2, &[(&a0, 0.0, Some("eng"))], &[]);
    writer.commit_job_from_command(
        &mut journal,
        &mut cmd0,
        &JobSpec {
            source_span_us: 0..960_000,
            source_fragments: vec!["video-0".into()],
            allow_gap_before: false,
        },
    )?;

    let safe_bytes = fs::read(writer.path())?;
    let safe_hash: [u8; 32] = Sha256::digest(&safe_bytes).into();
    let spec1 = JobSpec {
        source_span_us: 960_000..1_920_000,
        source_fragments: vec!["video-960000".into()],
        allow_gap_before: false,
    };

    // 1. Resolution change (320x180 instead of 160x96).
    let mut res_change = Command::new("ffmpeg");
    res_change.args([
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=320x180:r=25:d=0.96",
        "-i",
        a0.to_str().unwrap(),
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-c:a",
        "copy",
        "-metadata:s:a:0",
        "language=eng",
        "-c:v",
        "libsvtav1",
        "-preset",
        "12",
        "-svtav1-params",
        "lp=2",
        "-flags",
        "+global_header",
        "-g",
        "24",
        "-f",
        "matroska",
        "-live",
        "1",
        "-write_crc32",
        "0",
        "-",
    ]);

    // 2. Codec change (H.264 instead of AV1).
    let mut codec_change = Command::new("ffmpeg");
    codec_change.args([
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=160x96:r=25:d=0.96",
        "-i",
        a0.to_str().unwrap(),
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-c:a",
        "copy",
        "-metadata:s:a:0",
        "language=eng",
        "-c:v",
        "libx264",
        "-flags",
        "+global_header",
        "-g",
        "24",
        "-f",
        "matroska",
        "-live",
        "1",
        "-write_crc32",
        "0",
        "-",
    ]);

    // 3. Audio channel count change (stereo instead of mono).
    let mut chan_change = ffmpeg_svtav1_job_cmd(24, 48, 2, &[(&a1_stereo, 0.0, Some("eng"))], &[]);

    // 4. Audio sample rate change (44.1 kHz instead of 48 kHz).
    let mut sr_change = Command::new("ffmpeg");
    sr_change.args([
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=160x96:r=25:d=0.96",
        "-f",
        "lavfi",
        "-i",
        "sine=f=440:r=44100:d=0.96",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-c:a",
        "aac",
        "-metadata:s:a:0",
        "language=eng",
        "-c:v",
        "libsvtav1",
        "-preset",
        "12",
        "-svtav1-params",
        "lp=2",
        "-flags",
        "+global_header",
        "-g",
        "24",
        "-f",
        "matroska",
        "-live",
        "1",
        "-write_crc32",
        "0",
        "-",
    ]);

    // 5. Missing audio track (video-only).
    let mut missing_track = ffmpeg_svtav1_job_cmd(24, 48, 2, &[], &[]);

    for (label, cmd) in [
        ("resolution", &mut res_change),
        ("codec", &mut codec_change),
        ("channels", &mut chan_change),
        ("sample_rate", &mut sr_change),
        ("missing_track", &mut missing_track),
    ] {
        let err = writer
            .commit_job_from_command(&mut journal, cmd, &spec1)
            .expect_err(&format!("{label} change must be rejected"));
        assert!(
            matches!(
                err.downcast_ref::<ArchiveError>(),
                Some(ArchiveError::IncompatibleTracks(_))
            ),
            "{label}: unexpected error {err}"
        );
        // Main archive bytes, journal, and original source file remain 100% untouched!
        assert_eq!(
            Sha256::digest(fs::read(writer.path())?).as_slice(),
            &safe_hash
        );
        assert_eq!(journal.archive_jobs("main")?.len(), 1);
        assert_eq!(fs::read(&original_path)?, b"precious-original-bytes");
    }

    // 6 & 7. Mutated CodecPrivate and mutated CodecDelay on otherwise identical tracks.
    let tracks_body = journal.archive_stream("main")?.unwrap().tracks_ebml;
    let mutated_private = mutate_track_field(&tracks_body, 2, id::CODEC_PRIVATE, &[0x12, 0x10])?;
    let mutated_delay =
        mutate_track_field(&tracks_body, 2, id::CODEC_DELAY, &[0x00, 0x98, 0x96, 0x80])?;
    for (label, bad_tracks) in [
        ("codec_private", mutated_private),
        ("codec_delay", mutated_delay),
    ] {
        let bad_stream = build_synthetic_mkv(&bad_tracks, 0, &[(1, 0, 0x80)])?;
        let err = writer
            .commit_job_from_reader(&mut journal, Cursor::new(bad_stream), &spec1)
            .expect_err(&format!("{label} mutation must be rejected"));
        assert!(
            matches!(
                err.downcast_ref::<ArchiveError>(),
                Some(ArchiveError::IncompatibleTracks(_))
            ),
            "{label}: unexpected error {err}"
        );
        assert_eq!(
            Sha256::digest(fs::read(writer.path())?).as_slice(),
            &safe_hash
        );
        assert_eq!(fs::read(&original_path)?, b"precious-original-bytes");
    }
    Ok(())
}

fn mutate_track_field(
    tracks_body: &[u8],
    target_track: u64,
    field_id: u32,
    new_val: &[u8],
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for entry in ebml::scan_slice(tracks_body)? {
        if entry.id != id::TRACK_ENTRY {
            out.extend_from_slice(entry.whole(tracks_body));
            continue;
        }
        let body = entry.body(tracks_body);
        let mut is_target = false;
        for field in ebml::scan_slice(body)? {
            if field.id == id::TRACK_NUMBER && ebml::read_uint(field.body(body))? == target_track {
                is_target = true;
            }
        }
        if !is_target {
            out.extend_from_slice(entry.whole(tracks_body));
            continue;
        }
        let mut rebuilt = Vec::new();
        let mut replaced = false;
        for field in ebml::scan_slice(body)? {
            if field.id == field_id {
                rebuilt.extend(element_bytes(field_id, new_val)?);
                replaced = true;
            } else {
                rebuilt.extend_from_slice(field.whole(body));
            }
        }
        if !replaced {
            rebuilt.extend(element_bytes(field_id, new_val)?);
        }
        out.extend(element_bytes(id::TRACK_ENTRY, &rebuilt)?);
    }
    Ok(out)
}

#[test]
fn late_tracks_reject_or_isolate_into_companion_mkv() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let (eng_adts, eng_b) = make_aac_adts(440, 1, 4)?;
    let (spa_adts, spa_b) = make_aac_adts(770, 1, 2)?;

    let ref_eng = work_dir.join("ref_eng.aac");
    fs::write(&ref_eng, &eng_adts[eng_b[1]..eng_b[181]])?;
    let ref_eng_pcm = decode_pcm(&ref_eng, 0)?;

    let ref_spa = work_dir.join("ref_spa.aac");
    fs::write(&ref_spa, &spa_adts[spa_b[1]..spa_b[91]])?;
    let ref_spa_pcm = decode_pcm(&ref_spa, 0)?;

    let mut journal = Journal::create(&rec_dir, test_recording())?;

    // Jobs 0 and 1 have [Video, eng].
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    for job in 0..2 {
        let eng = work_dir.join(format!("eng-{job}.m4a"));
        wrap_adts_to_m4a(&eng_adts[eng_b[1 + 45 * job]..eng_b[46 + 45 * job]], &eng)?;
        let mut cmd = ffmpeg_svtav1_job_cmd(
            job * 24,
            (job + 1) * 24,
            4,
            &[(&eng, 0.0, Some("eng"))],
            &[],
        );
        writer.commit_job_from_command(
            &mut journal,
            &mut cmd,
            &JobSpec {
                source_span_us: (job as i64 * 960_000)..((job as i64 + 1) * 960_000),
                source_fragments: vec![format!("seg-{job}")],
                allow_gap_before: false,
            },
        )?;
    }

    // Job 2 introduces a late Spanish audio track!
    let eng2 = work_dir.join("eng-2.m4a");
    let spa2 = work_dir.join("spa-2.m4a");
    wrap_adts_to_m4a(&eng_adts[eng_b[91]..eng_b[136]], &eng2)?;
    wrap_adts_to_m4a(&spa_adts[spa_b[1]..spa_b[46]], &spa2)?;

    // With default LateTrackPolicy::Reject, job 2 is refused cleanly with main MKV intact.
    let pre_reject_bytes = fs::read(writer.path())?;
    let err = writer
        .commit_job_from_command(
            &mut journal,
            &mut ffmpeg_svtav1_job_cmd(
                48,
                72,
                4,
                &[(&eng2, 0.0, Some("eng")), (&spa2, 0.0, Some("spa"))],
                &[],
            ),
            &JobSpec {
                source_span_us: 1_920_000..2_880_000,
                source_fragments: vec!["seg-2".into()],
                allow_gap_before: false,
            },
        )
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::LateTracks { extra_tracks }) if extra_tracks.len() == 1
    ));
    assert_eq!(fs::read(writer.path())?, pre_reject_bytes);
    drop(writer);

    // Reopen with LateTrackPolicy::IsolateCompanion and commit Jobs 2 & 3!
    let iso_cfg = ArchiveConfig {
        late_track_policy: LateTrackPolicy::IsolateCompanion,
        ..ArchiveConfig::default()
    };
    let mut writer = ArchiveWriter::open(&mut journal, iso_cfg.clone())?;
    let mut companion_stream = String::new();
    let mut companion_file = String::new();

    for (k, job) in [(0usize, 2usize), (1usize, 3usize)] {
        let eng = work_dir.join(format!("eng-{job}.m4a"));
        let spa = work_dir.join(format!("spa-{job}.m4a"));
        wrap_adts_to_m4a(&eng_adts[eng_b[1 + 45 * job]..eng_b[46 + 45 * job]], &eng)?;
        wrap_adts_to_m4a(&spa_adts[spa_b[1 + 45 * k]..spa_b[46 + 45 * k]], &spa)?;
        let mut cmd = ffmpeg_svtav1_job_cmd(
            job * 24,
            (job + 1) * 24,
            4,
            &[(&eng, 0.0, Some("eng")), (&spa, 0.0, Some("spa"))],
            &[],
        );
        let before_stats = writer.stats();
        let outcome = writer.commit_job_from_command(
            &mut journal,
            &mut cmd,
            &JobSpec {
                source_span_us: (job as i64 * 960_000)..((job as i64 + 1) * 960_000),
                source_fragments: vec![format!("seg-{job}")],
                allow_gap_before: false,
            },
        )?;
        assert_eq!(outcome.companion_commits.len(), 1);
        companion_stream = outcome.companion_commits[0].stream.clone();
        companion_file = outcome.companion_commits[0].file_name.clone();
        assert_eq!(outcome.companion_commits[0].job_index, k as u64);

        // Item #10: Verify both CommitOutcome::stats and cumulative writer stats
        // include companion header and cluster payload writes.
        let main_payload = outcome.byte_range.end - outcome.byte_range.start;
        let comp_payload = outcome.companion_commits[0].byte_range.end
            - outcome.companion_commits[0].byte_range.start;
        assert_eq!(
            outcome.stats.payload_bytes_written,
            main_payload + comp_payload
        );
        if k == 0 {
            let comp_header = outcome.companion_commits[0].byte_range.start;
            assert_eq!(outcome.stats.header_bytes_written, comp_header);
        } else {
            assert_eq!(outcome.stats.header_bytes_written, 0);
        }
        assert_eq!(
            writer.stats().payload_bytes_written,
            before_stats.payload_bytes_written + outcome.stats.payload_bytes_written
        );
        assert_eq!(
            writer.stats().header_bytes_written,
            before_stats.header_bytes_written + outcome.stats.header_bytes_written
        );
    }

    writer.finalize(&mut journal, &FinalizeOptions::default())?;
    let mut comp_writer =
        ArchiveWriter::open_stream(&mut journal, &companion_stream, &companion_file, iso_cfg)?;
    comp_writer.finalize(&mut journal, &FinalizeOptions::default())?;

    // Verify both main MKV and companion MKV are valid, continuous, and match PCM references!
    let snap = archive_snapshot(&rec_dir, &test_recording().broadcast)?;
    assert_eq!(snap.streams.len(), 2);
    let comp_meta = snap
        .streams
        .iter()
        .find(|s| s.stream == companion_stream)
        .unwrap();
    assert_eq!(comp_meta.origin_broadcast_us, 1_920_000);
    assert!(comp_meta.finalized);

    assert_eq!(decode_pcm(writer.path(), 0)?, ref_eng_pcm);
    assert_eq!(decode_pcm(comp_writer.path(), 0)?, ref_spa_pcm);
    let v_pts = probe_pts(writer.path(), "v:0", "frame=pts")?;
    assert_eq!(v_pts, (0..96).map(|i| i * 40).collect::<Vec<_>>());
    verify_mkv_file(&mut File::open(comp_writer.path())?)?;
    Ok(())
}

#[test]
fn interrupted_tail_recovery_missing_audio_gap_and_cluster_bounds() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let (adts, bounds) = make_aac_adts(621, 1, 3)?;
    let ref_aac = work_dir.join("ref.aac");
    fs::write(&ref_aac, &adts[bounds[1]..bounds[136]])?;
    let ref_pcm = decode_pcm(&ref_aac, 0)?;

    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;

    let m0 = work_dir.join("a0.m4a");
    wrap_adts_to_m4a(&adts[bounds[1]..bounds[46]], &m0)?;
    writer.commit_job_from_command(
        &mut journal,
        &mut ffmpeg_svtav1_job_cmd(0, 24, 3, &[(&m0, 0.0, Some("eng"))], &[]),
        &JobSpec {
            source_span_us: 0..960_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    let committed_after_0 = writer.committed_bytes();
    let archive_path = writer.path().to_path_buf();
    drop(writer);

    // Simulate a crash midway through writing a Cluster for job 1.
    {
        let mut f = OpenOptions::new().append(true).open(&archive_path)?;
        f.write_all(&[0x1F, 0x43, 0xB6, 0x75, 0x01, 0x00, 0x00, 0xAA, 0xBB, 0xCC])?;
        f.sync_all()?;
    }
    assert!(fs::metadata(&archive_path)?.len() > committed_after_0);

    // Reopen must truncate ONLY the uncommitted tail back to committed_after_0.
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    assert_eq!(fs::metadata(&archive_path)?.len(), committed_after_0);
    assert_eq!(writer.committed_bytes(), committed_after_0);

    // Missing audio samples at cut (skip 2 AAC packets = ~42.7 ms gap) must be rejected!
    let m1_gap = work_dir.join("a1_gap.m4a");
    wrap_adts_to_m4a(&adts[bounds[48]..bounds[91]], &m1_gap)?;
    let gap_err = writer
        .commit_job_from_command(
            &mut journal,
            &mut ffmpeg_svtav1_job_cmd(
                24,
                48,
                3,
                &[(&m1_gap, 2.0 * 1024.0 / 48000.0, Some("eng"))],
                &[],
            ),
            &JobSpec {
                source_span_us: 960_000..1_920_000,
                source_fragments: vec!["seg-1-gap".into()],
                allow_gap_before: false,
            },
        )
        .unwrap_err();
    assert!(matches!(
        gap_err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::AudioContinuity(_))
    ));
    assert_eq!(fs::metadata(&archive_path)?.len(), committed_after_0);

    // Resume cleanly with jobs 1 and 2.
    for job in 1..3 {
        let m = work_dir.join(format!("a{job}.m4a"));
        wrap_adts_to_m4a(&adts[bounds[1 + 45 * job]..bounds[46 + 45 * job]], &m)?;
        writer.commit_job_from_command(
            &mut journal,
            &mut ffmpeg_svtav1_job_cmd(job * 24, (job + 1) * 24, 3, &[(&m, 0.0, Some("eng"))], &[]),
            &JobSpec {
                source_span_us: (job as i64 * 960_000)..((job as i64 + 1) * 960_000),
                source_fragments: vec![format!("seg-{job}")],
                allow_gap_before: false,
            },
        )?;
    }

    // Verify bounded cluster enforcement rejects an oversized cluster without modifying the file.
    let small_bound_dir = dir.path().join("bounded");
    let mut bj = Journal::create(&small_bound_dir, test_recording())?;
    let mut bw = ArchiveWriter::open(
        &mut bj,
        ArchiveConfig {
            max_cluster_bytes: 4096,
            ..ArchiveConfig::default()
        },
    )?;
    let big_tracks = journal.archive_stream("main")?.unwrap().tracks_ebml;
    let ebml_body = element_bytes(id::DOC_TYPE, b"matroska")?;
    let mut huge_stream = element_bytes(id::EBML, &ebml_body)?;
    huge_stream.extend_from_slice(&UNKNOWN_SEGMENT_HEADER);
    huge_stream.extend(element_bytes(id::TRACKS, &big_tracks)?);
    let mut huge_cluster = uint_element(id::TIMESTAMP, 0)?;
    let mut huge_block = vec![0x81, 0, 0, 0x80];
    huge_block.resize(5000, 0);
    huge_cluster.extend(element_bytes(id::SIMPLE_BLOCK, &huge_block)?);
    huge_stream.extend(element_bytes(id::CLUSTER, &huge_cluster)?);
    let err = bw
        .commit_job_from_reader(
            &mut bj,
            Cursor::new(huge_stream),
            &JobSpec {
                source_span_us: 0..960_000,
                source_fragments: vec!["huge".into()],
                allow_gap_before: false,
            },
        )
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::ClusterTooLarge(_))
    ));
    assert_eq!(bw.committed_bytes(), 0);
    assert_eq!(fs::metadata(bw.path())?.len(), 0);

    writer.finalize(&mut journal, &FinalizeOptions::default())?;
    assert_eq!(decode_pcm(writer.path(), 0)?, ref_pcm);

    // recording_usage accounts for the finalized archive.mkv bytes as well.
    let (_, usage) = recording_usage(&rec_dir, &test_recording().broadcast)?;
    let mkv_len = fs::metadata(writer.path())?.len();
    assert!(usage >= mkv_len);
    Ok(())
}

#[test]
fn unknown_size_clusters_stream_and_commit_cleanly() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;

    // Minimal valid video TrackEntry (Track 1, V_AV1, 160x96).
    let mut vinfo = uint_element(id::PIXEL_WIDTH, 160)?;
    vinfo.extend(uint_element(id::PIXEL_HEIGHT, 96)?);
    let mut entry = uint_element(id::TRACK_NUMBER, 1)?;
    entry.extend(uint_element(id::TRACK_UID, 1)?);
    entry.extend(uint_element(id::TRACK_TYPE, 1)?);
    entry.extend(element_bytes(id::CODEC_ID, b"V_AV1")?);
    entry.extend(element_bytes(id::VIDEO, &vinfo)?);
    let tracks_body = element_bytes(id::TRACK_ENTRY, &entry)?;

    // Build a stream with TWO unknown-size Clusters (01 FF FF FF FF FF FF FF).
    let ebml_body = element_bytes(id::DOC_TYPE, b"matroska")?;
    let mut stream = element_bytes(id::EBML, &ebml_body)?;
    stream.extend_from_slice(&UNKNOWN_SEGMENT_HEADER);
    stream.extend(element_bytes(id::TRACKS, &tracks_body)?);
    for ts in [0u64, 40u64] {
        // Cluster ID + unknown 8-byte VINT size
        stream.extend_from_slice(&[
            0x1F, 0x43, 0xB6, 0x75, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ]);
        stream.extend(uint_element(id::TIMESTAMP, ts)?);
        let block = vec![0x81, 0x00, 0x00, 0x80, 0x01, 0x02, 0x03];
        stream.extend(element_bytes(id::SIMPLE_BLOCK, &block)?);
    }

    let outcome = writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(stream),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["live-0".into()],
            allow_gap_before: false,
        },
    )?;
    assert_eq!(outcome.cluster_count, 2);
    assert_eq!(outcome.cues_recorded, 2);

    let report = writer.finalize(&mut journal, &FinalizeOptions::default())?;
    assert_eq!(report.cues_count, 2);
    let mut f = File::open(writer.path())?;
    let verified = verify_mkv_file(&mut f)?;
    assert_eq!(verified.cluster_offsets.len(), 2);
    assert_eq!(verified.cue_count, 2);
    // All written clusters must have known finite size.
    assert!(verified.layout.children.iter().all(|c| !c.unknown_size));
    assert!(f.seek(SeekFrom::End(0))? == report.final_bytes);
    Ok(())
}

#[test]
fn v5_journal_remains_read_only_for_archive_snapshot_and_explicit_gap_jump_commits() -> Result<()> {
    // 1. Read-only archive_snapshot leaves a v5 journal byte-identical.
    let v5_dir = tempdir()?;
    let db_path = v5_dir.path().join("journal.sqlite3");
    let db = rusqlite::Connection::open(&db_path)?;
    db.execute_batch(include_str!("../src/recording/schema.sql"))?;
    db.execute_batch(include_str!("../src/recording/sources.sql"))?;
    db.execute_batch(include_str!("../src/recording/chat.sql"))?;
    db.execute_batch(include_str!("../src/recording/playback.sql"))?;
    db.execute_batch(include_str!("../src/recording/retention.sql"))?;
    db.execute(
        "INSERT INTO recording(singleton,platform,broadcast_id,platform_start_utc_us,capture_start_utc_us,revision)
         VALUES(1,'kick','archive-test-1',100,200,3)",
        [],
    )?;
    drop(db);
    let before_v5 = fs::read(&db_path)?;
    let empty = archive_snapshot(v5_dir.path(), &test_recording().broadcast)?;
    assert!(empty.streams.is_empty());
    assert!(empty.jobs.is_empty());
    assert!(empty.cues.is_empty());
    assert_eq!(fs::read(&db_path)?, before_v5);

    // 2. Opening migrates v5 -> v6 and allows an explicit broadcast gap jump (allow_gap_before = true).
    let mut journal = Journal::open(v5_dir.path(), &test_recording().broadcast)?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    let mut vinfo = uint_element(id::PIXEL_WIDTH, 160)?;
    vinfo.extend(uint_element(id::PIXEL_HEIGHT, 96)?);
    let mut entry = uint_element(id::TRACK_NUMBER, 1)?;
    entry.extend(uint_element(id::TRACK_UID, 1)?);
    entry.extend(uint_element(id::TRACK_TYPE, 1)?);
    entry.extend(element_bytes(id::CODEC_ID, b"V_AV1")?);
    entry.extend(element_bytes(id::VIDEO, &vinfo)?);
    let tracks_body = element_bytes(id::TRACK_ENTRY, &entry)?;

    let job0 = build_synthetic_mkv(&tracks_body, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    let job1 = build_synthetic_mkv(&tracks_body, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job0),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job1),
        &JobSpec {
            source_span_us: 5_000_000..5_080_000,
            source_fragments: vec!["seg-after-gap".into()],
            allow_gap_before: true,
        },
    )?;
    let jobs = journal.archive_jobs("main")?;
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].source_start_us, 5_000_000);
    assert_eq!(jobs[1].archive_start_ticks, 80);
    assert_eq!(jobs[1].archive_end_ticks, 160);
    Ok(())
}

fn minimal_video_tracks_body() -> Result<Vec<u8>> {
    let mut vinfo = uint_element(id::PIXEL_WIDTH, 160)?;
    vinfo.extend(uint_element(id::PIXEL_HEIGHT, 96)?);
    let mut entry = uint_element(id::TRACK_NUMBER, 1)?;
    entry.extend(uint_element(id::TRACK_UID, 1)?);
    entry.extend(uint_element(id::TRACK_TYPE, 1)?);
    entry.extend(element_bytes(id::CODEC_ID, b"V_AV1")?);
    entry.extend(uint_element(id::DEFAULT_DURATION, 40_000_000)?);
    entry.extend(element_bytes(id::VIDEO, &vinfo)?);
    element_bytes(id::TRACK_ENTRY, &entry)
}

#[test]
fn filename_and_stream_ownership_prevent_escape_and_truncation() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;

    // Reject path traversal, absolute paths, subdirectories, hidden names, and non-mkv names.
    for bad in [
        "/tmp/escape.mkv",
        "../escape.mkv",
        "sub/escape.mkv",
        ".hidden.mkv",
        "foo..bar.mkv",
        "archive.txt",
        "",
    ] {
        assert!(
            ArchiveWriter::open_stream(&mut journal, "alt", bad, ArchiveConfig::default()).is_err(),
            "must reject invalid filename {bad:?}"
        );
    }

    // Refuse to truncate or overwrite a pre-existing unowned file.
    let unowned = rec_dir.join("unowned.mkv");
    fs::write(&unowned, b"do-not-truncate-me")?;
    assert!(
        ArchiveWriter::open_stream(
            &mut journal,
            "fresh",
            "unowned.mkv",
            ArchiveConfig::default()
        )
        .is_err()
    );
    assert_eq!(fs::read(&unowned)?, b"do-not-truncate-me");

    // Commit a valid main archive, then ensure a differently named stream cannot open archive.mkv.
    let tracks_body = minimal_video_tracks_body()?;
    let mut main_writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    let job0 = build_synthetic_mkv(&tracks_body, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    main_writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job0),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    let main_bytes = fs::read(main_writer.path())?;
    drop(main_writer);

    assert!(
        ArchiveWriter::open_stream(
            &mut journal,
            "imposter",
            "archive.mkv",
            ArchiveConfig::default()
        )
        .is_err()
    );
    assert_eq!(fs::read(rec_dir.join("archive.mkv"))?, main_bytes);
    Ok(())
}

#[test]
fn interrupted_header_patch_recovers_before_resuming_and_refinalizing() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let (adts, bounds) = make_aac_adts(621, 1, 2)?;
    let ref_aac = work_dir.join("ref.aac");
    fs::write(&ref_aac, &adts[bounds[1]..bounds[91]])?;
    let ref_pcm = decode_pcm(&ref_aac, 0)?;

    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    let m0 = work_dir.join("a0.m4a");
    wrap_adts_to_m4a(&adts[bounds[1]..bounds[46]], &m0)?;
    writer.commit_job_from_command(
        &mut journal,
        &mut ffmpeg_svtav1_job_cmd(0, 24, 2, &[(&m0, 0.0, Some("eng"))], &[]),
        &JobSpec {
            source_span_us: 0..960_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    let state = journal.archive_stream("main")?.unwrap();
    let archive_path = writer.path().to_path_buf();
    drop(writer);

    // Simulate a crash midway through finalize() HeaderPatching:
    // appended tail bytes + known Segment size pointing past EOF + torn reserved front bytes.
    let fake_final_bytes = state.committed_bytes + 512;
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&archive_path)?;
        f.seek(SeekFrom::End(0))?;
        f.write_all(&[0xEE; 512])?;
        let seg_start = state.segment_data_offset - UNKNOWN_SEGMENT_HEADER.len() as u64;
        let bad_seg_hdr = ebml::segment_header_known(fake_final_bytes - state.segment_data_offset)?;
        f.seek(SeekFrom::Start(seg_start))?;
        f.write_all(&bad_seg_hdr)?;
        // Corrupt the first 64 bytes of the reserved front region (without touching Tracks).
        f.write_all(&[0xAB; 64])?;
        f.sync_all()?;
    }
    journal.set_archive_header_journal(
        &ephemerad::recording::ArchiveHeaderJournal {
            stream: "main".into(),
            phase: ephemerad::recording::ArchiveHeaderPhase::HeaderPatching,
            tail_offset: state.committed_bytes,
            final_bytes: fake_final_bytes,
        },
        false,
    )?;

    // Reopening must restore the unknown-size Segment header & growing front region,
    // truncate the uncommitted tail, and reset the header journal to Idle.
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    assert_eq!(fs::metadata(&archive_path)?.len(), state.committed_bytes);
    assert_eq!(
        journal.archive_header_journal("main")?.unwrap().phase,
        ephemerad::recording::ArchiveHeaderPhase::Idle
    );
    let recovered = verify_mkv_file(&mut File::open(&archive_path)?)?;
    assert_eq!(recovered.layout.segment_known_size, None);

    // Appending Job 1 and finalizing must now succeed cleanly with continuous PCM!
    let m1 = work_dir.join("a1.m4a");
    wrap_adts_to_m4a(&adts[bounds[46]..bounds[91]], &m1)?;
    writer.commit_job_from_command(
        &mut journal,
        &mut ffmpeg_svtav1_job_cmd(24, 48, 2, &[(&m1, 0.0, Some("eng"))], &[]),
        &JobSpec {
            source_span_us: 960_000..1_920_000,
            source_fragments: vec!["seg-1".into()],
            allow_gap_before: false,
        },
    )?;
    writer.finalize(&mut journal, &FinalizeOptions::default())?;
    verify_mkv_file(&mut File::open(&archive_path)?)?;
    assert_eq!(decode_pcm(&archive_path, 0)?, ref_pcm);
    Ok(())
}

#[test]
fn overlapping_staged_jobs_and_cross_writer_handles_are_rejected() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let tracks_body = minimal_video_tracks_body()?;

    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    let job_a_bytes = build_synthetic_mkv(&tracks_body, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    let job_b_bytes = build_synthetic_mkv(&tracks_body, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    let spec_a = JobSpec {
        source_span_us: 0..80_000,
        source_fragments: vec!["job-a".into()],
        allow_gap_before: false,
    };

    let staged_a = writer.stage_job_from_reader(&mut journal, Cursor::new(job_a_bytes), &spec_a)?;
    assert!(writer.has_pending_stage());
    let disk_after_a = fs::read(writer.path())?;

    // Staging a second job while A is pending must fail without overwriting A's bytes.
    let err = writer
        .stage_job_from_reader(&mut journal, Cursor::new(job_b_bytes.clone()), &spec_a)
        .err()
        .expect("overlapping stage must fail");
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::StagedJobPending)
    ));
    assert_eq!(fs::read(writer.path())?, disk_after_a);

    // Finalizing while a stage is pending must also fail.
    let fin_err = writer
        .finalize(&mut journal, &FinalizeOptions::default())
        .unwrap_err();
    assert!(matches!(
        fin_err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::StagedJobPending)
    ));

    // A StagedJob handle from another writer cannot be committed on this writer.
    let mut other_writer =
        ArchiveWriter::open_stream(&mut journal, "alt", "alt.mkv", ArchiveConfig::default())?;
    let staged_other = other_writer.stage_job_from_reader(
        &mut journal,
        Cursor::new(job_b_bytes.clone()),
        &spec_a,
    )?;
    let mismatch = writer
        .commit_staged(&mut journal, staged_other)
        .unwrap_err();
    assert!(matches!(
        mismatch.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::StagedJobMismatch)
    ));
    other_writer.discard_pending_stage()?;

    // Original staged_a still commits cleanly with A's exact bytes.
    let outcome = writer.commit_staged(&mut journal, staged_a)?;
    assert_eq!(outcome.job_index, 0);
    assert!(!writer.has_pending_stage());

    // Dropping a staged job without aborting leaves pending_stage set until discard_pending_stage.
    let spec_next = JobSpec {
        source_span_us: 80_000..160_000,
        source_fragments: vec!["job-b".into()],
        allow_gap_before: false,
    };
    let dropped_stage =
        writer.stage_job_from_reader(&mut journal, Cursor::new(job_b_bytes.clone()), &spec_next)?;
    drop(dropped_stage);
    assert!(writer.has_pending_stage());
    assert!(
        writer
            .stage_job_from_reader(&mut journal, Cursor::new(job_b_bytes.clone()), &spec_next)
            .is_err()
    );
    writer.discard_pending_stage()?;
    assert!(!writer.has_pending_stage());
    writer.commit_job_from_reader(&mut journal, Cursor::new(job_b_bytes), &spec_next)?;
    assert_eq!(journal.archive_jobs("main")?.len(), 2);
    Ok(())
}

#[test]
fn reopening_with_larger_reservation_preserves_original_header_space() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let (eng_adts, eng_b) = make_aac_adts(440, 1, 3)?;
    let (spa_adts, spa_b) = make_aac_adts(660, 1, 2)?;
    let ref_eng = work_dir.join("ref_eng.aac");
    fs::write(&ref_eng, &eng_adts[eng_b[1]..eng_b[136]])?;
    let ref_eng_pcm = decode_pcm(&ref_eng, 0)?;
    let ref_spa = work_dir.join("ref_spa.aac");
    fs::write(&ref_spa, &spa_adts[spa_b[1]..spa_b[91]])?;
    let ref_spa_pcm = decode_pcm(&ref_spa, 0)?;

    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let small_cfg = ArchiveConfig {
        reserved_bytes: 1024,
        late_track_policy: LateTrackPolicy::IsolateCompanion,
        ..ArchiveConfig::default()
    };

    // Job 0 locks main with 1024-byte reservation; Job 1 creates companion with 1024-byte reservation.
    let mut writer = ArchiveWriter::open(&mut journal, small_cfg)?;
    let eng0 = work_dir.join("eng-0.m4a");
    wrap_adts_to_m4a(&eng_adts[eng_b[1]..eng_b[46]], &eng0)?;
    writer.commit_job_from_command(
        &mut journal,
        &mut ffmpeg_svtav1_job_cmd(0, 24, 3, &[(&eng0, 0.0, Some("eng"))], &[]),
        &JobSpec {
            source_span_us: 0..960_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    let eng1 = work_dir.join("eng-1.m4a");
    let spa1 = work_dir.join("spa-1.m4a");
    wrap_adts_to_m4a(&eng_adts[eng_b[46]..eng_b[91]], &eng1)?;
    wrap_adts_to_m4a(&spa_adts[spa_b[1]..spa_b[46]], &spa1)?;
    let out1 = writer.commit_job_from_command(
        &mut journal,
        &mut ffmpeg_svtav1_job_cmd(
            24,
            48,
            3,
            &[(&eng1, 0.0, Some("eng")), (&spa1, 0.0, Some("spa"))],
            &[],
        ),
        &JobSpec {
            source_span_us: 960_000..1_920_000,
            source_fragments: vec!["seg-1".into()],
            allow_gap_before: false,
        },
    )?;
    let comp_stream = out1.companion_commits[0].stream.clone();
    let comp_file = out1.companion_commits[0].file_name.clone();
    drop(writer);

    // Reopen with a LARGER 8192-byte reservation config; writer must preserve 1024 for both!
    let large_cfg = ArchiveConfig {
        reserved_bytes: 8192,
        late_track_policy: LateTrackPolicy::IsolateCompanion,
        ..ArchiveConfig::default()
    };
    let mut writer = ArchiveWriter::open(&mut journal, large_cfg.clone())?;
    assert_eq!(writer.reserved_bytes(), 1024);

    let eng2 = work_dir.join("eng-2.m4a");
    let spa2 = work_dir.join("spa-2.m4a");
    wrap_adts_to_m4a(&eng_adts[eng_b[91]..eng_b[136]], &eng2)?;
    wrap_adts_to_m4a(&spa_adts[spa_b[46]..spa_b[91]], &spa2)?;
    writer.commit_job_from_command(
        &mut journal,
        &mut ffmpeg_svtav1_job_cmd(
            48,
            72,
            3,
            &[(&eng2, 0.0, Some("eng")), (&spa2, 0.0, Some("spa"))],
            &[],
        ),
        &JobSpec {
            source_span_us: 1_920_000..2_880_000,
            source_fragments: vec!["seg-2".into()],
            allow_gap_before: false,
        },
    )?;
    let main_rep = writer.finalize(&mut journal, &FinalizeOptions::default())?;
    assert_eq!(main_rep.header_bytes_written, 1024 + 12);

    let mut comp_writer =
        ArchiveWriter::open_stream(&mut journal, &comp_stream, &comp_file, large_cfg)?;
    assert_eq!(comp_writer.reserved_bytes(), 1024);
    let comp_rep = comp_writer.finalize(&mut journal, &FinalizeOptions::default())?;
    assert_eq!(comp_rep.header_bytes_written, 1024 + 12);

    verify_mkv_file(&mut File::open(writer.path())?)?;
    verify_mkv_file(&mut File::open(comp_writer.path())?)?;
    assert_eq!(decode_pcm(writer.path(), 0)?, ref_eng_pcm);
    assert_eq!(decode_pcm(comp_writer.path(), 0)?, ref_spa_pcm);
    Ok(())
}

#[test]
fn incomplete_video_or_audio_coverage_is_rejected() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;

    // 1. Single video keyframe (40 ms) claiming a 2-minute source span must be rejected.
    let video_tracks = minimal_video_tracks_body()?;
    let one_frame = build_synthetic_mkv(&video_tracks, 0, &[(1, 0, 0x80)])?;
    let err = writer
        .commit_job_from_reader(
            &mut journal,
            Cursor::new(one_frame),
            &JobSpec {
                source_span_us: 0..120_000_000,
                source_fragments: vec!["truncated".into()],
                allow_gap_before: false,
            },
        )
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::IncompleteCoverage(_))
    ));
    assert_eq!(writer.committed_bytes(), 0);
    assert!(journal.archive_jobs("main")?.is_empty());

    // 2. Declared audio track with zero packets in a job must be rejected.
    let (adts, bounds) = make_aac_adts(440, 1, 2)?;
    let a0 = work_dir.join("a0.m4a");
    wrap_adts_to_m4a(&adts[bounds[1]..bounds[46]], &a0)?;
    writer.commit_job_from_command(
        &mut journal,
        &mut ffmpeg_svtav1_job_cmd(0, 24, 2, &[(&a0, 0.0, Some("eng"))], &[]),
        &JobSpec {
            source_span_us: 0..960_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    let committed_after_0 = writer.committed_bytes();
    let av_tracks = journal.archive_stream("main")?.unwrap().tracks_ebml;
    let video_blocks: Vec<(u64, i16, u8)> = (0..24)
        .map(|i| (1u64, (i * 40) as i16, if i == 0 { 0x80 } else { 0x00 }))
        .collect();
    let no_audio_job = build_synthetic_mkv(&av_tracks, 0, &video_blocks)?;
    let err = writer
        .commit_job_from_reader(
            &mut journal,
            Cursor::new(no_audio_job),
            &JobSpec {
                source_span_us: 960_000..1_920_000,
                source_fragments: vec!["no-audio".into()],
                allow_gap_before: false,
            },
        )
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::IncompleteCoverage(_))
    ));
    assert_eq!(writer.committed_bytes(), committed_after_0);

    // 3. Declared audio track truncated ~500 ms early inside a 960 ms job must be rejected.
    let short_a = work_dir.join("short.m4a");
    wrap_adts_to_m4a(&adts[bounds[46]..bounds[66]], &short_a)?;
    let err = writer
        .commit_job_from_command(
            &mut journal,
            &mut ffmpeg_svtav1_job_cmd(24, 48, 2, &[(&short_a, 0.0, Some("eng"))], &[]),
            &JobSpec {
                source_span_us: 960_000..1_920_000,
                source_fragments: vec!["short-audio".into()],
                allow_gap_before: false,
            },
        )
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::IncompleteCoverage(_))
    ));
    assert_eq!(writer.committed_bytes(), committed_after_0);
    assert_eq!(journal.archive_jobs("main")?.len(), 1);
    Ok(())
}

#[test]
fn missing_or_truncated_committed_companion_is_rejected() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let (eng_adts, eng_b) = make_aac_adts(440, 1, 3)?;
    let (spa_adts, spa_b) = make_aac_adts(770, 1, 2)?;
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let cfg = ArchiveConfig {
        late_track_policy: LateTrackPolicy::IsolateCompanion,
        ..ArchiveConfig::default()
    };
    let mut writer = ArchiveWriter::open(&mut journal, cfg)?;

    let eng0 = work_dir.join("eng-0.m4a");
    wrap_adts_to_m4a(&eng_adts[eng_b[1]..eng_b[46]], &eng0)?;
    writer.commit_job_from_command(
        &mut journal,
        &mut ffmpeg_svtav1_job_cmd(0, 24, 3, &[(&eng0, 0.0, Some("eng"))], &[]),
        &JobSpec {
            source_span_us: 0..960_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;

    let eng1 = work_dir.join("eng-1.m4a");
    let spa1 = work_dir.join("spa-1.m4a");
    wrap_adts_to_m4a(&eng_adts[eng_b[46]..eng_b[91]], &eng1)?;
    wrap_adts_to_m4a(&spa_adts[spa_b[1]..spa_b[46]], &spa1)?;
    let out1 = writer.commit_job_from_command(
        &mut journal,
        &mut ffmpeg_svtav1_job_cmd(
            24,
            48,
            3,
            &[(&eng1, 0.0, Some("eng")), (&spa1, 0.0, Some("spa"))],
            &[],
        ),
        &JobSpec {
            source_span_us: 960_000..1_920_000,
            source_fragments: vec!["seg-1".into()],
            allow_gap_before: false,
        },
    )?;
    let comp_path = rec_dir.join(&out1.companion_commits[0].file_name);
    let main_len = writer.committed_bytes();

    let eng2 = work_dir.join("eng-2.m4a");
    let spa2 = work_dir.join("spa-2.m4a");
    wrap_adts_to_m4a(&eng_adts[eng_b[91]..eng_b[136]], &eng2)?;
    wrap_adts_to_m4a(&spa_adts[spa_b[46]..spa_b[91]], &spa2)?;
    let spec2 = JobSpec {
        source_span_us: 1_920_000..2_880_000,
        source_fragments: vec!["seg-2".into()],
        allow_gap_before: false,
    };

    // 1. Truncate committed companion below committed_bytes -> must fail cleanly.
    OpenOptions::new()
        .write(true)
        .open(&comp_path)?
        .set_len(128)?;
    assert!(
        writer
            .commit_job_from_command(
                &mut journal,
                &mut ffmpeg_svtav1_job_cmd(
                    48,
                    72,
                    3,
                    &[(&eng2, 0.0, Some("eng")), (&spa2, 0.0, Some("spa"))],
                    &[],
                ),
                &spec2,
            )
            .is_err()
    );
    assert_eq!(writer.committed_bytes(), main_len);
    assert_eq!(journal.archive_jobs("main")?.len(), 2);

    // 2. Delete committed companion -> must fail cleanly and NOT recreate an empty file!
    fs::remove_file(&comp_path)?;
    assert!(
        writer
            .commit_job_from_command(
                &mut journal,
                &mut ffmpeg_svtav1_job_cmd(
                    48,
                    72,
                    3,
                    &[(&eng2, 0.0, Some("eng")), (&spa2, 0.0, Some("spa"))],
                    &[],
                ),
                &spec2,
            )
            .is_err()
    );
    assert!(!comp_path.exists());
    assert_eq!(journal.archive_jobs("main")?.len(), 2);
    Ok(())
}

#[test]
fn journal_upsert_rejects_finalized_or_mismatched_stream_without_inserting_jobs() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let tracks_body = minimal_video_tracks_body()?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    let job0 = build_synthetic_mkv(&tracks_body, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job0),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;

    let mut mismatched = journal.archive_stream("main")?.unwrap();
    mismatched.reserved_bytes += 512;
    let fake_job = ephemerad::recording::ArchiveJobRecord {
        stream: "main".into(),
        job_index: 1,
        source_start_us: 80_000,
        source_end_us: 160_000,
        archive_start_ticks: 80,
        archive_end_ticks: 160,
        byte_start: mismatched.committed_bytes,
        byte_end: mismatched.committed_bytes + 100,
        cluster_count: 1,
        source_fragments: vec!["forged".into()],
    };
    let fake_cue = ephemerad::recording::ArchiveCuePoint {
        stream: "main".into(),
        cue_ticks: 80,
        track_number: 1,
        cluster_rel_offset: 5000,
        relative_position: 4,
        job_index: 1,
    };
    assert!(
        journal
            .commit_archive_job(&mismatched, &fake_job, std::slice::from_ref(&fake_cue))
            .is_err()
    );
    assert_eq!(journal.archive_jobs("main")?.len(), 1);
    assert_eq!(journal.archive_cues("main")?.len(), 1);

    // Finalize the stream, then confirm forged job commits against finalized stream also fail.
    writer.finalize(&mut journal, &FinalizeOptions::default())?;
    let mut finalized_state = journal.archive_stream("main")?.unwrap();
    finalized_state.committed_bytes += 100;
    assert!(
        journal
            .commit_archive_job(&finalized_state, &fake_job, &[fake_cue])
            .is_err()
    );
    assert_eq!(journal.archive_jobs("main")?.len(), 1);
    assert_eq!(journal.archive_cues("main")?.len(), 1);
    Ok(())
}

fn video_track_entry(track_number: u64, default_duration_ns: Option<u64>) -> Result<Vec<u8>> {
    let mut vinfo = uint_element(id::PIXEL_WIDTH, 160)?;
    vinfo.extend(uint_element(id::PIXEL_HEIGHT, 96)?);
    let mut entry = uint_element(id::TRACK_NUMBER, track_number)?;
    entry.extend(uint_element(id::TRACK_UID, track_number)?);
    entry.extend(uint_element(id::TRACK_TYPE, 1)?);
    entry.extend(element_bytes(id::CODEC_ID, b"V_AV1")?);
    if let Some(dur) = default_duration_ns {
        entry.extend(uint_element(id::DEFAULT_DURATION, dur)?);
    }
    entry.extend(element_bytes(id::VIDEO, &vinfo)?);
    element_bytes(id::TRACK_ENTRY, &entry)
}

fn build_synthetic_block_groups_mkv(
    tracks_body: &[u8],
    cluster_ts: u64,
    // (track_number, rel_ts, is_keyframe, block_duration)
    blocks: &[(u64, i16, bool, Option<u64>)],
) -> Result<Vec<u8>> {
    let ebml_body = element_bytes(id::DOC_TYPE, b"matroska")?;
    let mut out = element_bytes(id::EBML, &ebml_body)?;
    out.extend_from_slice(&UNKNOWN_SEGMENT_HEADER);
    out.extend(ephemerad::archive::cluster::encode_info(
        1_000_000, None, None, None,
    )?);
    out.extend(element_bytes(id::TRACKS, tracks_body)?);
    let mut cbody = uint_element(id::TIMESTAMP, cluster_ts)?;
    for &(track, rel, is_keyframe, block_dur) in blocks {
        let mut b = Vec::new();
        ebml::push_vint(&mut b, track)?;
        b.extend_from_slice(&rel.to_be_bytes());
        b.push(0x00);
        b.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let mut gbody = element_bytes(id::BLOCK, &b)?;
        if let Some(dur) = block_dur {
            gbody.extend(uint_element(id::BLOCK_DURATION, dur)?);
        }
        if !is_keyframe {
            gbody.extend(element_bytes(id::REFERENCE_BLOCK, &[0xD8])?);
        }
        cbody.extend(element_bytes(id::BLOCK_GROUP, &gbody)?);
    }
    out.extend(element_bytes(id::CLUSTER, &cbody)?);
    Ok(out)
}

#[test]
fn intent_recovery_never_truncates_a_replacement_or_hard_link() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), test_recording())?;
    let writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    let path = writer.path().to_owned();
    drop(writer);

    let source = dir.path().join("source/original");
    fs::write(&source, b"irreplaceable source")?;
    let saved = dir.path().join("saved");
    fs::rename(&path, &saved)?;
    fs::hard_link(&source, &path)?;
    assert!(ArchiveWriter::open(&mut journal, ArchiveConfig::default()).is_err());
    assert_eq!(fs::read(&source)?, b"irreplaceable source");
    fs::remove_file(&path)?;
    fs::write(&path, b"unrelated file")?;
    assert!(ArchiveWriter::open(&mut journal, ArchiveConfig::default()).is_err());
    assert_eq!(fs::read(&path)?, b"unrelated file");

    fs::rename(&saved, &path)?;
    fs::write(&path, b"uncommitted")?;
    fs::hard_link(&path, dir.path().join("second-name"))?;
    assert!(ArchiveWriter::open(&mut journal, ArchiveConfig::default()).is_err());
    assert_eq!(fs::read(&path)?, b"uncommitted");
    Ok(())
}

#[test]
fn pre_checkpoint_crash_recovers_main_and_companion_via_intent() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let tracks_v1 = video_track_entry(1, Some(40_000_000))?;

    // 1. Simulate crash after publishing the locked inode + partial writes BEFORE job 0 commits.
    let writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    assert_eq!(
        journal.archive_intent("main")?.as_deref(),
        Some("archive.mkv")
    );
    let main_path = writer.path().to_path_buf();
    drop(writer);
    fs::write(&main_path, b"partial-uncommitted-pre-checkpoint-bytes")?;

    // Unreconciled intent must also prevent retention from treating the recording as clean.
    ephemerad::recording::finish_recording(&rec_dir, &test_recording().broadcast, START_UTC + 10)?;
    assert!(
        ephemerad::recording::owned_recording(
            &rec_dir,
            &test_recording().broadcast,
            START_UTC + 10
        )
        .is_err()
    );

    // Reopening main recovers our owned intent file cleanly, truncates it, and commits Job 0.
    let mut writer = ArchiveWriter::open(
        &mut journal,
        ArchiveConfig {
            late_track_policy: LateTrackPolicy::IsolateCompanion,
            ..ArchiveConfig::default()
        },
    )?;
    assert_eq!(fs::metadata(&main_path)?.len(), 0);
    let job0 = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job0),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    assert_eq!(journal.archive_intent("main")?, None);

    // 2. Simulate crash after companion intent + file creation before first companion commit.
    let comp_stream = "companion-video-2-und";
    let comp_file = "companion-video-2-und.mkv";
    drop(ArchiveWriter::open_stream(
        &mut journal,
        comp_stream,
        comp_file,
        ArchiveConfig::default(),
    )?);
    fs::write(rec_dir.join(comp_file), b"crashed-companion-pre-checkpoint")?;

    let mut tracks_v1_v2 = tracks_v1.clone();
    tracks_v1_v2.extend(video_track_entry(2, Some(40_000_000))?);
    let job1 = build_synthetic_mkv(
        &tracks_v1_v2,
        0,
        &[(1, 0, 0x80), (2, 0, 0x80), (1, 40, 0x00), (2, 40, 0x00)],
    )?;
    let out1 = writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job1),
        &JobSpec {
            source_span_us: 80_000..160_000,
            source_fragments: vec!["seg-1".into()],
            allow_gap_before: false,
        },
    )?;
    assert_eq!(out1.companion_commits.len(), 1);
    assert_eq!(journal.archive_intent(comp_stream)?, None);
    verify_mkv_file(&mut File::open(rec_dir.join(comp_file))?)?;
    Ok(())
}

#[test]
fn first_archive_creation_and_retirement_are_mutually_exclusive() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), test_recording())?;
    let parent = File::open(dir.path())?;
    let source = File::open(dir.path().join("source"))?;
    // Pause retirement under both locks after its ownership scan.
    parent.try_lock()?;
    source.try_lock()?;
    assert!(ArchiveWriter::open(&mut journal, ArchiveConfig::default()).is_err());
    assert!(journal.archive_intent("main")?.is_none());
    assert!(!dir.path().join("archive.mkv").exists());

    // A capture writer may still own the parent when archival begins.
    source.unlock()?;
    let writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    parent.unlock()?;
    assert!(source.try_lock().is_err());
    drop(writer);
    source.try_lock()?;
    Ok(())
}

#[test]
fn exclusive_stream_lock_prevents_concurrent_writers() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let tracks_v1 = video_track_entry(1, Some(40_000_000))?;

    let mut writer1 = ArchiveWriter::open(
        &mut journal,
        ArchiveConfig {
            late_track_policy: LateTrackPolicy::IsolateCompanion,
            ..ArchiveConfig::default()
        },
    )?;
    let job0 = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    writer1.commit_job_from_reader(
        &mut journal,
        Cursor::new(job0),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    let committed_bytes = fs::read(writer1.path())?;

    // A second writer opening the same stream while writer1 is alive must fail with StreamLocked.
    let err = ArchiveWriter::open(&mut journal, ArchiveConfig::default())
        .err()
        .expect("concurrent writer on main must be blocked");
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::StreamLocked(_))
    ));
    assert_eq!(fs::read(writer1.path())?, committed_bytes);

    // While writer1 holds a staged companion, another writer cannot open that companion either.
    let mut tracks_v1_v2 = tracks_v1.clone();
    tracks_v1_v2.extend(video_track_entry(2, Some(40_000_000))?);
    let job1 = build_synthetic_mkv(
        &tracks_v1_v2,
        0,
        &[(1, 0, 0x80), (2, 0, 0x80), (1, 40, 0x00), (2, 40, 0x00)],
    )?;
    let staged = writer1.stage_job_from_reader(
        &mut journal,
        Cursor::new(job1),
        &JobSpec {
            source_span_us: 80_000..160_000,
            source_fragments: vec!["seg-1".into()],
            allow_gap_before: false,
        },
    )?;
    let comp_lock_err = ArchiveWriter::open_stream(
        &mut journal,
        "companion-video-2-und",
        "companion-video-2-und.mkv",
        ArchiveConfig::default(),
    )
    .err()
    .expect("concurrent writer on staged companion must be blocked");
    assert!(matches!(
        comp_lock_err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::StreamLocked(_))
    ));

    writer1.commit_staged(&mut journal, staged)?;
    // Once committed, writer1 releases the companion lock so companion can be opened cleanly.
    let comp_writer = ArchiveWriter::open_stream(
        &mut journal,
        "companion-video-2-und",
        "companion-video-2-und.mkv",
        ArchiveConfig::default(),
    )?;
    assert!(comp_writer.committed_bytes() > 0);
    drop(comp_writer);
    drop(writer1);

    // Once writer1 drops, main can be reopened cleanly.
    let writer2 = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    assert!(writer2.committed_bytes() > 0);
    Ok(())
}

#[test]
fn companion_rollback_stays_armed_when_later_companion_fails() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let tracks_v1 = video_track_entry(1, Some(40_000_000))?;

    let mut writer = ArchiveWriter::open(
        &mut journal,
        ArchiveConfig {
            late_track_policy: LateTrackPolicy::IsolateCompanion,
            ..ArchiveConfig::default()
        },
    )?;
    let job0 = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job0),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    let main_len = writer.committed_bytes();

    // Job 1 (160 ms = 4 frames) introduces TWO late companions:
    // - Track 2 (companion 1): valid 4-frame coverage (synced & moved into staged_companions first!)
    // - Track 3 (companion 2): only 1 frame (fails coverage AFTER companion 1 synced!)
    let mut tracks_3 = tracks_v1.clone();
    tracks_3.extend(video_track_entry(2, Some(40_000_000))?);
    tracks_3.extend(video_track_entry(3, Some(40_000_000))?);
    let bad_job1 = build_synthetic_mkv(
        &tracks_3,
        0,
        &[
            (1, 0, 0x80),
            (2, 0, 0x80),
            (3, 0, 0x80),
            (1, 40, 0x00),
            (2, 40, 0x00),
            (1, 80, 0x00),
            (2, 80, 0x00),
            (1, 120, 0x00),
            (2, 120, 0x00),
            // Track 3 missing frames 1..3 -> fails coverage after Track 2 staged!
        ],
    )?;
    let err = writer
        .commit_job_from_reader(
            &mut journal,
            Cursor::new(bad_job1),
            &JobSpec {
                source_span_us: 80_000..240_000,
                source_fragments: vec!["seg-1-bad".into()],
                allow_gap_before: false,
            },
        )
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::IncompleteCoverage(_))
    ));
    // Main AND companion 1 must BOTH be rolled back cleanly (companion 1 truncated to 0).
    assert_eq!(fs::metadata(writer.path())?.len(), main_len);
    assert_eq!(
        fs::metadata(rec_dir.join("companion-video-2-und.mkv"))?.len(),
        0
    );
    assert!(journal.archive_stream("companion-video-2-und")?.is_none());

    // Retrying with complete coverage for both companions must succeed cleanly!
    let good_job1 = build_synthetic_mkv(
        &tracks_3,
        0,
        &[
            (1, 0, 0x80),
            (2, 0, 0x80),
            (3, 0, 0x80),
            (1, 40, 0x00),
            (2, 40, 0x00),
            (3, 40, 0x00),
            (1, 80, 0x00),
            (2, 80, 0x00),
            (3, 80, 0x00),
            (1, 120, 0x00),
            (2, 120, 0x00),
            (3, 120, 0x00),
        ],
    )?;
    let out = writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(good_job1),
        &JobSpec {
            source_span_us: 80_000..240_000,
            source_fragments: vec!["seg-1-good".into()],
            allow_gap_before: false,
        },
    )?;
    assert_eq!(out.companion_commits.len(), 2);
    Ok(())
}

#[test]
fn interior_audio_gap_within_job_is_rejected() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let (adts, bounds) = make_aac_adts(440, 1, 2)?;
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;

    // Obtain a real AV1+AAC Tracks header from FFmpeg.
    let m0 = work_dir.join("a0.m4a");
    wrap_adts_to_m4a(&adts[bounds[1]..bounds[46]], &m0)?;
    let sample_mkv = ffmpeg_svtav1_job_cmd(0, 24, 2, &[(&m0, 0.0, Some("eng"))], &[]).output()?;
    assert!(sample_mkv.status.success());
    let mut reader =
        ebml::EbmlStreamReader::new(Cursor::new(&sample_mkv.stdout), 1 << 20, 16 << 20);
    let _ = reader.read_ebml_and_segment()?;
    let mut buf = Vec::new();
    let mut tracks_body = Vec::new();
    let mut audio_blocks = Vec::new();
    while let Some(elem) = reader.next_segment_child(&mut buf)? {
        match elem {
            ebml::SegmentElement::Tracks => tracks_body = buf.clone(),
            ebml::SegmentElement::Cluster => {
                let (_, blocks) = ephemerad::archive::cluster::parse_cluster(&buf)?;
                for b in blocks {
                    if b.track_number == 2 {
                        audio_blocks.push(b);
                    }
                }
            }
            _ => {}
        }
    }
    assert_eq!(audio_blocks.len(), 45);

    // Build a 960 ms job with all 24 video frames, plus ONLY the first 10 and last 10
    // AAC packets (leaving a ~533 ms interior audio hole while still ending at 960 ms!).
    let mut synthetic_blocks: Vec<(u64, i16, u8)> = (0..24)
        .map(|i| (1u64, (i * 40) as i16, if i == 0 { 0x80 } else { 0x00 }))
        .collect();
    for b in audio_blocks
        .iter()
        .take(10)
        .chain(audio_blocks.iter().skip(35))
    {
        synthetic_blocks.push((2, b.local_pts_ticks as i16, 0x80));
    }
    let bad_stream = build_synthetic_mkv(&tracks_body, 0, &synthetic_blocks)?;

    for allow_gap_before in [false, true] {
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(bad_stream.clone()),
                &JobSpec {
                    source_span_us: 0..960_000,
                    source_fragments: vec!["interior-audio-gap".into()],
                    allow_gap_before,
                },
            )
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::AudioContinuity(_))
        ));
    }
    assert_eq!(writer.committed_bytes(), 0);
    Ok(())
}

#[test]
fn video_interior_coverage_checks_cfr_and_vfr_tracks() -> Result<()> {
    let dir = tempdir()?;

    // 1. CFR track (DefaultDuration = 40 ms): start + end frame spanning 2 minutes (missing interior).
    {
        let rec_dir = dir.path().join("cfr-sparse");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let tracks = video_track_entry(1, Some(40_000_000))?;
        let ebml_body = element_bytes(id::DOC_TYPE, b"matroska")?;
        let mut stream = element_bytes(id::EBML, &ebml_body)?;
        stream.extend_from_slice(&UNKNOWN_SEGMENT_HEADER);
        stream.extend(ephemerad::archive::cluster::encode_info(
            1_000_000, None, None, None,
        )?);
        stream.extend(element_bytes(id::TRACKS, &tracks)?);
        for (ts, flags) in [(0u64, 0x80u8), (119_960u64, 0x00u8)] {
            let mut cbody = uint_element(id::TIMESTAMP, ts)?;
            let mut b = vec![0x81, 0, 0, flags, 0xAA, 0xBB];
            b.push(0xCC);
            cbody.extend(element_bytes(id::SIMPLE_BLOCK, &b)?);
            stream.extend(element_bytes(id::CLUSTER, &cbody)?);
        }
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..120_000_000,
                    source_fragments: vec!["two-frames-2min".into()],
                    allow_gap_before: false,
                },
            )
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));
    }

    // 2. CFR track missing a single interior frame (80 ms gap inside 960 ms job).
    {
        let rec_dir = dir.path().join("cfr-one-missing");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let tracks = video_track_entry(1, Some(40_000_000))?;
        let blocks: Vec<(u64, i16, u8)> = (0..24)
            .filter(|&i| i != 12) // drop frame 12 at 480 ms -> 80 ms interior gap!
            .map(|i| (1, (i * 40) as i16, if i == 0 { 0x80 } else { 0x00 }))
            .collect();
        let stream = build_synthetic_mkv(&tracks, 0, &blocks)?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..960_000,
                    source_fragments: vec!["missing-frame-12".into()],
                    allow_gap_before: false,
                },
            )
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));
    }

    // 3. VFR track (no DefaultDuration) with explicit BlockDuration leaving a 400 ms hole -> rejected.
    //    Then VFR track with B-frame decode reordering continuously covering 960 ms -> accepted!
    {
        let rec_dir = dir.path().join("vfr");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let vfr_tracks = video_track_entry(1, None)?;

        let vfr_hole = build_synthetic_block_groups_mkv(
            &vfr_tracks,
            0,
            &[(1, 0, true, Some(200)), (1, 600, false, Some(360))],
        )?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(vfr_hole),
                &JobSpec {
                    source_span_us: 0..960_000,
                    source_fragments: vec!["vfr-hole".into()],
                    allow_gap_before: false,
                },
            )
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));

        // Decode order reordered (0, 600, 300), presentation order continuous: [0..300), [300..600), [600..960).
        let vfr_good = build_synthetic_block_groups_mkv(
            &vfr_tracks,
            0,
            &[
                (1, 0, true, Some(300)),
                (1, 600, false, Some(360)),
                (1, 300, false, Some(300)),
            ],
        )?;
        let out = writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(vfr_good),
            &JobSpec {
                source_span_us: 0..960_000,
                source_fragments: vec!["vfr-good".into()],
                allow_gap_before: false,
            },
        )?;
        assert_eq!(out.cluster_count, 1);
    }
    Ok(())
}

#[test]
fn directory_entries_synced_on_new_main_and_companion_commits() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let tracks_v1 = video_track_entry(1, Some(40_000_000))?;
    let mut tracks_v1_v2 = tracks_v1.clone();
    tracks_v1_v2.extend(video_track_entry(2, Some(40_000_000))?);

    let mut writer = ArchiveWriter::open(
        &mut journal,
        ArchiveConfig {
            late_track_policy: LateTrackPolicy::IsolateCompanion,
            ..ArchiveConfig::default()
        },
    )?;
    assert_eq!(writer.dir_sync_count(), 0);

    // Job 0 creates archive.mkv -> must sync directory before commit.
    let job0 = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job0),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    assert_eq!(writer.dir_sync_count(), 1);

    // Job 1 appends to existing archive.mkv -> no new directory entry, count stays 1.
    let job1 = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job1),
        &JobSpec {
            source_span_us: 80_000..160_000,
            source_fragments: vec!["seg-1".into()],
            allow_gap_before: false,
        },
    )?;
    assert_eq!(writer.dir_sync_count(), 1);

    // Job 2 creates a brand-new companion MKV -> must sync directory before commit!
    let job2 = build_synthetic_mkv(
        &tracks_v1_v2,
        0,
        &[(1, 0, 0x80), (2, 0, 0x80), (1, 40, 0x00), (2, 40, 0x00)],
    )?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job2),
        &JobSpec {
            source_span_us: 160_000..240_000,
            source_fragments: vec!["seg-2".into()],
            allow_gap_before: false,
        },
    )?;
    assert_eq!(writer.dir_sync_count(), 2);
    Ok(())
}

#[test]
fn companion_video_enforces_independent_start_and_coverage() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let tracks_v1 = video_track_entry(1, Some(40_000_000))?;
    let mut tracks_v1_v2 = tracks_v1.clone();
    tracks_v1_v2.extend(video_track_entry(2, Some(40_000_000))?);

    let mut writer = ArchiveWriter::open(
        &mut journal,
        ArchiveConfig {
            late_track_policy: LateTrackPolicy::IsolateCompanion,
            ..ArchiveConfig::default()
        },
    )?;
    let job0 = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job0),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    let main_len = writer.committed_bytes();
    let spec1 = JobSpec {
        source_span_us: 80_000..240_000, // 160 ms = 4 frames @ 40 ms
        source_fragments: vec!["seg-1".into()],
        allow_gap_before: false,
    };

    // 1. Companion video starts with a non-keyframe -> NotIndependentStart.
    let non_kf = build_synthetic_mkv(
        &tracks_v1_v2,
        0,
        &[
            (1, 0, 0x80),
            (2, 0, 0x00), // dependent P-frame!
            (1, 40, 0x00),
            (2, 40, 0x00),
            (1, 80, 0x00),
            (2, 80, 0x00),
            (1, 120, 0x00),
            (2, 120, 0x00),
        ],
    )?;
    let err = writer
        .commit_job_from_reader(&mut journal, Cursor::new(non_kf), &spec1)
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::NotIndependentStart(_))
    ));
    assert_eq!(fs::metadata(writer.path())?.len(), main_len);

    // 2. Companion video has open-GOP frame presenting before its keyframe -> NotIndependentStart.
    let open_gop = build_synthetic_mkv(
        &tracks_v1_v2,
        100,
        &[
            (1, 0, 0x80),
            (2, 0, 0x80),
            (2, -40, 0x00), // presents before keyframe!
            (1, 40, 0x00),
            (1, 80, 0x00),
            (1, 120, 0x00),
        ],
    )?;
    let err = writer
        .commit_job_from_reader(&mut journal, Cursor::new(open_gop), &spec1)
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::NotIndependentStart(_))
    ));

    // 3. Companion video has incomplete coverage (only 1 keyframe for 160 ms) -> IncompleteCoverage.
    let short_comp = build_synthetic_mkv(
        &tracks_v1_v2,
        0,
        &[
            (1, 0, 0x80),
            (2, 0, 0x80),
            (1, 40, 0x00),
            (1, 80, 0x00),
            (1, 120, 0x00),
        ],
    )?;
    let err = writer
        .commit_job_from_reader(&mut journal, Cursor::new(short_comp), &spec1)
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::IncompleteCoverage(_))
    ));
    assert_eq!(fs::metadata(writer.path())?.len(), main_len);

    // 4. Valid independent companion video with full 4-frame coverage commits cleanly!
    let valid_comp = build_synthetic_mkv(
        &tracks_v1_v2,
        0,
        &[
            (1, 0, 0x80),
            (2, 0, 0x80),
            (1, 40, 0x00),
            (2, 40, 0x00),
            (1, 80, 0x00),
            (2, 80, 0x00),
            (1, 120, 0x00),
            (2, 120, 0x00),
        ],
    )?;
    let out = writer.commit_job_from_reader(&mut journal, Cursor::new(valid_comp), &spec1)?;
    assert_eq!(out.companion_commits.len(), 1);
    assert_eq!(out.companion_commits[0].cues_recorded, 1);
    writer.finalize(&mut journal, &FinalizeOptions::default())?;
    let mut comp_w = ArchiveWriter::open_stream(
        &mut journal,
        &out.companion_commits[0].stream,
        &out.companion_commits[0].file_name,
        ArchiveConfig::default(),
    )?;
    comp_w.finalize(&mut journal, &FinalizeOptions::default())?;
    verify_mkv_file(&mut File::open(comp_w.path())?)?;
    Ok(())
}

#[test]
fn failed_finalize_recovers_before_subsequent_append_and_reopen() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let tracks = video_track_entry(1, Some(40_000_000))?;
    let job_bytes = build_synthetic_mkv(&tracks, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;

    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job_bytes.clone()),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;

    // Oversized title exceeds 4096-byte reserved front region -> finalize must fail cleanly.
    assert!(
        writer
            .finalize(
                &mut journal,
                &FinalizeOptions {
                    title: Some("T".repeat(5000)),
                    attachments: Vec::new(),
                    tags: Vec::new(),
                },
            )
            .is_err()
    );

    // Committing another job on the same writer and reopening must NOT fail due to stale TailAppended!
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job_bytes),
        &JobSpec {
            source_span_us: 80_000..160_000,
            source_fragments: vec!["seg-1".into()],
            allow_gap_before: false,
        },
    )?;
    drop(writer);

    let mut reopened = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    // Even if a TailAppended state were somehow pending on disk, appending must be blocked.
    let cbytes = reopened.committed_bytes();
    journal.set_archive_header_journal(
        &ephemerad::recording::ArchiveHeaderJournal {
            stream: "main".into(),
            phase: ephemerad::recording::ArchiveHeaderPhase::TailAppended,
            tail_offset: cbytes,
            final_bytes: cbytes + 64,
        },
        false,
    )?;
    let blocked_job = build_synthetic_mkv(&tracks, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    assert!(
        reopened
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(blocked_job),
                &JobSpec {
                    source_span_us: 160_000..240_000,
                    source_fragments: vec!["seg-blocked".into()],
                    allow_gap_before: false,
                },
            )
            .is_err()
    );
    drop(reopened);

    // Reopening recovers TailAppended back to Idle so finalize succeeds cleanly.
    let mut reopened = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    let report = reopened.finalize(&mut journal, &FinalizeOptions::default())?;
    assert_eq!(fs::metadata(reopened.path())?.len(), report.final_bytes);
    verify_mkv_file(&mut File::open(reopened.path())?)?;
    Ok(())
}

#[test]
fn retry_finalize_after_failed_large_attachment_leaves_no_stale_tail_bytes() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("rec");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let tracks = video_track_entry(1, Some(40_000_000))?;
    let job_bytes = build_synthetic_mkv(&tracks, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;

    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(job_bytes),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;

    // First finalize attempt includes a large 8 KiB attachment AND an oversized title that fails.
    assert!(
        writer
            .finalize(
                &mut journal,
                &FinalizeOptions {
                    title: Some("X".repeat(5000)),
                    attachments: vec![AttachmentSpec {
                        name: "big.bin".into(),
                        media_type: "application/octet-stream".into(),
                        description: None,
                        data: vec![0xAB; 8192],
                    }],
                    tags: Vec::new(),
                },
            )
            .is_err()
    );

    // Also append stale tail bytes past committed_bytes to confirm finalize truncates them too.
    {
        let mut stale = OpenOptions::new().append(true).open(writer.path())?;
        stale.write_all(&[0xCD; 8192])?;
        stale.sync_all()?;
    }

    // Retry finalize WITHOUT the large attachment -> file length must equal report.final_bytes exactly!
    let report = writer.finalize(&mut journal, &FinalizeOptions::default())?;
    assert_eq!(
        fs::metadata(writer.path())?.len(),
        report.final_bytes,
        "stale tail bytes remained past finalized Segment end"
    );
    verify_mkv_file(&mut File::open(writer.path())?)?;

    // Retention ownership check must also agree with the exact on-disk archive size.
    drop(writer);
    drop(journal);
    ephemerad::recording::finish_recording(&rec_dir, &test_recording().broadcast, START_UTC + 10)?;
    let owned = ephemerad::recording::owned_recording(
        &rec_dir,
        &test_recording().broadcast,
        START_UTC + 10,
    )?;
    assert_eq!(owned.archives["archive.mkv"], report.final_bytes);
    Ok(())
}

#[test]
fn multi_video_initial_layout_validates_every_video_track() -> Result<()> {
    let dir = tempdir()?;
    let mut tracks_2v = video_track_entry(1, Some(40_000_000))?;
    tracks_2v.extend(video_track_entry(2, Some(40_000_000))?);
    let spec = JobSpec {
        source_span_us: 0..160_000, // 4 frames @ 40 ms
        source_fragments: vec!["multi-v".into()],
        allow_gap_before: false,
    };

    // 1. Complete primary video track #1 + ZERO frames on secondary video track #2 -> must fail!
    {
        let rec_dir = dir.path().join("missing-v2");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let stream = build_synthetic_mkv(
            &tracks_2v,
            0,
            &[(1, 0, 0x80), (1, 40, 0x00), (1, 80, 0x00), (1, 120, 0x00)],
        )?;
        assert!(
            writer
                .commit_job_from_reader(&mut journal, Cursor::new(stream), &spec)
                .is_err(),
            "secondary video track with zero frames must be rejected"
        );
    }

    // 2. Complete primary track #1 + secondary track #2 starting with a dependent frame -> must fail!
    {
        let rec_dir = dir.path().join("dependent-v2");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let stream = build_synthetic_mkv(
            &tracks_2v,
            0,
            &[
                (1, 0, 0x80),
                (2, 0, 0x00), // non-keyframe start!
                (1, 40, 0x00),
                (2, 40, 0x00),
                (1, 80, 0x00),
                (2, 80, 0x00),
                (1, 120, 0x00),
                (2, 120, 0x00),
            ],
        )?;
        let err = writer
            .commit_job_from_reader(&mut journal, Cursor::new(stream), &spec)
            .expect_err("secondary video track starting with dependent frame must be rejected");
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::NotIndependentStart(_))
        ));
    }

    // 3. Complete primary track #1 + secondary track #2 missing interior frames -> must fail!
    {
        let rec_dir = dir.path().join("short-v2");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let stream = build_synthetic_mkv(
            &tracks_2v,
            0,
            &[
                (1, 0, 0x80),
                (2, 0, 0x80),
                (1, 40, 0x00),
                (1, 80, 0x00),
                (1, 120, 0x00),
            ],
        )?;
        let err = writer
            .commit_job_from_reader(&mut journal, Cursor::new(stream), &spec)
            .expect_err("secondary video track with incomplete coverage must be rejected");
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));
    }

    // 4. Both video tracks have independent keyframe starts and complete 4-frame coverage -> succeeds!
    {
        let rec_dir = dir.path().join("valid-2v");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let stream = build_synthetic_mkv(
            &tracks_2v,
            0,
            &[
                (1, 0, 0x80),
                (2, 0, 0x80),
                (1, 40, 0x00),
                (2, 40, 0x00),
                (1, 80, 0x00),
                (2, 80, 0x00),
                (1, 120, 0x00),
                (2, 120, 0x00),
            ],
        )?;
        let out = writer.commit_job_from_reader(&mut journal, Cursor::new(stream), &spec)?;
        assert_eq!(out.cluster_count, 1);

        // The next secondary keyframe would duplicate the previous frame at 120 ms.
        let mut blocks = Vec::new();
        for i in 0..4 {
            blocks.push((1, 40 + i * 40, 0x80));
            blocks.push((2, i * 40, 0x80));
        }
        let stream = build_synthetic_mkv(&tracks_2v, 0, &blocks)?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 160_000..320_000,
                    source_fragments: vec!["overlap".into()],
                    allow_gap_before: false,
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("before job start"));
    }
    Ok(())
}

fn audio_track_entry(
    track_number: u64,
    codec_id: &str,
    sample_rate: f64,
    channels: u64,
    bit_depth: Option<u64>,
    default_duration_ns: Option<u64>,
    codec_delay_ns: Option<u64>,
) -> Result<Vec<u8>> {
    let mut ainfo = uint_element(id::CHANNELS, channels)?;
    ainfo.extend(ebml::float64_element(id::SAMPLING_FREQUENCY, sample_rate));
    if let Some(bd) = bit_depth {
        ainfo.extend(uint_element(id::BIT_DEPTH, bd)?);
    }
    let mut entry = uint_element(id::TRACK_NUMBER, track_number)?;
    entry.extend(uint_element(id::TRACK_UID, track_number)?);
    entry.extend(uint_element(id::TRACK_TYPE, 2)?);
    entry.extend(element_bytes(id::CODEC_ID, codec_id.as_bytes())?);
    if let Some(dur) = default_duration_ns {
        entry.extend(uint_element(id::DEFAULT_DURATION, dur)?);
    }
    if let Some(delay) = codec_delay_ns {
        entry.extend(uint_element(id::CODEC_DELAY, delay)?);
    }
    entry.extend(element_bytes(id::AUDIO, &ainfo)?);
    element_bytes(id::TRACK_ENTRY, &entry)
}

fn build_synthetic_mkv_with_payloads(
    tracks_body: &[u8],
    cluster_ts: u64,
    blocks: &[(u64, i16, u8, &[u8])],
) -> Result<Vec<u8>> {
    let ebml_body = element_bytes(id::DOC_TYPE, b"matroska")?;
    let mut out = element_bytes(id::EBML, &ebml_body)?;
    out.extend_from_slice(&UNKNOWN_SEGMENT_HEADER);
    out.extend(ephemerad::archive::cluster::encode_info(
        1_000_000, None, None, None,
    )?);
    out.extend(element_bytes(id::TRACKS, tracks_body)?);
    let mut cbody = uint_element(id::TIMESTAMP, cluster_ts)?;
    for &(track, rel, flags, payload) in blocks {
        let mut b = Vec::new();
        ebml::push_vint(&mut b, track)?;
        b.extend_from_slice(&rel.to_be_bytes());
        b.push(flags);
        b.extend_from_slice(payload);
        cbody.extend(element_bytes(id::SIMPLE_BLOCK, &b)?);
    }
    out.extend(element_bytes(id::CLUSTER, &cbody)?);
    Ok(out)
}

#[test]
fn cross_recording_journal_is_rejected_on_stage_commit_and_finalize() -> Result<()> {
    let dir = tempdir()?;
    let rec_a = dir.path().join("rec-a");
    let rec_b = dir.path().join("rec-b");
    let mut journal_a = Journal::create(&rec_a, test_recording())?;
    let mut other_rec = test_recording();
    other_rec.broadcast.id = "archive-test-2".into();
    let mut journal_b = Journal::create(&rec_b, other_rec)?;

    let tracks = video_track_entry(1, Some(40_000_000))?;
    let job0 = build_synthetic_mkv(&tracks, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    let spec0 = JobSpec {
        source_span_us: 0..80_000,
        source_fragments: vec!["seg-0".into()],
        allow_gap_before: false,
    };

    let mut writer_a = ArchiveWriter::open(&mut journal_a, ArchiveConfig::default())?;

    // 1. Passing recording B's journal to stage_job_from_reader on writer_a must fail.
    assert!(
        writer_a
            .stage_job_from_reader(&mut journal_b, Cursor::new(job0.clone()), &spec0)
            .is_err(),
        "stage_job_from_reader must reject a journal belonging to another recording"
    );

    // 2. Stage with journal_a, then attempt commit_staged with journal_b -> must fail!
    let staged = writer_a.stage_job_from_reader(&mut journal_a, Cursor::new(job0), &spec0)?;
    assert!(
        writer_a.commit_staged(&mut journal_b, staged).is_err(),
        "commit_staged must reject a journal belonging to another recording"
    );
    assert!(
        journal_b.archive_streams()?.is_empty(),
        "recording B's journal must not receive recording A's archive checkpoint"
    );
    // Cleanly recover/commit on recording A.
    writer_a.discard_pending_stage()?;
    let job0_retry = build_synthetic_mkv(&tracks, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    writer_a.commit_job_from_reader(&mut journal_a, Cursor::new(job0_retry), &spec0)?;

    // 3. Passing recording B's journal to finalize on writer_a must fail.
    assert!(
        writer_a
            .finalize(&mut journal_b, &FinalizeOptions::default())
            .is_err(),
        "finalize must reject a journal belonging to another recording"
    );
    assert!(journal_b.archive_streams()?.is_empty());
    Ok(())
}

#[test]
fn aligned_video_job_requires_both_boundary_frames() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    let mut tracks = video_track_entry(1, Some(40_000_000))?;
    tracks.extend(video_track_entry(2, Some(40_000_000))?);
    for missing in [0, 24] {
        let mut blocks = Vec::new();
        for i in 0..25 {
            blocks.push((1, i * 40, 0x80));
            if i != missing {
                blocks.push((2, i * 40, 0x80));
            }
        }
        let stream = build_synthetic_mkv(&tracks, 0, &blocks)?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..1_000_000,
                    source_fragments: vec!["short".into()],
                    allow_gap_before: false,
                },
            )
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));
    }
    Ok(())
}

#[test]
fn video_frame_at_or_beyond_job_exclusive_end_is_rejected() -> Result<()> {
    let dir = tempdir()?;
    let tracks_1v = video_track_entry(1, Some(40_000_000))?;
    let spec_1s = JobSpec {
        source_span_us: 0..1_000_000, // 1000 ms exclusive end -> valid 25 fps frames are 0..=960
        source_fragments: vec!["seg-0".into()],
        allow_gap_before: false,
    };

    // 1. Base video track with 26 frames at 0, 40, ..., 960, 1000 ms -> overlaps next job at 1000 ms!
    {
        let rec_dir = dir.path().join("base-overlap");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let blocks: Vec<(u64, i16, u8)> = (0..=25)
            .map(|i| (1, (i * 40) as i16, if i == 0 { 0x80 } else { 0x00 }))
            .collect();
        let stream = build_synthetic_mkv(&tracks_1v, 0, &blocks)?;
        let err = writer
            .commit_job_from_reader(&mut journal, Cursor::new(stream), &spec_1s)
            .expect_err("26-frame 1000 ms job with frame at 1000 ms must be rejected");
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));
    }

    // 2. Companion video track with a frame at 1000 ms (job exclusive end) -> must also be rejected!
    {
        let rec_dir = dir.path().join("companion-overlap");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(
            &mut journal,
            ArchiveConfig {
                late_track_policy: LateTrackPolicy::IsolateCompanion,
                ..ArchiveConfig::default()
            },
        )?;
        let job0_blocks: Vec<(u64, i16, u8)> = (0..25)
            .map(|i| (1, (i * 40) as i16, if i == 0 { 0x80 } else { 0x00 }))
            .collect();
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(build_synthetic_mkv(&tracks_1v, 0, &job0_blocks)?),
            &spec_1s,
        )?;

        let mut tracks_2v = tracks_1v.clone();
        tracks_2v.extend(video_track_entry(2, Some(40_000_000))?);
        let mut job1_blocks: Vec<(u64, i16, u8)> = (0..25)
            .map(|i| (1, (i * 40) as i16, if i == 0 { 0x80 } else { 0x00 }))
            .collect();
        for i in 0..=25 {
            job1_blocks.push((2, (i * 40) as i16, if i == 0 { 0x80 } else { 0x00 }));
        }
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(build_synthetic_mkv(&tracks_2v, 0, &job1_blocks)?),
                &JobSpec {
                    source_span_us: 1_000_000..2_000_000,
                    source_fragments: vec!["seg-1".into()],
                    allow_gap_before: false,
                },
            )
            .expect_err("companion video frame at exclusive end 1000 ms must be rejected");
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));
    }
    Ok(())
}

#[test]
fn late_first_audio_packet_near_job_end_is_rejected() -> Result<()> {
    let dir = tempdir()?;
    let mut tracks_av = video_track_entry(1, Some(40_000_000))?;
    tracks_av.extend(audio_track_entry(
        2,
        "A_AAC",
        48_000.0,
        1,
        Some(16),
        Some(21_333_333),
        None,
    )?);

    // 1. Base audio track: complete 1s video (0..=960 ms) + ONE AAC packet at 980 ms!
    {
        let rec_dir = dir.path().join("late-base-audio");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let mut blocks: Vec<(u64, i16, u8)> = (0..25)
            .map(|i| (1, (i * 40) as i16, if i == 0 { 0x80 } else { 0x00 }))
            .collect();
        blocks.push((2, 980, 0x80)); // 980 ms leading gap!
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(build_synthetic_mkv(&tracks_av, 0, &blocks)?),
                &JobSpec {
                    source_span_us: 0..1_000_000,
                    source_fragments: vec!["late-audio".into()],
                    allow_gap_before: false,
                },
            )
            .expect_err("single audio packet at 980 ms in 1s job must be rejected");
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::AudioContinuity(_))
        ));
    }

    // 2. Late companion audio track starting with ONE AAC packet at 980 ms -> must also fail!
    {
        let rec_dir = dir.path().join("late-comp-audio");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let tracks_v = video_track_entry(1, Some(40_000_000))?;
        let mut writer = ArchiveWriter::open(
            &mut journal,
            ArchiveConfig {
                late_track_policy: LateTrackPolicy::IsolateCompanion,
                ..ArchiveConfig::default()
            },
        )?;
        let vblocks: Vec<(u64, i16, u8)> = (0..25)
            .map(|i| (1, (i * 40) as i16, if i == 0 { 0x80 } else { 0x00 }))
            .collect();
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(build_synthetic_mkv(&tracks_v, 0, &vblocks)?),
            &JobSpec {
                source_span_us: 0..1_000_000,
                source_fragments: vec!["seg-0".into()],
                allow_gap_before: false,
            },
        )?;
        let mut job1_blocks = vblocks;
        job1_blocks.push((2, 980, 0x80)); // 980 ms leading gap on companion!
        for start in [1_000_000, 3_000_000] {
            let err = writer
                .commit_job_from_reader(
                    &mut journal,
                    Cursor::new(build_synthetic_mkv(&tracks_av, 0, &job1_blocks)?),
                    &JobSpec {
                        source_span_us: start..start + 1_000_000,
                        source_fragments: vec!["seg-1".into()],
                        allow_gap_before: start > 1_000_000,
                    },
                )
                .expect_err("companion audio starting at 980 ms in 1s job must be rejected");
            assert!(matches!(
                err.downcast_ref::<ArchiveError>(),
                Some(ArchiveError::AudioContinuity(_))
            ));
        }
    }
    Ok(())
}

#[test]
fn short_pcm_packets_bound_both_edges_of_the_job() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
    let mut tracks = video_track_entry(1, Some(40_000_000))?;
    tracks.extend(audio_track_entry(
        2,
        "A_PCM/INT/LIT",
        48_000.0,
        1,
        Some(16),
        None,
        None,
    )?);
    let pcm = [0x55; 240 * 2]; // 5 ms per packet
    for packets in [0..11, 5..16, 0..16] {
        let complete = packets.len() == 16;
        let mut blocks = vec![(1, 0, 0x80, &[1][..]), (1, 40, 0, &[2][..])];
        blocks.extend(packets.map(|n| (2, n * 5, 0x80, &pcm[..])));
        let stream = build_synthetic_mkv_with_payloads(&tracks, 0, &blocks)?;
        let result = writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(stream),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["pcm".into()],
                allow_gap_before: false,
            },
        );
        if complete {
            result?;
        } else {
            assert!(result.is_err());
            assert!(journal.archive_jobs("main")?.is_empty());
        }
    }
    Ok(())
}

#[test]
fn pcm_audio_derives_coverage_and_unknown_audio_duration_is_rejected() -> Result<()> {
    let dir = tempdir()?;
    let v_payload = [0xDEu8, 0xAD, 0xBE, 0xEF];
    let pcm_20ms = vec![0x55u8; 960 * 2]; // 960 samples @ 48 kHz mono 16-bit = 20 ms

    // 1. PCM SimpleBlock without DefaultDuration: single 20 ms packet in 1s job -> must fail!
    let mut tracks_pcm = video_track_entry(1, Some(40_000_000))?;
    tracks_pcm.extend(audio_track_entry(
        2,
        "A_PCM/INT/LIT",
        48_000.0,
        1,
        Some(16),
        None,
        None,
    )?);
    {
        let rec_dir = dir.path().join("pcm-short");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let mut blocks: Vec<(u64, i16, u8, &[u8])> = (0..25)
            .map(|i| {
                (
                    1,
                    (i * 40) as i16,
                    if i == 0 { 0x80 } else { 0x00 },
                    &v_payload[..],
                )
            })
            .collect();
        blocks.push((2, 0, 0x80, &pcm_20ms));
        let stream = build_synthetic_mkv_with_payloads(&tracks_pcm, 0, &blocks)?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..1_000_000,
                    source_fragments: vec!["pcm-short".into()],
                    allow_gap_before: false,
                },
            )
            .expect_err("single 20 ms PCM packet must not pass a 1s job");
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));
    }

    // A later valid endpoint cannot establish continuity for a malformed packet.
    {
        let mut journal = Journal::create(&dir.path().join("pcm-malformed"), test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let mut blocks: Vec<_> = (0..25).map(|i| (1, i * 40, 0x80, &v_payload[..])).collect();
        blocks.extend([(2, 0, 0x80, &[0x55][..]), (2, 980, 0x80, &pcm_20ms[..])]);
        let stream = build_synthetic_mkv_with_payloads(&tracks_pcm, 0, &blocks)?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..1_000_000,
                    source_fragments: vec!["malformed".into()],
                    allow_gap_before: false,
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("unknown packet duration"));
    }

    {
        let mut journal = Journal::create(&dir.path().join("pcm-overrun"), test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let mut blocks: Vec<_> = (0..25).map(|i| (1, i * 40, 0x80, &v_payload[..])).collect();
        blocks.extend((0..100).map(|i| (2, i * 20, 0x80, &pcm_20ms[..])));
        let stream = build_synthetic_mkv_with_payloads(&tracks_pcm, 0, &blocks)?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..1_000_000,
                    source_fragments: vec!["overrun".into()],
                    allow_gap_before: false,
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("beyond job end"));
    }

    // 2. Full 1s PCM without DefaultDuration (50 x 20 ms packets) -> derives coverage and succeeds!
    {
        let rec_dir = dir.path().join("pcm-full");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let mut blocks: Vec<(u64, i16, u8, &[u8])> = (0..25)
            .map(|i| {
                (
                    1,
                    (i * 40) as i16,
                    if i == 0 { 0x80 } else { 0x00 },
                    &v_payload[..],
                )
            })
            .collect();
        for k in 0..50 {
            blocks.push((2, (k * 20) as i16, 0x80, &pcm_20ms));
        }
        let stream = build_synthetic_mkv_with_payloads(&tracks_pcm, 0, &blocks)?;
        let out = writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(stream),
            &JobSpec {
                source_span_us: 0..1_000_000,
                source_fragments: vec!["pcm-full".into()],
                allow_gap_before: false,
            },
        )?;
        assert_eq!(out.cluster_count, 1);
    }

    // 3. Unknown audio codec without DefaultDuration or BlockDuration -> cannot establish coverage -> fail!
    {
        let mut tracks_unk = video_track_entry(1, Some(40_000_000))?;
        tracks_unk.extend(audio_track_entry(
            2,
            "A_UNKNOWN_CUSTOM",
            48_000.0,
            1,
            None,
            None,
            None,
        )?);
        let rec_dir = dir.path().join("unk-audio");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let mut blocks: Vec<(u64, i16, u8, &[u8])> = (0..25)
            .map(|i| {
                (
                    1,
                    (i * 40) as i16,
                    if i == 0 { 0x80 } else { 0x00 },
                    &v_payload[..],
                )
            })
            .collect();
        blocks.push((2, 0, 0x80, &v_payload));
        let stream = build_synthetic_mkv_with_payloads(&tracks_unk, 0, &blocks)?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..1_000_000,
                    source_fragments: vec!["unk-audio".into()],
                    allow_gap_before: false,
                },
            )
            .expect_err("audio track whose packet duration cannot be established must be rejected");
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::AudioContinuity(_))
        ));
    }
    Ok(())
}

#[test]
fn aborted_new_companion_intent_reconciles_before_completion() -> Result<()> {
    let dir = tempdir()?;
    let tracks_v1 = video_track_entry(1, Some(40_000_000))?;
    let mut tracks_v1_v2 = tracks_v1.clone();
    tracks_v1_v2.extend(video_track_entry(2, Some(40_000_000))?);

    // 1. Abort staged companion job, retry without optional companion, finalize & finish.
    {
        let rec_dir = dir.path().join("retry-without-companion");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(
            &mut journal,
            ArchiveConfig {
                late_track_policy: LateTrackPolicy::IsolateCompanion,
                ..ArchiveConfig::default()
            },
        )?;
        let job0 = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(job0),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["seg-0".into()],
                allow_gap_before: false,
            },
        )?;

        let job1_with_comp = build_synthetic_mkv(
            &tracks_v1_v2,
            0,
            &[(1, 0, 0x80), (2, 0, 0x80), (1, 40, 0x00), (2, 40, 0x00)],
        )?;
        let spec1 = JobSpec {
            source_span_us: 80_000..160_000,
            source_fragments: vec!["seg-1".into()],
            allow_gap_before: false,
        };
        let staged =
            writer.stage_job_from_reader(&mut journal, Cursor::new(job1_with_comp), &spec1)?;
        writer.abort_staged(staged)?;

        let job1_main_only = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
        writer.commit_job_from_reader(&mut journal, Cursor::new(job1_main_only), &spec1)?;
        let report = writer.finalize(&mut journal, &FinalizeOptions::default())?;
        drop(writer);
        drop(journal);

        ephemerad::recording::finish_recording(
            &rec_dir,
            &test_recording().broadcast,
            START_UTC + 20,
        )?;
        let owned = ephemerad::recording::owned_recording(
            &rec_dir,
            &test_recording().broadcast,
            START_UTC + 20,
        )?;
        assert_eq!(owned.archives.len(), 1);
        assert_eq!(owned.archives["archive.mkv"], report.final_bytes);
        assert!(!rec_dir.join("companion-video-2-und.mkv").exists());
    }

    // 2. Abort staged companion on final job, then finalize directly with no further commits.
    {
        let rec_dir = dir.path().join("finalize-after-abort");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(
            &mut journal,
            ArchiveConfig {
                late_track_policy: LateTrackPolicy::IsolateCompanion,
                ..ArchiveConfig::default()
            },
        )?;
        let job0 = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(job0),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["seg-0".into()],
                allow_gap_before: false,
            },
        )?;
        let job1_with_comp = build_synthetic_mkv(
            &tracks_v1_v2,
            0,
            &[(1, 0, 0x80), (2, 0, 0x80), (1, 40, 0x00), (2, 40, 0x00)],
        )?;
        let staged = writer.stage_job_from_reader(
            &mut journal,
            Cursor::new(job1_with_comp),
            &JobSpec {
                source_span_us: 80_000..160_000,
                source_fragments: vec!["seg-1".into()],
                allow_gap_before: false,
            },
        )?;
        writer.abort_staged(staged)?;

        let report = writer.finalize(&mut journal, &FinalizeOptions::default())?;
        drop(writer);
        drop(journal);

        ephemerad::recording::finish_recording(
            &rec_dir,
            &test_recording().broadcast,
            START_UTC + 20,
        )?;
        let owned = ephemerad::recording::owned_recording(
            &rec_dir,
            &test_recording().broadcast,
            START_UTC + 20,
        )?;
        assert_eq!(owned.archives.len(), 1);
        assert_eq!(owned.archives["archive.mkv"], report.final_bytes);
        assert!(!rec_dir.join("companion-video-2-und.mkv").exists());
    }

    // 3. Abort staged companion and finish recording directly without finalizing.
    {
        let rec_dir = dir.path().join("finish-after-abort-without-finalize");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(
            &mut journal,
            ArchiveConfig {
                late_track_policy: LateTrackPolicy::IsolateCompanion,
                ..ArchiveConfig::default()
            },
        )?;
        let job0 = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(job0),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["seg-0".into()],
                allow_gap_before: false,
            },
        )?;
        let main_bytes = writer.committed_bytes();
        let job1_with_comp = build_synthetic_mkv(
            &tracks_v1_v2,
            0,
            &[(1, 0, 0x80), (2, 0, 0x80), (1, 40, 0x00), (2, 40, 0x00)],
        )?;
        let staged = writer.stage_job_from_reader(
            &mut journal,
            Cursor::new(job1_with_comp),
            &JobSpec {
                source_span_us: 80_000..160_000,
                source_fragments: vec!["seg-1".into()],
                allow_gap_before: false,
            },
        )?;
        writer.abort_staged(staged)?;
        assert!(!rec_dir.join("companion-video-2-und.mkv").exists());
        drop(writer);
        drop(journal);

        ephemerad::recording::finish_recording(
            &rec_dir,
            &test_recording().broadcast,
            START_UTC + 20,
        )?;
        let owned = ephemerad::recording::owned_recording(
            &rec_dir,
            &test_recording().broadcast,
            START_UTC + 20,
        )?;
        assert_eq!(owned.archives.len(), 1);
        assert_eq!(owned.archives["archive.mkv"], main_bytes);
    }

    // 4. Failed stage creating a new companion reconciles on main finalize, while a foreign
    //    replacement at the intent path is never unlinked and still blocks retention.
    {
        let rec_dir = dir.path().join("failed-stage-then-finalize");
        let mut journal = Journal::create(&rec_dir, test_recording())?;
        let mut writer = ArchiveWriter::open(
            &mut journal,
            ArchiveConfig {
                late_track_policy: LateTrackPolicy::IsolateCompanion,
                ..ArchiveConfig::default()
            },
        )?;
        let job0 = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(job0),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["seg-0".into()],
                allow_gap_before: false,
            },
        )?;
        let bad_comp = build_synthetic_mkv(&tracks_v1_v2, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
        assert!(
            writer
                .stage_job_from_reader(
                    &mut journal,
                    Cursor::new(bad_comp),
                    &JobSpec {
                        source_span_us: 80_000..160_000,
                        source_fragments: vec!["seg-1-bad".into()],
                        allow_gap_before: false,
                    },
                )
                .is_err()
        );
        writer.finalize(&mut journal, &FinalizeOptions::default())?;
        assert!(!rec_dir.join("companion-video-2-und.mkv").exists());
        assert!(journal.archive_intent("companion-video-2-und")?.is_none());
    }
    Ok(())
}

#[test]
fn returning_companion_track_preserves_timeline_alignment_and_duration() -> Result<()> {
    let dir = tempdir()?;
    let tracks_v1 = video_track_entry(1, Some(40_000_000))?;
    let mut tracks_with_companions = tracks_v1.clone();
    tracks_with_companions.extend(video_track_entry(2, Some(40_000_000))?);
    tracks_with_companions.extend(audio_track_entry(
        3,
        "A_PCM/INT/LIT",
        48_000.0,
        1,
        Some(16),
        None,
        None,
    )?);

    let v_payload = [0xDEu8, 0xAD, 0xBE, 0xEF];
    let pcm_20ms = vec![0x55u8; 960 * 2];

    let rec_dir = dir.path().join("returning-companion");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let cfg = ArchiveConfig {
        late_track_policy: LateTrackPolicy::IsolateCompanion,
        ..ArchiveConfig::default()
    };
    let mut writer = ArchiveWriter::open(&mut journal, cfg.clone())?;

    // Job 0 (0..80 ms): main only.
    let main_only = build_synthetic_mkv(&tracks_v1, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(main_only.clone()),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;

    let with_comp_blocks = [
        (1u64, 0i16, 0x80u8, &v_payload[..]),
        (2, 0, 0x80, &v_payload[..]),
        (3, 0, 0x80, &pcm_20ms[..]),
        (3, 20, 0x80, &pcm_20ms[..]),
        (1, 40, 0x00, &v_payload[..]),
        (2, 40, 0x00, &v_payload[..]),
        (3, 40, 0x80, &pcm_20ms[..]),
        (3, 60, 0x80, &pcm_20ms[..]),
    ];
    let with_companions =
        build_synthetic_mkv_with_payloads(&tracks_with_companions, 0, &with_comp_blocks)?;

    // Job 1 (80..160 ms): video + audio companions appear at companion ticks 0..80.
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(with_companions.clone()),
        &JobSpec {
            source_span_us: 80_000..160_000,
            source_fragments: vec!["seg-1".into()],
            allow_gap_before: false,
        },
    )?;

    // Job 2 (160..240 ms): companions disappear while main advances continuously.
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(main_only),
        &JobSpec {
            source_span_us: 160_000..240_000,
            source_fragments: vec!["seg-2".into()],
            allow_gap_before: false,
        },
    )?;

    // Job 3 (240..320 ms): companions return with allow_gap_before = false; must align at 160..240!
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(with_companions),
        &JobSpec {
            source_span_us: 240_000..320_000,
            source_fragments: vec!["seg-3".into()],
            allow_gap_before: false,
        },
    )?;

    writer.finalize(&mut journal, &FinalizeOptions::default())?;

    for (stream, file) in [
        ("companion-video-2-und", "companion-video-2-und.mkv"),
        ("companion-audio-3-und", "companion-audio-3-und.mkv"),
    ] {
        let jobs = journal.archive_jobs(stream)?;
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].archive_start_ticks, 0);
        assert_eq!(jobs[0].archive_end_ticks, 80);
        assert_eq!(jobs[1].archive_start_ticks, 160);
        assert_eq!(jobs[1].archive_end_ticks, 240);

        let mut comp_writer = ArchiveWriter::open_stream(&mut journal, stream, file, cfg.clone())?;
        comp_writer.finalize(&mut journal, &FinalizeOptions::default())?;
        let verified = verify_mkv_file(&mut File::open(comp_writer.path())?)?;
        assert_eq!(verified.duration_ticks, Some(240.0));
    }

    let mut v_stream = ebml::EbmlStreamReader::new(
        File::open(rec_dir.join("companion-video-2-und.mkv"))?,
        1 << 20,
        1 << 20,
    );
    let _ = v_stream.read_ebml_and_segment()?;
    let mut buf = Vec::new();
    let mut comp_v_pts = Vec::new();
    while let Some(elem) = v_stream.next_segment_child(&mut buf)? {
        if elem == ebml::SegmentElement::Cluster {
            let (_, blocks) = ephemerad::archive::cluster::parse_cluster(&buf)?;
            comp_v_pts.extend(blocks.into_iter().map(|b| b.local_pts_ticks));
        }
    }
    assert_eq!(comp_v_pts, vec![0, 40, 160, 200]);
    let comp_a_pts = probe_pts(
        &rec_dir.join("companion-audio-3-und.mkv"),
        "a:0",
        "packet=pts",
    )?;
    assert_eq!(comp_a_pts, vec![0, 20, 40, 60, 160, 180, 200, 220]);
    Ok(())
}

#[test]
fn swapped_audio_mix_names_or_roles_are_rejected_across_jobs() -> Result<()> {
    let dir = tempdir()?;
    let rec_dir = dir.path().join("swapped-mixes");
    let mut journal = Journal::create(&rec_dir, test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;

    let named_audio = |num: u64, name: &str| -> Result<Vec<u8>> {
        let base = audio_track_entry(num, "A_PCM/INT/LIT", 48_000.0, 1, Some(16), None, None)?;
        let mut out = mutate_track_field(&base, num, id::LANGUAGE, b"eng")?;
        out = mutate_track_field(&out, num, id::NAME, name.as_bytes())?;
        Ok(out)
    };

    let mut tracks_live_vod = video_track_entry(1, Some(40_000_000))?;
    tracks_live_vod.extend(named_audio(2, "live")?);
    tracks_live_vod.extend(named_audio(3, "vod")?);

    let mut tracks_vod_live = video_track_entry(1, Some(40_000_000))?;
    tracks_vod_live.extend(named_audio(2, "vod")?);
    tracks_vod_live.extend(named_audio(3, "live")?);

    let v_payload = [0xDEu8, 0xAD, 0xBE, 0xEF];
    let pcm_40ms = vec![0x11u8; 1920 * 2];
    let blocks = [
        (1u64, 0i16, 0x80u8, &v_payload[..]),
        (2, 0, 0x80, &pcm_40ms[..]),
        (3, 0, 0x80, &pcm_40ms[..]),
        (1, 40, 0x00, &v_payload[..]),
        (2, 40, 0x80, &pcm_40ms[..]),
        (3, 40, 0x80, &pcm_40ms[..]),
    ];

    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(build_synthetic_mkv_with_payloads(
            &tracks_live_vod,
            0,
            &blocks,
        )?),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;

    let err = writer
        .commit_job_from_reader(
            &mut journal,
            Cursor::new(build_synthetic_mkv_with_payloads(
                &tracks_vod_live,
                0,
                &blocks,
            )?),
            &JobSpec {
                source_span_us: 80_000..160_000,
                source_fragments: vec!["seg-1-swapped".into()],
                allow_gap_before: false,
            },
        )
        .expect_err("swapped 'live' and 'vod' audio track names must be rejected");
    assert!(matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::IncompatibleTracks(_))
    ));
    assert_eq!(journal.archive_jobs("main")?.len(), 1);

    // Also reject swapped Matroska role flags (e.g. FlagOriginal vs FlagCommentary) on unnamed tracks.
    let role_dir = dir.path().join("swapped-roles");
    let mut r_journal = Journal::create(&role_dir, test_recording())?;
    let mut r_writer = ArchiveWriter::open(&mut r_journal, ArchiveConfig::default())?;
    let role_audio = |num: u64, role_id: u32| -> Result<Vec<u8>> {
        let base = audio_track_entry(num, "A_PCM/INT/LIT", 48_000.0, 1, Some(16), None, None)?;
        let out = mutate_track_field(&base, num, id::LANGUAGE, b"eng")?;
        mutate_track_field(&out, num, role_id, &[1])
    };
    let mut tracks_orig_comm = video_track_entry(1, Some(40_000_000))?;
    tracks_orig_comm.extend(role_audio(2, id::FLAG_ORIGINAL)?);
    tracks_orig_comm.extend(role_audio(3, id::FLAG_COMMENTARY)?);
    let mut tracks_comm_orig = video_track_entry(1, Some(40_000_000))?;
    tracks_comm_orig.extend(role_audio(2, id::FLAG_COMMENTARY)?);
    tracks_comm_orig.extend(role_audio(3, id::FLAG_ORIGINAL)?);

    r_writer.commit_job_from_reader(
        &mut r_journal,
        Cursor::new(build_synthetic_mkv_with_payloads(
            &tracks_orig_comm,
            0,
            &blocks,
        )?),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["seg-0".into()],
            allow_gap_before: false,
        },
    )?;
    let role_err = r_writer
        .commit_job_from_reader(
            &mut r_journal,
            Cursor::new(build_synthetic_mkv_with_payloads(
                &tracks_comm_orig,
                0,
                &blocks,
            )?),
            &JobSpec {
                source_span_us: 80_000..160_000,
                source_fragments: vec!["seg-1".into()],
                allow_gap_before: false,
            },
        )
        .expect_err("swapped audio role flags must be rejected");
    assert!(matches!(
        role_err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::IncompatibleTracks(_))
    ));
    Ok(())
}

#[test]
fn leading_audio_start_bound_accounts_for_codec_delay_in_presentation_time() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), test_recording())?;
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;

    // 5 ms Opus packets (TOC 0x88: CELT FB 5 ms mono = 240 samples @ 48 kHz) with 6.5 ms CodecDelay.
    // A packet presenting at +0.5 ms has raw stored Matroska timestamp 0.5 + 6.5 = +7 ms!
    let mut tracks = video_track_entry(1, Some(40_000_000))?;
    tracks.extend(audio_track_entry(
        2,
        "A_OPUS",
        48_000.0,
        1,
        None,
        Some(5_000_000),
        Some(6_500_000),
    )?);
    let v_payload = [0xDEu8, 0xAD, 0xBE, 0xEF];
    let opus_5ms = [0x88u8, 0x01, 0x02];
    let mut blocks = vec![
        (1u64, 0i16, 0x80u8, &v_payload[..]),
        (1, 40, 0x00, &v_payload[..]),
    ];
    for i in 0..16 {
        blocks.push((2, 7 + i * 5, 0x80, &opus_5ms[..]));
    }
    let stream = build_synthetic_mkv_with_payloads(&tracks, 0, &blocks)?;
    writer.commit_job_from_reader(
        &mut journal,
        Cursor::new(stream),
        &JobSpec {
            source_span_us: 0..80_000,
            source_fragments: vec!["opus-5ms".into()],
            allow_gap_before: false,
        },
    )?;
    assert_eq!(journal.archive_jobs("main")?.len(), 1);
    Ok(())
}

#[test]
fn explicit_cfr_video_durations_and_vfr_tail_gaps_are_strictly_bounded() -> Result<()> {
    let dir = tempdir()?;

    // 1. CFR track (DefaultDuration = 40 ms) with explicit 5 ms BlockDuration at 0 and 40 ms at 40
    //    leaves a 35 ms uncovered interior hole [5..40) inside an 80 ms job -> must fail!
    {
        let mut journal = Journal::create(&dir.path().join("cfr-explicit-hole"), test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let cfr_tracks = video_track_entry(1, Some(40_000_000))?;
        let stream = build_synthetic_block_groups_mkv(
            &cfr_tracks,
            0,
            &[(1, 0, true, Some(5)), (1, 40, false, Some(40))],
        )?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..80_000,
                    source_fragments: vec!["cfr-hole".into()],
                    allow_gap_before: false,
                },
            )
            .expect_err("CFR job with explicit 5 ms interior BlockDuration hole must fail");
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));

        // Explicit 5 ms BlockDuration on the final frame of an 80 ms CFR job must also fail.
        let tail_short = build_synthetic_block_groups_mkv(
            &cfr_tracks,
            0,
            &[(1, 0, true, Some(40)), (1, 40, false, Some(5))],
        )?;
        let tail_err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(tail_short),
                &JobSpec {
                    source_span_us: 0..80_000,
                    source_fragments: vec!["cfr-tail-hole".into()],
                    allow_gap_before: false,
                },
            )
            .expect_err("CFR job with explicit 5 ms tail BlockDuration shortfall must fail");
        assert!(matches!(
            tail_err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));

        // Complete explicit 40 ms durations pass cleanly.
        let valid_cfr = build_synthetic_block_groups_mkv(
            &cfr_tracks,
            0,
            &[(1, 0, true, Some(40)), (1, 40, false, Some(40))],
        )?;
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(valid_cfr),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["cfr-ok".into()],
                allow_gap_before: false,
            },
        )?;
    }

    // 2. VFR track (no DefaultDuration) 1-second job with a single 500 ms BlockDuration at 0 -> must fail!
    {
        let mut journal = Journal::create(&dir.path().join("vfr-500ms-of-1s"), test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let vfr_tracks = video_track_entry(1, None)?;
        let stream = build_synthetic_block_groups_mkv(&vfr_tracks, 0, &[(1, 0, true, Some(500))])?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..1_000_000,
                    source_fragments: vec!["vfr-half".into()],
                    allow_gap_before: false,
                },
            )
            .expect_err("1s VFR job with only a single 500 ms block must fail");
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));

        // A genuinely complete 1000 ms explicit BlockDuration passes cleanly.
        let valid_vfr =
            build_synthetic_block_groups_mkv(&vfr_tracks, 0, &[(1, 0, true, Some(1000))])?;
        writer.commit_job_from_reader(
            &mut journal,
            Cursor::new(valid_vfr),
            &JobSpec {
                source_span_us: 0..1_000_000,
                source_fragments: vec!["vfr-full-1s".into()],
                allow_gap_before: false,
            },
        )?;
    }

    // 3. VFR SimpleBlock track (no DefaultDuration, no BlockDuration) 120 ms job with only
    //    two frames at 0 and 40 (missing final 80..120 ms frame) -> must fail!
    {
        let mut journal =
            Journal::create(&dir.path().join("vfr-missing-tail-frame"), test_recording())?;
        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default())?;
        let vfr_tracks = video_track_entry(1, None)?;
        let stream = build_synthetic_mkv(&vfr_tracks, 0, &[(1, 0, 0x80), (1, 40, 0x00)])?;
        let err = writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..120_000,
                    source_fragments: vec!["vfr-short-tail".into()],
                    allow_gap_before: false,
                },
            )
            .expect_err("120 ms VFR SimpleBlock job with only frames at 0 and 40 must fail");
        assert!(matches!(
            err.downcast_ref::<ArchiveError>(),
            Some(ArchiveError::IncompleteCoverage(_))
        ));
    }
    Ok(())
}
