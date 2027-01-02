//! Acquire the live edge independently of channel polling. Only the single
//! writer below can publish bytes for this recording.

mod inspect;
mod playlist;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use ephemera_api::{CaptureStatus, SubscriptionError};
use ephemerad::recording::{Journal, Quality, SourceFragment};
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use m3u8_rs::MediaPlaylist;
use reqwest::{Client, Url};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{self, JoinHandle};
use tokio::time::{Instant, sleep, timeout};

pub(super) use playlist::Audio;
use playlist::Delivery;

use super::{Result, media};
use crate::storage::Reservation;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const PARALLEL_DOWNLOADS: usize = 3;

pub(crate) struct Selection {
    pub(super) client: Client,
    pub(super) source: media::Source,
    pub(super) window: MediaPlaylist,
}

enum Track {
    Video(media::Source),
    Audio(Audio),
}

impl Track {
    fn id(&self) -> &str {
        match self {
            Self::Video(_) => "video",
            Self::Audio(audio) => &audio.id,
        }
    }

    fn playlist(&self) -> Option<&Url> {
        match self {
            Self::Video(source) => Some(&source.playlist),
            Self::Audio(Audio {
                delivery: Delivery::Separate(url),
                ..
            }) => Some(url),
            _ => None,
        }
    }

    fn audio(&self) -> impl Iterator<Item = &Audio> {
        let tracks = match self {
            Self::Video(source) => source.audio.as_slice(),
            Self::Audio(audio) => std::slice::from_ref(audio),
        };
        tracks
            .iter()
            .filter(|a| matches!(self, Self::Audio(_)) || matches!(a.delivery, Delivery::Muxed))
    }
}

struct Job {
    track: Arc<Track>,
    span: Range<i64>,
    observed: Instant,
    edge: bool,
    sequence: u64,
    discontinuity: u64,
    url: Url,
    quality: Quality,
}

impl Job {
    fn key(&self) -> (String, i64) {
        (self.track.id().to_owned(), self.span.start)
    }

    // New live edges first, then the oldest URLs about to expire.
    fn priority(&self) -> (bool, i64, bool) {
        (
            self.edge,
            if self.edge {
                self.span.end
            } else {
                -self.span.start
            },
            matches!(*self.track, Track::Video(_)),
        )
    }

    async fn download(
        &self,
        client: &Client,
        broadcast: &str,
    ) -> Result<(SourceFragment, Vec<u8>)> {
        let data = match media::segment_bytes(client, self.url.clone()).await {
            Err(error) if error.is::<std::io::Error>() => {
                // An interrupted transfer near the start of the window can
                // disappear before the next poll. Share the original deadline.
                sleep(Duration::from_millis(150)).await;
                media::segment_bytes(client, self.url.clone()).await?
            }
            response => response?,
        };
        let fragment = inspect::inspect(self, &data, broadcast).await?;
        Ok((fragment, data))
    }

    fn save(self, journal: &mut Journal, mut fragment: SourceFragment, bytes: &[u8]) -> Result<()> {
        if let (Track::Video(source), SourceFragment::Video(video)) = (&*self.track, &mut fragment)
        {
            if source.frame_rate == 0. {
                let format = &video.video;
                let observed = journal.observe_quality(
                    format.height.into(),
                    format.width.into(),
                    i64::from(format.fps_num) * 1000 / i64::from(format.fps_den),
                )?;
                if video.quality != Quality::Degraded {
                    video.quality = observed;
                }
            }
            if self.edge {
                let declared: Vec<_> = source.audio.iter().map(|a| a.id.as_str()).collect();
                journal.observe_audio_set(&declared, &video.audio)?;
                for mix in self.track.audio() {
                    if !video.audio.iter().any(|track| track.id == mix.id) {
                        journal.observe_window(
                            &mix.id,
                            mix.language.as_deref(),
                            &mix.role,
                            None,
                        )?;
                    }
                }
            }
        }
        journal.save_source(self.span, fragment, bytes)
    }
}

type Window = (Arc<Track>, Result<MediaPlaylist>);

fn refresh(
    client: Client,
    track: Arc<Track>,
    delay: Duration,
    audio_slots: Arc<Semaphore>,
) -> BoxFuture<'static, Window> {
    Box::pin(async move {
        sleep(delay).await;
        // A large master cannot fan out unlimited requests or hold up the
        // next video window behind a stalled audio playlist.
        let _permit = if matches!(*track, Track::Audio(_)) {
            Some(audio_slots.acquire().await.unwrap())
        } else {
            None
        };
        let window = match track.playlist() {
            Some(url) => timeout(REQUEST_TIMEOUT, media::window(&client, url))
                .await
                .unwrap_or_else(|_| Err("playlist timed out".into())),
            None => Err("unavailable audio rendition".into()),
        };
        (track, window)
    })
}

enum Action {
    Check,
    Plan(Window),
    Save(Job, SourceFragment, Vec<u8>),
}

impl Action {
    // Run SQLite, hashing and durable writes off the async executor. There
    // is at most one such operation in flight for this recording.
    fn apply(self, journal: &mut Journal) -> Result<(Vec<Job>, bool)> {
        let (track, window) = match self {
            Self::Check => {
                journal.check_next_source()?;
                return Ok((Vec::new(), false));
            }
            Self::Save(job, fragment, bytes) => {
                job.save(journal, fragment, &bytes)?;
                return Ok((Vec::new(), false));
            }
            Self::Plan(window) => window,
        };
        let origin = journal.recording().platform_start_utc_us;
        let ended = window.as_ref().is_ok_and(|w| w.end_list);
        let segments = window.and_then(|w| {
            playlist::segments(track.playlist().ok_or("missing track URL")?, &w, origin)
        });
        let (language, role) = match &*track {
            Track::Video(_) => (None, "main"),
            Track::Audio(audio) => (audio.language.as_deref(), audio.role.as_str()),
        };
        let Ok(segments) = segments else {
            journal.observe_window(track.id(), language, role, None)?;
            return Ok((Vec::new(), track.playlist().is_some()));
        };
        let span = segments[0].span.start..segments.last().unwrap().span.end;
        let latest = span.end;
        journal.observe_window(track.id(), language, role, Some(span))?;
        let quality = match &*track {
            Track::Video(source) if source.frame_rate > 0. => journal.observe_quality(
                source.height.try_into()?,
                source.width.try_into()?,
                (source.frame_rate * 1000.).round() as i64,
            )?,
            _ => Quality::Source,
        };
        let mut jobs = Vec::new();
        for segment in segments {
            if let Some(url) = segment.url
                && !journal.has_source(track.id(), segment.span.start)?
            {
                jobs.push(Job {
                    track: track.clone(),
                    observed: Instant::now(),
                    edge: segment.span.end == latest,
                    span: segment.span,
                    url,
                    quality,
                    sequence: segment.sequence,
                    discontinuity: segment.discontinuity,
                });
            }
        }
        Ok((jobs, ended))
    }
}

pub(crate) struct Capture {
    pub selection: watch::Sender<Option<Arc<Selection>>>,
    pub failures: mpsc::Receiver<SubscriptionError>,
    task: JoinHandle<()>,
}

impl Capture {
    pub fn start(
        journal: Journal,
        reservation: Arc<Reservation>,
        progress: impl Fn(CaptureStatus) + Send + 'static,
    ) -> Self {
        let (selection, changes) = watch::channel(None);
        let (errors, failures) = mpsc::channel(1);
        let task = task::spawn(run(journal, reservation, changes, errors, progress));
        Self {
            selection,
            failures,
            task,
        }
    }

    pub async fn stop(self) {
        drop(self.selection);
        let _ = self.task.await;
    }
}

async fn run(
    mut journal: Journal,
    reservation: Arc<Reservation>,
    mut changes: watch::Receiver<Option<Arc<Selection>>>,
    errors: mpsc::Sender<SubscriptionError>,
    progress: impl Fn(CaptureStatus),
) {
    let broadcast = journal.recording().broadcast.id.clone();
    let mut client = None;
    let mut windows: FuturesUnordered<BoxFuture<'static, Window>> = FuturesUnordered::new();
    let audio_slots = Arc::new(Semaphore::new(PARALLEL_DOWNLOADS));
    let mut downloads = FuturesUnordered::new();
    let mut pending: BTreeMap<(String, i64), Job> = BTreeMap::new();
    let mut fetching = BTreeSet::new();
    let mut report: Option<(Instant, CaptureStatus)> = None;
    loop {
        // A normal playlist update is followed almost immediately by a
        // successful download. Avoid announcing a gap between those events,
        // but still show progress during a long backfill or a stalled read.
        if let Some((_, status)) = report.take_if(|(since, _)| {
            (pending.is_empty() && fetching.is_empty()) || since.elapsed() >= Duration::from_secs(1)
        }) {
            progress(status);
        }
        while downloads.len() < PARALLEL_DOWNLOADS
            && let Some((key, _)) = pending.iter().max_by_key(|(_, job)| job.priority())
        {
            let key = key.clone();
            let job = pending.remove(&key).unwrap();
            if job.observed.elapsed() > REQUEST_TIMEOUT {
                continue;
            }
            let broadcast = broadcast.clone();
            let client = client.clone().unwrap();
            fetching.insert(key);
            downloads.push(async move {
                let result = timeout(REQUEST_TIMEOUT, job.download(&client, &broadcast)).await;
                (job, result)
            });
        }
        let action = tokio::select! {
            biased;
            changed = changes.changed() => {
                if changed.is_err() { return; }
                let Some(selection) = changes.borrow_and_update().clone() else { continue };
                client = Some(selection.client.clone());
                windows.clear();
                pending.clear();
                let track = Arc::new(Track::Video(selection.source.clone()));
                let first = selection.window.clone();
                windows.push(Box::pin(async move { (track, Ok(first)) }));
                for audio in &selection.source.audio {
                    if !matches!(audio.delivery, Delivery::Muxed) {
                        windows.push(refresh(selection.client.clone(),
                            Arc::new(Track::Audio(audio.clone())), Duration::ZERO, audio_slots.clone()));
                    }
                }
                continue;
            }
            Some((job, result)) = downloads.next(), if !downloads.is_empty() => {
                fetching.remove(&job.key());
                let Ok(Ok((fragment, data))) = result else {
                    let _ = errors.try_send(SubscriptionError::Media);
                    continue;
                };
                Action::Save(job, fragment, data)
            }
            Some((track, window)) = windows.next(), if !windows.is_empty() => {
                if track.playlist().is_some() && !window.as_ref().is_ok_and(|w| w.end_list) {
                    let seconds = window.as_ref().map_or(2, |w| w.target_duration.clamp(1,4));
                    windows.push(refresh(client.clone().unwrap(), track.clone(),
                        Duration::from_millis(seconds * 500), audio_slots.clone()));
                }
                Action::Plan((track, window))
            }
            // Polling and completed downloads always outrank historical I/O.
            _ = std::future::ready(()), if journal.checking_sources() => Action::Check,
        };
        let checking = matches!(action, Action::Check);
        let space = reservation.clone();
        let result = task::spawn_blocking(move || {
            let (size, video) = match &action {
                Action::Save(_, fragment, bytes) => (
                    bytes.len() as u64,
                    matches!(fragment, SourceFragment::Video(_)),
                ),
                _ => (0, false),
            };
            // Include the staging file before crossing the first write
            // boundary. A rejected save remains retryable in the live window.
            let applied = space.writing(size).and_then(|_writing| {
                let result = action
                    .apply(&mut journal)
                    .map_err(|err| space.error(&*err))?;
                if video {
                    space.resumed();
                }
                Ok(result)
            });
            let status = (!journal.checking_sources()).then(|| journal.capture_status());
            (journal, applied, status)
        })
        .await;
        let Ok((writer, applied, status)) = result else {
            return;
        };
        journal = writer;
        match status {
            Some(Ok(status)) => {
                reservation.measured_rate(status.media_bytes_per_second);
                let since = report.as_ref().map_or_else(Instant::now, |(time, _)| *time);
                report = Some((since, status));
            }
            Some(Err(_)) => return,
            None => {}
        }
        match applied {
            Ok((jobs, renew)) => {
                // Prefer fresh links for the same clock interval. Give
                // untried URLs one bounded chance even if a fast-moving
                // window advances while all the download slots are busy.
                pending.retain(|_, job| job.observed.elapsed() <= REQUEST_TIMEOUT);
                for job in jobs {
                    let key = job.key();
                    if !fetching.contains(&key) {
                        pending.insert(key, job);
                    }
                }
                if renew {
                    let _ = errors.try_send(SubscriptionError::Media);
                }
            }
            Err(error) => {
                let _ = errors.try_send(error);
                if checking {
                    return;
                }
            }
        }
    }
}
