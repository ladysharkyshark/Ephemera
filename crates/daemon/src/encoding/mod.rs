//! Background archival encoding scheduler.
//!
//! Groups verified source fragments at ~2-minute random-access boundaries,
//! schedules low-priority FFmpeg jobs round-robin across recordings within a
//! bounded worker pool, yields disk headroom to live capture, recovers
//! interrupted jobs on startup, and reports throughput, pending hours,
//! failures and retries over HTTP.

mod pipeline;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    io,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State as AxumState, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use ephemera_api::encoding::{
    ActiveEncodeJob, ArchivalProfile, EncodingEdit, EncodingStatus, RecordingEncodeState,
    RecordingEncodeStatus,
};
use ephemerad::recording::{
    BroadcastId, NextEncodeJob, PlannedEncodeJob, RecordingEncodePlan, inspect_encoding_recording,
};
use jiff::Timestamp;
use serde::Deserialize;
use tokio::{
    sync::{Notify, mpsc, watch},
    task::{self, JoinSet},
};

use crate::{
    kick,
    storage::{EncodeWriting, Storage},
    subscriptions::Snapshot,
};

use self::pipeline::{JobCancel, JobOutcome, ReadHook};

const MAX_WORKERS_LIMIT: usize = 16;
const MIN_TARGET_JOB_SECONDS: u64 = 2;
const MAX_TARGET_JOB_SECONDS: u64 = 3600;
const MAX_NICE: i32 = 19;
const DEFAULT_RETRY_BASE: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(300);
const DEFAULT_MAX_RETRIES: u32 = 5;

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Policy {
    pub default_profile: ArchivalProfile,
    pub profiles: BTreeMap<String, ArchivalProfile>,
    pub max_workers: usize,
    pub target_job_seconds: u64,
    pub nice: i32,
    pub paused: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            default_profile: ArchivalProfile::Balanced,
            profiles: BTreeMap::new(),
            max_workers: 1,
            target_job_seconds: 120,
            nice: 10,
            paused: false,
        }
    }
}

struct ActiveEntry {
    info: ActiveEncodeJob,
    cancel: Arc<JobCancel>,
}

#[derive(Default)]
struct RecordingHistory {
    last_scheduled_seq: u64,
    failed_span_start_us: Option<i64>,
    consecutive_failures: u32,
    total_failures: u64,
    total_retries: u64,
    retry_not_before: Option<Instant>,
    blocked: bool,
    last_error: Option<String>,
}

impl RecordingHistory {
    fn clear_backoff(&mut self) {
        self.consecutive_failures = 0;
        self.failed_span_start_us = None;
        self.retry_not_before = None;
        self.blocked = false;
    }
}

struct State {
    paused: bool,
    paused_low_space: bool,
    default_profile: ArchivalProfile,
    channel_profiles: BTreeMap<String, ArchivalProfile>,
    max_workers: usize,
    target_job_seconds: u64,
    nice: i32,
    ffmpeg_bin: PathBuf,
    retry_base: Duration,
    max_retries: u32,
    read_hook: Option<ReadHook>,
    completed_jobs: u64,
    encoded_media_us: u64,
    encode_wall_us: u64,
    last_job_realtime_factor: Option<f64>,
    encoded_bytes_written: u64,
    failed_jobs: u64,
    retried_jobs: u64,
    round_robin_seq: u64,
    active: BTreeMap<String, ActiveEntry>,
    history: BTreeMap<String, RecordingHistory>,
}

impl State {
    fn effective_profile(&self, channel: Option<&str>) -> ArchivalProfile {
        channel
            .and_then(|slug| self.channel_profiles.get(slug).copied())
            .unwrap_or(self.default_profile)
    }
}

struct FinishedJob {
    broadcast_id: String,
    span_start_us: i64,
    outcome: JobOutcome,
}

struct CandidateJob {
    broadcast_id: String,
    directory: PathBuf,
    channel: Option<String>,
    profile: ArchivalProfile,
    planned: Box<PlannedEncodeJob>,
}

pub(crate) struct Encoding {
    storage: Arc<Storage>,
    state: Mutex<State>,
    wake: Notify,
}

impl Encoding {
    pub fn new(storage: Arc<Storage>, policy: Policy) -> io::Result<Arc<Self>> {
        if !(1..=MAX_WORKERS_LIMIT).contains(&policy.max_workers) {
            return Err(io::Error::other(
                "invalid encoding max_workers (expected 1..=16)",
            ));
        }
        if !(MIN_TARGET_JOB_SECONDS..=MAX_TARGET_JOB_SECONDS).contains(&policy.target_job_seconds) {
            return Err(io::Error::other(
                "invalid encoding target_job_seconds (expected 2..=3600)",
            ));
        }
        if !(0..=MAX_NICE).contains(&policy.nice) {
            return Err(io::Error::other(
                "invalid encoding nice priority (expected 0..=19)",
            ));
        }
        if policy
            .profiles
            .keys()
            .any(|slug| !kick::valid_slug(slug) || slug != &slug.to_ascii_lowercase())
        {
            return Err(io::Error::other("invalid channel in encoding profiles"));
        }

        Ok(Arc::new(Self {
            storage,
            state: Mutex::new(State {
                paused: policy.paused,
                paused_low_space: false,
                default_profile: policy.default_profile,
                channel_profiles: policy.profiles,
                max_workers: policy.max_workers,
                target_job_seconds: policy.target_job_seconds,
                nice: policy.nice,
                ffmpeg_bin: PathBuf::from("ffmpeg"),
                retry_base: DEFAULT_RETRY_BASE,
                max_retries: DEFAULT_MAX_RETRIES,
                read_hook: None,
                completed_jobs: 0,
                encoded_media_us: 0,
                encode_wall_us: 0,
                last_job_realtime_factor: None,
                encoded_bytes_written: 0,
                failed_jobs: 0,
                retried_jobs: 0,
                round_robin_seq: 0,
                active: BTreeMap::new(),
                history: BTreeMap::new(),
            }),
            wake: Notify::new(),
        }))
    }

    #[cfg(test)]
    pub fn disabled(storage: Arc<Storage>) -> Arc<Self> {
        Self::new(
            storage,
            Policy {
                default_profile: ArchivalProfile::Off,
                paused: true,
                ..Policy::default()
            },
        )
        .unwrap()
    }

    #[cfg(test)]
    pub fn set_ffmpeg_bin(&self, path: impl Into<PathBuf>) {
        self.state.lock().unwrap().ffmpeg_bin = path.into();
        self.notify();
    }

    #[cfg(test)]
    pub fn set_retry_timing(&self, base: Duration, max_retries: u32) {
        let mut state = self.state.lock().unwrap();
        state.retry_base = base;
        state.max_retries = max_retries.max(1);
        drop(state);
        self.notify();
    }

    #[cfg(test)]
    pub fn set_read_hook(&self, hook: Option<ReadHook>) {
        self.state.lock().unwrap().read_hook = hook;
    }

    pub fn notify(&self) {
        self.wake.notify_one();
    }

    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/encoding", get(get_status).patch(patch_encoding))
            .layer(DefaultBodyLimit::max(4096))
            .with_state(self)
    }

    fn scan_recordings(
        &self,
        target_job_us: i64,
        recover: bool,
    ) -> io::Result<Vec<(String, PathBuf, RecordingEncodePlan)>> {
        let platform = self.storage.root.join("kick");
        let media_dev = match self.storage.root.metadata() {
            Ok(_) => match platform.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Ok(pm) if pm.is_dir() => pm.dev(),
                _ => return Ok(Vec::new()),
            },
            Err(e) => return Err(e),
        };

        let mut plans = Vec::new();
        for entry in platform.read_dir()? {
            let Ok(entry) = entry else { continue };
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if id.starts_with(".retired-") || !kick::valid_broadcast_id(&id) {
                continue;
            }
            let dir = entry.path();
            if !dir
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir() && m.dev() == media_dev)
                || !dir
                    .join("journal.sqlite3")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.dev() == media_dev)
                || !dir
                    .join("source")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_dir() && m.dev() == media_dev)
            {
                continue;
            }
            let expected = BroadcastId {
                platform: "kick".into(),
                id: id.clone(),
            };
            let Ok(mut plan) = inspect_encoding_recording(&dir, &expected, target_job_us) else {
                continue;
            };
            if recover && plan.needs_recovery {
                let is_active = self.state.lock().unwrap().active.contains_key(&id);
                if !is_active
                    && pipeline::recover_recording(&dir, &expected).is_ok()
                    && let Ok(refreshed) =
                        inspect_encoding_recording(&dir, &expected, target_job_us)
                {
                    plan = refreshed;
                }
            }
            plans.push((id, dir, plan));
        }
        plans.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(plans)
    }

    pub fn status(&self) -> io::Result<EncodingStatus> {
        let target_job_us = {
            let s = self.state.lock().unwrap();
            i64::try_from(s.target_job_seconds)
                .unwrap_or(120)
                .saturating_mul(1_000_000)
        };
        let scanned = self.scan_recordings(target_job_us, false)?;
        let now = Instant::now();
        let state = self.state.lock().unwrap();

        let mut total_pending_us = 0u64;
        let mut ready_jobs = 0usize;
        let mut recordings = Vec::with_capacity(scanned.len());

        for (id, _, plan) in scanned {
            let profile = state.effective_profile(plan.channel.as_deref());
            let hist = state.history.get(&id);
            let active = state.active.contains_key(&id);

            let retry_remaining = hist
                .and_then(|h| h.retry_not_before)
                .and_then(|until| until.checked_duration_since(now))
                .map(|d| d.as_millis().div_ceil(1000) as u64)
                .filter(|&s| s > 0);
            let is_blocked = hist.is_some_and(|h| h.blocked);

            let rec_state = if plan.next == NextEncodeJob::Finalized {
                RecordingEncodeState::Finalized
            } else if active {
                RecordingEncodeState::Encoding
            } else if profile == ArchivalProfile::Off {
                RecordingEncodeState::Off
            } else if is_blocked {
                RecordingEncodeState::Blocked
            } else if retry_remaining.is_some() {
                RecordingEncodeState::Retrying
            } else {
                match &plan.next {
                    NextEncodeJob::Ready(_) => RecordingEncodeState::Queued,
                    NextEncodeJob::WaitingForBoundary => RecordingEncodeState::WaitingForBoundary,
                    NextEncodeJob::HeldAtGap => RecordingEncodeState::HeldAtGap,
                    NextEncodeJob::HeldDegraded => RecordingEncodeState::HeldDegraded,
                    NextEncodeJob::Idle => RecordingEncodeState::Idle,
                    NextEncodeJob::Finalized => RecordingEncodeState::Finalized,
                }
            };

            let rec_pending_us = if profile == ArchivalProfile::Off
                || matches!(rec_state, RecordingEncodeState::Finalized)
            {
                0
            } else {
                plan.pending_media_us
            };
            total_pending_us = total_pending_us.saturating_add(rec_pending_us);
            if rec_state == RecordingEncodeState::Queued {
                ready_jobs += 1;
            }

            recordings.push(RecordingEncodeStatus {
                broadcast_id: id,
                channel: plan.channel,
                profile,
                state: rec_state,
                committed_jobs: plan.committed_jobs,
                committed_end_us: plan.committed_end_us,
                archive_bytes: plan.archive_bytes,
                pending_media_us: rec_pending_us,
                consecutive_failures: hist.map_or(0, |h| h.consecutive_failures),
                total_failures: hist.map_or(0, |h| h.total_failures),
                total_retries: hist.map_or(0, |h| h.total_retries),
                retry_after_seconds: retry_remaining,
                last_error: hist.and_then(|h| h.last_error.clone()),
            });
        }

        let realtime_factor = (state.encode_wall_us > 0)
            .then(|| state.encoded_media_us as f64 / state.encode_wall_us as f64);

        Ok(EncodingStatus {
            paused: state.paused,
            paused_low_space: state.paused_low_space,
            default_profile: state.default_profile,
            channel_profiles: state.channel_profiles.clone(),
            max_workers: state.max_workers,
            active_workers: state.active.len(),
            target_job_seconds: state.target_job_seconds,
            nice: state.nice,
            completed_jobs: state.completed_jobs,
            encoded_media_us: state.encoded_media_us,
            encode_wall_us: state.encode_wall_us,
            realtime_factor,
            last_job_realtime_factor: state.last_job_realtime_factor,
            encoded_bytes_written: state.encoded_bytes_written,
            pending_media_us: total_pending_us,
            pending_hours: total_pending_us as f64 / 3_600_000_000.0,
            ready_jobs,
            failed_jobs: state.failed_jobs,
            retried_jobs: state.retried_jobs,
            active_jobs: state.active.values().map(|e| e.info.clone()).collect(),
            recordings,
        })
    }

    fn apply_edit(&self, edit: EncodingEdit) -> Result<(), &'static str> {
        if let Some(workers) = edit.max_workers
            && !(1..=MAX_WORKERS_LIMIT).contains(&workers)
        {
            return Err("expected max_workers between 1 and 16");
        }
        if let Some(profiles) = &edit.channel_profiles
            && profiles
                .keys()
                .any(|slug| !kick::valid_slug(slug) || slug != &slug.to_ascii_lowercase())
        {
            return Err("expected canonical Kick channel slugs");
        }

        let mut state = self.state.lock().unwrap();
        if let Some(workers) = edit.max_workers {
            state.max_workers = workers;
        }
        if let Some(default_profile) = edit.default_profile {
            state.default_profile = default_profile;
            for h in state.history.values_mut() {
                h.clear_backoff();
            }
        }
        if let Some(profiles) = edit.channel_profiles {
            for (slug, value) in profiles {
                match value {
                    Some(profile) => {
                        state.channel_profiles.insert(slug, profile);
                    }
                    None => {
                        state.channel_profiles.remove(&slug);
                    }
                }
            }
            for h in state.history.values_mut() {
                h.clear_backoff();
            }
        }
        // Cancel any active jobs whose effective profile was switched to `Off`.
        let to_cancel_off: Vec<Arc<JobCancel>> = state
            .active
            .values()
            .filter(|entry| {
                state.effective_profile(entry.info.channel.as_deref()) == ArchivalProfile::Off
            })
            .map(|entry| entry.cancel.clone())
            .collect();
        for cancel in to_cancel_off {
            cancel.cancel();
        }

        if let Some(paused) = edit.paused {
            state.paused = paused;
            if paused {
                state.paused_low_space = false;
                for entry in state.active.values() {
                    entry.cancel.cancel();
                }
            } else {
                for h in state.history.values_mut() {
                    h.clear_backoff();
                }
            }
        }
        drop(state);
        self.notify();
        Ok(())
    }

    fn record_completion(&self, finished: FinishedJob) {
        let mut state = self.state.lock().unwrap();
        state.active.remove(&finished.broadcast_id);

        match finished.outcome {
            JobOutcome::Committed {
                outcome,
                media_us,
                wall_us,
            } => {
                state.completed_jobs = state.completed_jobs.saturating_add(1);
                state.encoded_media_us = state.encoded_media_us.saturating_add(media_us);
                state.encode_wall_us = state.encode_wall_us.saturating_add(wall_us);
                state.last_job_realtime_factor = Some(media_us as f64 / wall_us.max(1) as f64);
                state.encoded_bytes_written = state
                    .encoded_bytes_written
                    .saturating_add(outcome.stats.total_bytes_written());
                if let Some(hist) = state.history.get_mut(&finished.broadcast_id) {
                    hist.clear_backoff();
                    hist.last_error = None;
                }
            }
            JobOutcome::Cancelled => {
                // Clean cancellation on pause/shutdown/profile=off: leave retry history intact.
            }
            JobOutcome::MarkedDegraded(reason) => {
                let hist = state
                    .history
                    .entry(finished.broadcast_id.clone())
                    .or_default();
                hist.clear_backoff();
                hist.last_error = Some(reason);
            }
            JobOutcome::PermanentFailure(reason) => {
                state.failed_jobs = state.failed_jobs.saturating_add(1);
                let hist = state
                    .history
                    .entry(finished.broadcast_id.clone())
                    .or_default();
                hist.total_failures = hist.total_failures.saturating_add(1);
                hist.consecutive_failures = hist.consecutive_failures.saturating_add(1);
                hist.failed_span_start_us = Some(finished.span_start_us);
                hist.retry_not_before = None;
                hist.blocked = true;
                hist.last_error = Some(reason.clone());
                eprintln!(
                    "ephemerad: archive encode blocked for kick/{}: {reason}",
                    finished.broadcast_id
                );
            }
            JobOutcome::RetryableFailure(reason) => {
                state.failed_jobs = state.failed_jobs.saturating_add(1);
                let retry_base = state.retry_base;
                let max_retries = state.max_retries;
                let hist = state
                    .history
                    .entry(finished.broadcast_id.clone())
                    .or_default();
                if hist.failed_span_start_us == Some(finished.span_start_us) {
                    hist.consecutive_failures = hist.consecutive_failures.saturating_add(1);
                } else {
                    hist.failed_span_start_us = Some(finished.span_start_us);
                    hist.consecutive_failures = 1;
                }
                hist.total_failures = hist.total_failures.saturating_add(1);
                hist.last_error = Some(reason.clone());
                if hist.consecutive_failures >= max_retries {
                    hist.blocked = true;
                    hist.retry_not_before = None;
                    eprintln!(
                        "ephemerad: archive encode exceeded retries for kick/{}: {reason}",
                        finished.broadcast_id
                    );
                } else {
                    let shift = hist.consecutive_failures.saturating_sub(1).min(8);
                    let delay = retry_base
                        .saturating_mul(1u32 << shift)
                        .min(MAX_RETRY_DELAY);
                    hist.retry_not_before = Some(Instant::now() + delay);
                }
            }
        }
    }

    fn next_retry_wait(&self) -> Duration {
        let now = Instant::now();
        let state = self.state.lock().unwrap();
        state
            .history
            .values()
            .filter_map(|h| h.retry_not_before)
            .map(|until| until.saturating_duration_since(now))
            .min()
            .map_or(Duration::from_secs(1), |d| {
                d.clamp(Duration::from_millis(20), Duration::from_secs(1))
            })
    }

    pub async fn run(
        self: Arc<Self>,
        mut subscriptions: watch::Receiver<Snapshot>,
        mut stop: watch::Receiver<bool>,
    ) {
        let (done_tx, mut done_rx) = mpsc::unbounded_channel::<FinishedJob>();
        let mut workers: JoinSet<()> = JoinSet::new();
        let mut initial_recovery_done = false;

        loop {
            // Drain any finished worker reports before planning the next cycle.
            while let Ok(finished) = done_rx.try_recv() {
                self.record_completion(finished);
            }
            while workers.try_join_next().is_some() {}

            if *stop.borrow() {
                break;
            }

            let should_scan = {
                let s = self.state.lock().unwrap();
                !initial_recovery_done || (!s.paused && s.active.len() < s.max_workers)
            };

            if should_scan {
                let enc = self.clone();
                let target_job_us = {
                    let s = self.state.lock().unwrap();
                    i64::try_from(s.target_job_seconds)
                        .unwrap_or(120)
                        .saturating_mul(1_000_000)
                };
                let scanned =
                    task::spawn_blocking(move || enc.scan_recordings(target_job_us, true)).await;
                initial_recovery_done = true;

                if let Ok(Ok(plans)) = scanned {
                    let dispatches = self.select_dispatches(plans);
                    for (candidate, write_guard, cancel, max_workers, nice, ffmpeg_bin, hook) in
                        dispatches
                    {
                        let tx = done_tx.clone();
                        let wake = self.clone();
                        workers.spawn_blocking(move || {
                            let _writing = write_guard;
                            let expected = BroadcastId {
                                platform: "kick".into(),
                                id: candidate.broadcast_id.clone(),
                            };
                            let span_start_us = candidate.planned.job_spec.source_span_us.start;
                            let outcome = pipeline::execute_job(
                                &candidate.directory,
                                &expected,
                                &candidate.planned,
                                candidate.profile,
                                max_workers,
                                nice,
                                &ffmpeg_bin,
                                cancel,
                                hook,
                            );
                            let _ = tx.send(FinishedJob {
                                broadcast_id: candidate.broadcast_id,
                                span_start_us,
                                outcome,
                            });
                            wake.notify();
                        });
                    }
                }
            }

            let wait = self.next_retry_wait();
            tokio::select! {
                biased;
                _ = stop.changed() => {
                    if *stop.borrow() {
                        break;
                    }
                }
                Some(finished) = done_rx.recv() => {
                    self.record_completion(finished);
                }
                _ = self.wake.notified() => {}
                Ok(()) = subscriptions.changed() => {
                    let _ = subscriptions.borrow_and_update();
                }
                _ = tokio::time::sleep(wait) => {}
            }
        }

        // Cancel all active FFmpeg subprocesses and wait for clean rollback.
        {
            let state = self.state.lock().unwrap();
            for entry in state.active.values() {
                entry.cancel.cancel();
            }
        }
        while workers.join_next().await.is_some() {}
        while let Ok(finished) = done_rx.try_recv() {
            self.record_completion(finished);
        }
    }

    #[allow(clippy::type_complexity)]
    fn select_dispatches(
        &self,
        plans: Vec<(String, PathBuf, RecordingEncodePlan)>,
    ) -> Vec<(
        CandidateJob,
        EncodeWriting,
        Arc<JobCancel>,
        usize,
        i32,
        PathBuf,
        Option<ReadHook>,
    )> {
        let now = Instant::now();
        let mut candidates: Vec<(u64, CandidateJob)> = Vec::new();

        {
            let state = self.state.lock().unwrap();
            if state.paused || state.active.len() >= state.max_workers {
                return Vec::new();
            }
            for (id, dir, plan) in plans {
                if state.active.contains_key(&id) {
                    continue;
                }
                let profile = state.effective_profile(plan.channel.as_deref());
                if profile == ArchivalProfile::Off {
                    continue;
                }
                if let Some(hist) = state.history.get(&id) {
                    if hist.blocked {
                        continue;
                    }
                    if hist.retry_not_before.is_some_and(|until| until > now) {
                        continue;
                    }
                }
                let NextEncodeJob::Ready(planned) = plan.next else {
                    continue;
                };
                let seq = state.history.get(&id).map_or(0, |h| h.last_scheduled_seq);
                candidates.push((
                    seq,
                    CandidateJob {
                        broadcast_id: id,
                        directory: dir,
                        channel: plan.channel,
                        profile,
                        planned,
                    },
                ));
            }
        }

        if candidates.is_empty() {
            let mut state = self.state.lock().unwrap();
            if state.paused_low_space
                && self
                    .storage
                    .try_encode_writing(4 * 1024 * 1024)
                    .ok()
                    .flatten()
                    .is_some()
            {
                state.paused_low_space = false;
            }
            return Vec::new();
        }

        // Round-robin fairness across channels/recordings: lowest `last_scheduled_seq` first.
        candidates.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.broadcast_id.cmp(&b.1.broadcast_id))
        });

        let mut launched = Vec::new();
        for (_, candidate) in candidates {
            let est_write = candidate.planned.source_bytes.max(4 * 1024 * 1024);
            let write_guard = match self.storage.try_encode_writing(est_write) {
                Ok(Some(guard)) => guard,
                Ok(None) => {
                    self.state.lock().unwrap().paused_low_space = true;
                    break;
                }
                Err(_) => break,
            };

            let mut state = self.state.lock().unwrap();
            if state.paused || state.active.len() >= state.max_workers {
                drop(write_guard);
                break;
            }
            if state.active.contains_key(&candidate.broadcast_id)
                || state.effective_profile(candidate.channel.as_deref()) == ArchivalProfile::Off
            {
                drop(write_guard);
                continue;
            }

            state.paused_low_space = false;
            state.round_robin_seq = state.round_robin_seq.saturating_add(1);
            let seq = state.round_robin_seq;
            let span = candidate.planned.job_spec.source_span_us.clone();

            let attempt = {
                let hist = state
                    .history
                    .entry(candidate.broadcast_id.clone())
                    .or_default();
                hist.last_scheduled_seq = seq;
                let prev = if hist.failed_span_start_us == Some(span.start) {
                    hist.consecutive_failures
                } else {
                    0
                };
                let att = prev.saturating_add(1);
                if att > 1 {
                    hist.total_retries = hist.total_retries.saturating_add(1);
                }
                att
            };
            if attempt > 1 {
                state.retried_jobs = state.retried_jobs.saturating_add(1);
            }

            let cancel = JobCancel::new();
            state.active.insert(
                candidate.broadcast_id.clone(),
                ActiveEntry {
                    info: ActiveEncodeJob {
                        broadcast_id: candidate.broadcast_id.clone(),
                        channel: candidate.channel.clone(),
                        profile: candidate.profile,
                        source_start_us: span.start,
                        source_end_us: span.end,
                        attempt,
                        started_utc_us: Timestamp::now().as_microsecond(),
                    },
                    cancel: cancel.clone(),
                },
            );

            let max_workers = state.max_workers;
            let nice = state.nice;
            let ffmpeg_bin = state.ffmpeg_bin.clone();
            let hook = state.read_hook.clone();
            drop(state);

            launched.push((
                candidate,
                write_guard,
                cancel,
                max_workers,
                nice,
                ffmpeg_bin,
                hook,
            ));
        }

        launched
    }
}

async fn get_status(
    AxumState(encoding): AxumState<Arc<Encoding>>,
) -> Result<Json<EncodingStatus>, StatusCode> {
    task::spawn_blocking(move || encoding.status().map(Json))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn patch_encoding(
    AxumState(encoding): AxumState<Arc<Encoding>>,
    body: Result<Json<EncodingEdit>, JsonRejection>,
) -> Result<Response, StatusCode> {
    let Json(edit) = body.map_err(|error| error.status())?;
    if let Err(reason) = encoding.apply_edit(edit) {
        return Ok((StatusCode::BAD_REQUEST, reason).into_response());
    }
    task::spawn_blocking(move || {
        encoding
            .status()
            .map(|s| Json(s).into_response())
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}
