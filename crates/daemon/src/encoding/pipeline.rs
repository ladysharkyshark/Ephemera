//! Streaming FFmpeg pipeline -> incremental `ArchiveWriter` consumer.
//!
//! Feeds verified MPEG-TS source segments one file at a time over OS pipes
//! with zero temporary or intermediate media files on disk:
//! 1. Demux/packet-window stage (`ffmpeg -c copy`): slices compressed video
//!    and audio packets to the exact half-open `[T_0, T_1)` PTS cut window
//!    and extracts AAC `AudioSpecificConfig` via `delay_moov` fragmented MP4.
//! 2. Archival encoder stage (`ffmpeg -c:v libsvtav1 -c:a copy`): runs at
//!    lowered OS scheduling priority (`nice`), preserves frame timestamps
//!    (`-copyts -fps_mode passthrough`), and streams bounded Matroska
//!    clusters directly into `ArchiveWriter::stage_job_from_reader`.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use ephemera_api::encoding::ArchivalProfile;
use ephemerad::{
    archive::{ArchiveConfig, ArchiveError, ArchiveWriter, CommitOutcome, LateTrackPolicy},
    recording::{AudioTrack, BroadcastId, Journal, PlannedEncodeJob, SourceFile, Video},
};
use iso_639::Language;

static FIFO_COUNTER: AtomicU64 = AtomicU64::new(1);

const PIPE_CHUNK_BYTES: usize = 64 * 1024;
const STDERR_LIMIT_BYTES: u64 = 16 * 1024;

pub(crate) fn archive_config() -> ArchiveConfig {
    ArchiveConfig {
        late_track_policy: LateTrackPolicy::IsolateCompanion,
        ..ArchiveConfig::default()
    }
}

/// Shared cancellation handle allowing `PATCH /encoding {"paused": true}` or
/// daemon shutdown to terminate an in-flight FFmpeg job immediately without
/// counting it as an encoder failure.
pub(crate) struct JobCancel {
    cancelled: AtomicBool,
    stage1: Mutex<Option<Child>>,
    stage2: Mutex<Option<Child>>,
}

impl JobCancel {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            stage1: Mutex::new(None),
            stage2: Mutex::new(None),
        })
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(child) = self.stage2.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
        if let Some(child) = self.stage1.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }

    fn attach(&self, p1: Child, p2: Child) -> bool {
        *self.stage1.lock().unwrap() = Some(p1);
        *self.stage2.lock().unwrap() = Some(p2);
        if self.is_cancelled() {
            self.cancel();
            return false;
        }
        true
    }

    fn wait_all(&self) -> (io::Result<ExitStatus>, io::Result<ExitStatus>) {
        // Wait without holding the mutex across blocking waits; `cancel()` only
        // calls `Child::kill()` on a still-stored handle, so poll or take cleanly.
        let wait_slot = |slot: &Mutex<Option<Child>>| -> io::Result<ExitStatus> {
            loop {
                {
                    let mut guard = slot.lock().unwrap();
                    let Some(child) = guard.as_mut() else {
                        return Err(io::Error::other("missing child handle"));
                    };
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            *guard = None;
                            return Ok(status);
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            *guard = None;
                            return Err(err);
                        }
                    }
                }
                thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        let s2 = wait_slot(&self.stage2);
        // Once stage2 has exited, ensure stage1 terminates promptly if still open.
        if let Some(child) = self.stage1.lock().unwrap().as_mut()
            && child.try_wait().ok().flatten().is_none()
            && self.is_cancelled()
        {
            let _ = child.kill();
        }
        let s1 = wait_slot(&self.stage1);
        (s1, s2)
    }
}

pub(crate) type ReadHook = Arc<dyn Fn(usize) + Send + Sync>;

struct BackpressureReader<R> {
    inner: R,
    cancel: Arc<JobCancel>,
    hook: Option<ReadHook>,
}

impl<R: Read> Read for BackpressureReader<R> {
    // Cancellation must not report `Interrupted`, which readers retry forever.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("encode job cancelled"));
        }
        let cap = buf.len().min(PIPE_CHUNK_BYTES);
        let n = self.inner.read(&mut buf[..cap])?;
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("encode job cancelled"));
        }
        if n > 0
            && let Some(hook) = &self.hook
        {
            hook(n);
        }
        Ok(n)
    }
}

pub(crate) enum JobOutcome {
    Committed {
        outcome: CommitOutcome,
        media_us: u64,
        wall_us: u64,
    },
    Cancelled,
    MarkedDegraded(String),
    PermanentFailure(String),
    RetryableFailure(String),
}

/// Recover any interrupted pre-checkpoint creation intents, torn headers, or
/// uncommitted tail bytes left on disk after an unclean shutdown.
pub(crate) fn recover_recording(directory: &Path, expected: &BroadcastId) -> Result<(), String> {
    let mut journal =
        Journal::open_archive(directory, expected).map_err(|e| sanitize_error(&e.to_string()))?;
    if journal
        .archive_stream("main")
        .map_err(|e| sanitize_error(&e.to_string()))?
        .is_some()
    {
        let writer = ArchiveWriter::open(&mut journal, archive_config())
            .map_err(|e| sanitize_error(&e.to_string()))?;
        drop(writer);
    }
    ArchiveWriter::reconcile_archive_intents(&mut journal)
        .map_err(|e| sanitize_error(&e.to_string()))?;
    Ok(())
}

fn apply_low_priority(child: &Child, nice_increment: i32) {
    if nice_increment <= 0 {
        return;
    }
    let pid = rustix::process::Pid::from_child(child);
    let base = rustix::process::getpriority_process(None).unwrap_or(0);
    let target = base.saturating_add(nice_increment).clamp(-20, 19);
    let _ = rustix::process::setpriority_process(Some(pid), target);
}

fn normalized_iso639(language: Option<&str>) -> Option<String> {
    let prefix = language?.split('-').next()?;
    if prefix.len() == 3 && prefix.bytes().all(|b| b.is_ascii_alphabetic()) {
        let lower = prefix.to_ascii_lowercase();
        if let Some(lang) = Language::from_str(&lower) {
            return lang
                .alpha3_t()
                .or_else(|| lang.alpha3_b())
                .map(str::to_owned);
        }
        return Some(lower);
    }
    let lang = Language::from_str(&prefix.to_ascii_lowercase())?;
    lang.alpha3_t()
        .or_else(|| lang.alpha3_b())
        .map(str::to_owned)
}

#[cfg(test)]
pub(crate) fn profile_video_args(
    profile: ArchivalProfile,
    video: &Video,
    max_workers: usize,
) -> Result<Vec<String>, String> {
    profile_video_args_with_preset(profile, video, max_workers, None)
}

fn profile_video_args_with_preset(
    profile: ArchivalProfile,
    video: &Video,
    max_workers: usize,
    preset_override: Option<&str>,
) -> Result<Vec<String>, String> {
    let fps = f64::from(video.fps_num) / f64::from(video.fps_den.max(1));
    let gop = ((2.0 * fps).round() as u32).clamp(2, 600);
    let multi = max_workers >= 2;

    let (default_preset, crf, svt_params) = match profile {
        ArchivalProfile::Balanced => ("8", "44", if multi { "mbr=5000:lp=3" } else { "mbr=5000" }),
        ArchivalProfile::Fast => ("9", "46", if multi { "mbr=5000:lp=3" } else { "mbr=5000" }),
        ArchivalProfile::Quality => ("8", "46", if multi { "tune=0:lp=3" } else { "tune=0" }),
        ArchivalProfile::Off => return Err("cannot encode with profile 'off'".into()),
    };
    let preset = preset_override.unwrap_or(default_preset);

    Ok(vec![
        "-c:v".into(),
        "libsvtav1".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-preset".into(),
        preset.into(),
        "-crf".into(),
        crf.into(),
        "-g".into(),
        gop.to_string(),
        "-svtav1-params".into(),
        svt_params.into(),
    ])
}

/// Zero-byte POSIX FIFOs used only when a broadcast has external separate-playlist
/// audio sidecars (`M > 0`). All bytes traverse kernel pipe buffers; nothing is
/// stored on disk and every FIFO is unlinked on drop.
struct FifoDir {
    dir: PathBuf,
    fifos: Vec<PathBuf>,
}

impl FifoDir {
    fn create(count: usize) -> io::Result<Self> {
        use rustix::fs::{FileType, Mode, mknodat};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let seq = FIFO_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ephemera-pipe-{}-{nonce}-{seq}",
            std::process::id()
        ));
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let dir_fd = File::open(&dir)?;
        let mut fifos = Vec::with_capacity(count);
        for idx in 0..count {
            let name = format!("audio-{idx}.fifo");
            if let Err(err) = mknodat(
                &dir_fd,
                name.as_str(),
                FileType::Fifo,
                Mode::RUSR | Mode::WUSR,
                0,
            ) {
                let _ = fs::remove_dir_all(&dir);
                return Err(err.into());
            }
            fifos.push(dir.join(name));
        }
        Ok(Self { dir, fifos })
    }
}

impl Drop for FifoDir {
    fn drop(&mut self) {
        for fifo in &self.fifos {
            let _ = fs::remove_file(fifo);
        }
        let _ = fs::remove_dir(&self.dir);
    }
}

fn stream_segments_to_writer<W: Write>(
    directory: &Path,
    files: &[SourceFile],
    lookahead: Option<&SourceFile>,
    mut out: W,
    cancel: &JobCancel,
) -> Result<(), String> {
    for file in files.iter().chain(lookahead) {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let bytes = file
            .read(directory)
            .map_err(|e| format!("source verification failed: {e}"))?;
        for chunk in bytes.chunks(PIPE_CHUNK_BYTES) {
            if cancel.is_cancelled() {
                return Ok(());
            }
            if let Err(err) = out.write_all(chunk) {
                if err.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(format!("source pipe write failed: {err}"));
            }
        }
    }
    let _ = out.flush();
    Ok(())
}

fn spawn_stderr_drain<R: Read + Send + 'static>(reader: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut captured = Vec::new();
        let mut r = reader;
        let _ = r
            .by_ref()
            .take(STDERR_LIMIT_BYTES)
            .read_to_end(&mut captured);
        let _ = io::copy(&mut r, &mut io::sink());
        captured
    })
}

fn scale_ticks(ticks: i64, from_rate: u32, to_rate: u32) -> i64 {
    if from_rate == to_rate {
        return ticks;
    }
    let num = i128::from(ticks) * i128::from(to_rate);
    let den = i128::from(from_rate.max(1));
    let rounded = if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    };
    i64::try_from(rounded).unwrap_or(ticks)
}

/// Remove host filesystem paths, URLs or multi-line noise before surfacing
/// technical failure summaries via `GET /encoding`.
pub(crate) fn sanitize_error(raw: &str) -> String {
    let mut clean = String::new();
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with("Svt[") {
            continue;
        }
        let mut tokens = Vec::new();
        for word in line.split_whitespace() {
            if word.contains("://") || word.starts_with('/') {
                tokens.push("<path>");
            } else {
                tokens.push(word);
            }
        }
        if !clean.is_empty() {
            clean.push_str("; ");
        }
        clean.push_str(&tokens.join(" "));
        if clean.len() >= 240 {
            clean.truncate(240);
            break;
        }
    }
    if clean.is_empty() {
        "encoder failed".into()
    } else {
        clean
    }
}

fn is_permanent_archive_error(err: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(
            ArchiveError::IncompatibleTracks(_)
                | ArchiveError::LateTracks { .. }
                | ArchiveError::AlreadyFinalized
        )
    )
}

fn is_video_coverage_error(err: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        err.downcast_ref::<ArchiveError>(),
        Some(ArchiveError::IncompleteCoverage(msg)) if msg.contains("video track")
    )
}

/// Pinpoint which source segment(s) in `planned.video_files` have dropped
/// frames or interior/boundary frame gaps and flag them `Quality::Degraded`
/// in `journal.sqlite3` so clean prefixes can commit and the archive holds
/// at the degraded interval for VOD repair. Marks nothing unless every segment
/// could be inspected, since a failed read or probe says nothing about frames.
fn mark_degraded_video_segments(
    journal: &mut Journal,
    directory: &Path,
    planned: &PlannedEncodeJob,
) -> usize {
    let fps = f64::from(planned.video.fps_num) / f64::from(planned.video.fps_den.max(1));
    let max_gap_ticks = 1.5 * f64::from(planned.ticks_per_second) / fps;
    let mut degraded = Vec::new();
    let mut prev_last_pts: Option<i64> = None;

    for vf in &planned.video_files {
        let Ok(bytes) = vf.read(directory) else {
            return 0;
        };
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "pipe",
                "-f",
                "mpegts",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts",
                "-of",
                "csv=p=0",
                "pipe:0",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .and_then(|mut child| {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(&bytes);
                }
                child.wait_with_output()
            });
        let Some(out) = probe.ok().filter(|out| out.status.success()) else {
            return 0;
        };
        let mut pts: Vec<i64> = std::str::from_utf8(&out.stdout)
            .unwrap_or("")
            .lines()
            .filter_map(|l| l.trim().parse::<i64>().ok())
            .collect();
        pts.sort_unstable();
        let seg_seconds = (vf.span.end - vf.span.start) as f64 / 1_000_000.0;
        if (pts.len() as f64 - seg_seconds * fps).abs() > 0.5
            || pts.windows(2).any(|w| (w[1] - w[0]) as f64 > max_gap_ticks)
            || prev_last_pts
                .zip(pts.first().copied())
                .is_some_and(|(prev, first)| (first - prev) as f64 > max_gap_ticks)
        {
            degraded.push(vf.span.start);
        }
        prev_last_pts = pts.last().copied();
    }

    if degraded.is_empty() {
        degraded.extend(planned.video_files.iter().map(|vf| vf.span.start));
    }
    let mut marked = 0usize;
    for start_us in degraded {
        if journal.mark_interval_degraded(start_us).unwrap_or(false) {
            marked += 1;
        }
    }
    marked
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_job(
    directory: &Path,
    expected: &BroadcastId,
    planned: &PlannedEncodeJob,
    profile: ArchivalProfile,
    max_workers: usize,
    nice: i32,
    ffmpeg_bin: &Path,
    cancel: Arc<JobCancel>,
    read_hook: Option<ReadHook>,
) -> JobOutcome {
    let first = execute_job_inner(
        directory,
        expected,
        planned,
        profile,
        max_workers,
        nice,
        ffmpeg_bin,
        cancel.clone(),
        read_hook.clone(),
        None,
    );
    // SVT-AV1 presets <= 8 and >= 9 emit slightly different `OBU_SEQUENCE_HEADER`
    // (`CodecPrivate`) bytes due to mini-GOP / SCC defaults. If an active archive
    // was started under the other preset family and the user changed profiles
    // mid-recording, keep the requested CRF/rate-cap while matching the locked
    // preset family so the growing MKV remains strictly compatible.
    if let JobOutcome::PermanentFailure(ref msg) = first
        && msg.contains("CodecPrivate")
        && !cancel.is_cancelled()
    {
        let fallback_preset = match profile {
            ArchivalProfile::Fast => Some("8"),
            ArchivalProfile::Balanced | ArchivalProfile::Quality => Some("9"),
            ArchivalProfile::Off => None,
        };
        if let Some(preset) = fallback_preset {
            return execute_job_inner(
                directory,
                expected,
                planned,
                profile,
                max_workers,
                nice,
                ffmpeg_bin,
                cancel,
                read_hook,
                Some(preset),
            );
        }
    }
    first
}

#[allow(clippy::too_many_arguments)]
fn execute_job_inner(
    directory: &Path,
    expected: &BroadcastId,
    planned: &PlannedEncodeJob,
    profile: ArchivalProfile,
    max_workers: usize,
    nice: i32,
    ffmpeg_bin: &Path,
    cancel: Arc<JobCancel>,
    read_hook: Option<ReadHook>,
    preset_override: Option<&str>,
) -> JobOutcome {
    if cancel.is_cancelled() {
        return JobOutcome::Cancelled;
    }
    let started = Instant::now();
    let video_args =
        match profile_video_args_with_preset(profile, &planned.video, max_workers, preset_override)
        {
            Ok(args) => args,
            Err(reason) => return JobOutcome::PermanentFailure(reason),
        };

    let mut journal = match Journal::open_archive(directory, expected) {
        Ok(j) => j,
        Err(err) => return JobOutcome::RetryableFailure(sanitize_error(&err.to_string())),
    };
    let _ = ArchiveWriter::reconcile_archive_intents(&mut journal);
    let mut writer = match ArchiveWriter::open(&mut journal, archive_config()) {
        Ok(w) => w,
        Err(err) => {
            let msg = sanitize_error(&err.to_string());
            return if is_permanent_archive_error(&*err) {
                JobOutcome::PermanentFailure(msg)
            } else {
                JobOutcome::RetryableFailure(msg)
            };
        }
    };

    let fifo_guard = if planned.separate_audio.is_empty() {
        None
    } else {
        match FifoDir::create(planned.separate_audio.len()) {
            Ok(g) => Some(g),
            Err(err) => {
                return JobOutcome::RetryableFailure(format!(
                    "failed to create audio pipe: {}",
                    sanitize_error(&err.to_string())
                ));
            }
        }
    };

    let t0 = planned.pts_window.start;
    let t1 = planned.pts_window.end;

    // Build stage 1 (`p1`): MPEG-TS packet windowing + AAC extradata extraction -> fMP4 pipe.
    let mut cmd1 = Command::new(ffmpeg_bin);
    cmd1.args(["-v", "error", "-nostdin"]);
    if fifo_guard.is_none() {
        cmd1.args(["-protocol_whitelist", "pipe"]);
    } else {
        cmd1.args(["-protocol_whitelist", "pipe,file"]);
    }
    cmd1.args(["-f", "mpegts", "-i", "pipe:0"]);

    if let Some(fifos) = &fifo_guard {
        for (sep, fifo_path) in planned.separate_audio.iter().zip(&fifos.fifos) {
            if sep.itsoffset_seconds.abs() >= 1e-7 {
                cmd1.args(["-itsoffset", &format!("{:.6}", sep.itsoffset_seconds)]);
            }
            cmd1.args(["-f", "mpegts", "-i"]);
            cmd1.arg(fifo_path);
        }
    }

    cmd1.args(["-map", "0:v:0"]);
    let mut all_audio: Vec<(&AudioTrack, u32)> = Vec::new();
    for (idx, track) in planned.muxed_audio.iter().enumerate() {
        cmd1.args(["-map", &format!("0:a:{idx}")]);
        all_audio.push((track, planned.ticks_per_second));
    }
    for (sep_idx, sep) in planned.separate_audio.iter().enumerate() {
        for (sub_idx, track) in sep.tracks.iter().enumerate() {
            cmd1.args(["-map", &format!("{}:a:{sub_idx}", sep_idx + 1)]);
            all_audio.push((track, sep.ticks_per_second));
        }
    }

    cmd1.args([
        "-map_metadata",
        "-1",
        "-c",
        "copy",
        "-copyts",
        "-avoid_negative_ts",
        "disabled",
    ]);
    if planned.audio_lookahead_file.is_some() {
        cmd1.args([
            "-bsf:v:0",
            &format!("noise=drop=lt(pts\\,{t0})+gte(pts\\,{t1})"),
        ]);
    }
    for (out_idx, &(track, track_ticks)) in all_audio.iter().enumerate() {
        let a_t0 = scale_ticks(t0, planned.ticks_per_second, track_ticks);
        let a_t1 = scale_ticks(t1, planned.ticks_per_second, track_ticks);
        let bsf = if track.codec.eq_ignore_ascii_case("aac") {
            format!("noise=drop=lt(pts\\,{a_t0})+gte(pts\\,{a_t1}),aac_adtstoasc")
        } else {
            format!("noise=drop=lt(pts\\,{a_t0})+gte(pts\\,{a_t1})")
        };
        cmd1.args([&format!("-bsf:a:{out_idx}"), &bsf]);
    }
    cmd1.args([
        "-f",
        "mp4",
        "-movflags",
        "delay_moov+frag_keyframe+default_base_moof+skip_trailer",
        "pipe:1",
    ]);

    let mut p1 = match cmd1
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            return JobOutcome::RetryableFailure(format!(
                "could not spawn ffmpeg demuxer: {}",
                sanitize_error(&err.to_string())
            ));
        }
    };
    apply_low_priority(&p1, nice);

    let p1_stdin = p1.stdin.take().unwrap();
    let p1_stdout = p1.stdout.take().unwrap();
    let p1_stderr = p1.stderr.take().unwrap();

    // Build stage 2 (`p2`): SVT-AV1 archival encoder -> streaming Matroska stdout.
    let mut cmd2 = Command::new(ffmpeg_bin);
    cmd2.args([
        "-v",
        "error",
        "-nostdin",
        "-protocol_whitelist",
        "pipe",
        "-f",
        "mp4",
        "-i",
        "pipe:0",
        "-map",
        "0:v:0",
    ]);
    for out_idx in 0..all_audio.len() {
        cmd2.args(["-map", &format!("0:a:{out_idx}")]);
    }
    cmd2.args([
        "-map_metadata",
        "-1",
        "-copyts",
        "-fps_mode",
        "passthrough",
        "-c:a",
        "copy",
    ]);
    for (out_idx, &(track, _)) in all_audio.iter().enumerate() {
        cmd2.args([
            &format!("-metadata:s:a:{out_idx}"),
            &format!("title={}", track.id),
        ]);
        if let Some(code) = normalized_iso639(track.language.as_deref()) {
            cmd2.args([
                &format!("-metadata:s:a:{out_idx}"),
                &format!("language={code}"),
            ]);
        }
        let disp = if out_idx == 0 { "default" } else { "0" };
        cmd2.args([&format!("-disposition:a:{out_idx}"), disp]);
    }
    cmd2.args(&video_args);
    cmd2.args([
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
        "pipe:1",
    ]);

    let mut p2 = match cmd2
        .stdin(Stdio::from(p1_stdout))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            let _ = p1.kill();
            let _ = p1.wait();
            return JobOutcome::RetryableFailure(format!(
                "could not spawn ffmpeg encoder: {}",
                sanitize_error(&err.to_string())
            ));
        }
    };
    apply_low_priority(&p2, nice);
    // Close our copy of the pipe between the stages, so the demuxer exits if
    // the encoder dies.
    drop(cmd2);

    let p2_stdout = p2.stdout.take().unwrap();
    let p2_stderr = p2.stderr.take().unwrap();

    if !cancel.attach(p1, p2) {
        let _ = cancel.wait_all();
        return JobOutcome::Cancelled;
    }

    let err1_task = spawn_stderr_drain(p1_stderr);
    let err2_task = spawn_stderr_drain(p2_stderr);

    // Stream verified video segments one file at a time (bounded <= 16 MiB RAM).
    let rec_dir = directory.to_path_buf();
    let video_files = planned.video_files.clone();
    let lookahead = planned.audio_lookahead_file.clone();
    let feeder_cancel = cancel.clone();
    let main_feeder = thread::spawn(move || {
        stream_segments_to_writer(
            &rec_dir,
            &video_files,
            lookahead.as_ref(),
            p1_stdin,
            &feeder_cancel,
        )
    });

    // Stream any external separate-playlist audio segments through their FIFOs.
    let mut sep_feeders = Vec::new();
    if let Some(fifos) = &fifo_guard {
        for (sep, fifo_path) in planned.separate_audio.iter().zip(&fifos.fifos) {
            let rec_dir = directory.to_path_buf();
            let files = sep.files.clone();
            let fifo = fifo_path.clone();
            let sep_cancel = cancel.clone();
            sep_feeders.push(thread::spawn(move || -> Result<(), String> {
                let writer = match File::options().write(true).open(&fifo) {
                    Ok(f) => f,
                    Err(err) => return Err(format!("audio pipe open failed: {err}")),
                };
                stream_segments_to_writer(&rec_dir, &files, None, writer, &sep_cancel)
            }));
        }
    }

    let reader = BackpressureReader {
        inner: p2_stdout,
        cancel: cancel.clone(),
        hook: read_hook,
    };
    let stage_result = writer.stage_job_from_reader(&mut journal, reader, &planned.job_spec);

    // Short video is only evidence of dropped frames if both processes finished
    // cleanly, so let them exit on their own to learn their real status.
    let video_short = stage_result
        .as_ref()
        .is_err_and(|err| is_video_coverage_error(&**err));
    if (stage_result.is_err() && !video_short) || cancel.is_cancelled() {
        // Ensure upstream children unblock and exit promptly when the consumer stops early.
        if let Some(child) = cancel.stage2.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
        if let Some(child) = cancel.stage1.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }

    let feeder_res = main_feeder
        .join()
        .unwrap_or_else(|_| Err("source feeder panicked".into()));
    let mut sep_err: Option<String> = None;
    for handle in sep_feeders {
        if let Ok(Err(e)) = handle.join()
            && sep_err.is_none()
        {
            sep_err = Some(e);
        }
    }

    let (status1, status2) = cancel.wait_all();
    let stderr1 = err1_task.join().unwrap_or_default();
    let stderr2 = err2_task.join().unwrap_or_default();
    drop(fifo_guard);

    if cancel.is_cancelled() {
        if let Ok(staged) = stage_result {
            let _ = writer.abort_staged(staged);
        }
        let _ = ArchiveWriter::reconcile_archive_intents(&mut journal);
        return JobOutcome::Cancelled;
    }

    let staged = match stage_result {
        Ok(staged) => staged,
        Err(err) => {
            let _ = ArchiveWriter::reconcile_archive_intents(&mut journal);
            let mut detail = sanitize_error(&err.to_string());
            let s2_msg = sanitize_error(&String::from_utf8_lossy(&stderr2));
            let s1_msg = sanitize_error(&String::from_utf8_lossy(&stderr1));
            if !stderr2.is_empty() {
                detail = format!("{detail} ({s2_msg})");
            } else if !stderr1.is_empty() {
                detail = format!("{detail} ({s1_msg})");
            } else if let Err(feed_err) = &feeder_res {
                detail = format!("{detail} ({})", sanitize_error(feed_err));
            }
            let inputs_complete = feeder_res.is_ok()
                && sep_err.is_none()
                && matches!(&status1, Ok(s) if s.success())
                && matches!(&status2, Ok(s) if s.success());
            if video_short
                && inputs_complete
                && mark_degraded_video_segments(&mut journal, directory, planned) > 0
            {
                return JobOutcome::MarkedDegraded(detail);
            }
            return if is_permanent_archive_error(&*err) {
                JobOutcome::PermanentFailure(detail)
            } else {
                JobOutcome::RetryableFailure(detail)
            };
        }
    };

    // Abort staged media before committing if any upstream stage or exit status failed.
    let abort_with =
        |writer: &mut ArchiveWriter, journal: &mut Journal, staged, reason: String| -> JobOutcome {
            let _ = writer.abort_staged(staged);
            let _ = ArchiveWriter::reconcile_archive_intents(journal);
            JobOutcome::RetryableFailure(sanitize_error(&reason))
        };

    if let Err(feed_err) = feeder_res {
        return abort_with(&mut writer, &mut journal, staged, feed_err);
    }
    if let Some(err) = sep_err {
        return abort_with(&mut writer, &mut journal, staged, err);
    }
    match status1 {
        Ok(s) if s.success() => {}
        Ok(s) => {
            let msg = String::from_utf8_lossy(&stderr1);
            return abort_with(
                &mut writer,
                &mut journal,
                staged,
                format!("ffmpeg demuxer exited with {s}: {}", msg.trim()),
            );
        }
        Err(err) => {
            return abort_with(
                &mut writer,
                &mut journal,
                staged,
                format!("ffmpeg demuxer wait failed: {err}"),
            );
        }
    }
    match status2 {
        Ok(s) if s.success() => {}
        Ok(s) => {
            let msg = String::from_utf8_lossy(&stderr2);
            return abort_with(
                &mut writer,
                &mut journal,
                staged,
                format!("ffmpeg encoder exited with {s}: {}", msg.trim()),
            );
        }
        Err(err) => {
            return abort_with(
                &mut writer,
                &mut journal,
                staged,
                format!("ffmpeg encoder wait failed: {err}"),
            );
        }
    }

    match writer.commit_staged(&mut journal, staged) {
        Ok(outcome) => {
            let media_us = u64::try_from(
                planned.job_spec.source_span_us.end - planned.job_spec.source_span_us.start,
            )
            .unwrap_or(0);
            let wall_us = u64::try_from(started.elapsed().as_micros())
                .unwrap_or(1)
                .max(1);
            JobOutcome::Committed {
                outcome,
                media_us,
                wall_us,
            }
        }
        Err(err) => {
            let _ = ArchiveWriter::reconcile_archive_intents(&mut journal);
            let msg = sanitize_error(&err.to_string());
            if is_permanent_archive_error(&*err) {
                JobOutcome::PermanentFailure(msg)
            } else {
                JobOutcome::RetryableFailure(msg)
            }
        }
    }
}
