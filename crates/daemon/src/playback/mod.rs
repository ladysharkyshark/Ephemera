//! Source DVR over HTTP. Session IDs name one timeline, never a path or a
//! platform credential. There are no background encoders or media caches.

mod dash;
mod remux;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ephemera_api::Subscription;
use ephemera_api::playback::{PlaybackSession, RecordingDetail, RecordingSummary};
use ephemerad::recording::{BroadcastId, recording_summary, source_snapshot};
use serde::Deserialize;
use tokio::{
    sync::{Semaphore, watch},
    task,
    time::Instant,
};

use crate::{storage, subscriptions::Snapshot};
use dash::Presentation;

const IDLE: Duration = Duration::from_secs(120);
const MAX_SESSIONS: usize = 32;
const INTERNAL: StatusCode = StatusCode::INTERNAL_SERVER_ERROR;

struct Session {
    recording: storage::ReadLease,
    broadcast: BroadcastId,
    view: Mutex<Presentation>,
}

impl Session {
    fn refresh(&self, api: &Playback) -> Result<MutexGuard<'_, Presentation>, StatusCode> {
        let mut view = self.view.lock().map_err(|_| INTERNAL)?;
        if view.summary.growing {
            // Read the worker state first. When it has stopped, all of its
            // durable writes are visible in this final snapshot.
            let active = api.active(&self.broadcast.id);
            if active.as_ref().is_some_and(|row| row.capture.is_none()) {
                return Ok(view);
            }
            let recording = storage::recording(&api.directory, &self.broadcast.id)
                .map_err(|_| StatusCode::GONE)?;
            let growing = active.is_some();
            if let Some(mut snapshot) =
                source_snapshot(&recording.directory, &self.broadcast, view.cursor(growing))
                    .map_err(|_| INTERNAL)?
            {
                snapshot.summary.growing = growing;
                view.extend(snapshot);
            } else {
                view.summary.growing = growing;
            }
        }
        Ok(view)
    }
}

struct Lease {
    touched: Instant,
    session: Arc<Session>,
}

#[derive(Clone)]
pub(crate) struct Playback {
    directory: PathBuf,
    current: watch::Receiver<Snapshot>,
    sessions: Arc<Mutex<HashMap<String, Lease>>>,
    workers: Arc<Semaphore>,
}

impl Playback {
    pub fn new(directory: PathBuf, current: watch::Receiver<Snapshot>) -> Self {
        Self {
            directory,
            current,
            sessions: Default::default(),
            workers: Arc::new(Semaphore::new(4)),
        }
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/recordings", get(library))
            .route("/recordings/kick/{id}", get(detail))
            .route("/recordings/kick/{id}/playback", post(open))
            .route("/playback/{id}", get(refresh).delete(close))
            .route("/playback/{id}/manifest.mpd", get(manifest))
            .route("/playback/{id}/{period}/{track}/{file}", get(media))
            .with_state(self)
    }

    pub fn expire(&self) {
        self.sessions
            .lock()
            .unwrap()
            .retain(|_, lease| lease.touched.elapsed() < IDLE);
    }

    fn lease(&self, id: &str) -> Result<Arc<Session>, StatusCode> {
        let mut sessions = self.sessions.lock().unwrap();
        let lease = sessions
            .get_mut(id)
            .filter(|l| l.touched.elapsed() < IDLE)
            .ok_or(StatusCode::GONE)?;
        lease.touched = Instant::now();
        Ok(lease.session.clone())
    }

    fn active(&self, id: &str) -> Option<Subscription> {
        self.current
            .borrow()
            .values()
            .find(|s| s.broadcast_id.as_deref() == Some(id))
            .cloned()
    }

    fn presentation(&self, id: String) -> Result<Session, StatusCode> {
        let recording = storage::recording(&self.directory, &id)?;
        let active = self.active(&id);
        if active.as_ref().is_some_and(|row| row.capture.is_none()) {
            // The capture worker publishes its first status after checking
            // the previously stored files on a restart.
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let broadcast = BroadcastId {
            platform: "kick".into(),
            id,
        };
        let mut snapshot = source_snapshot(&recording.directory, &broadcast, None)
            .map_err(|_| INTERNAL)?
            .ok_or(INTERNAL)?;
        snapshot.summary.growing = active.is_some();
        Ok(Session {
            recording,
            broadcast,
            view: Mutex::new(Presentation::new(snapshot)),
        })
    }
}

async fn library(State(api): State<Playback>) -> Result<Json<Vec<RecordingSummary>>, StatusCode> {
    task::spawn_blocking(move || {
        let mut rows = Vec::new();
        let platform = api.directory.join("kick");
        if !platform.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            return Ok(Json(rows));
        }
        for entry in platform.read_dir().map_err(|_| INTERNAL)? {
            let Ok(entry) = entry else { continue };
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(recording) = storage::recording(&api.directory, &id) else {
                continue;
            };
            let broadcast = BroadcastId {
                platform: "kick".into(),
                id,
            };
            // One incomplete or incompatible recording cannot hide the rest.
            if let Ok(mut row) = recording_summary(&recording.directory, &broadcast) {
                row.growing = api.active(&broadcast.id).is_some();
                rows.push(row);
            }
        }
        rows.sort_by(|a, b| {
            b.platform_start_utc_us
                .cmp(&a.platform_start_utc_us)
                .then_with(|| a.broadcast_id.cmp(&b.broadcast_id))
        });
        Ok(Json(rows))
    })
    .await
    .map_err(|_| INTERNAL)?
}

async fn detail(
    State(api): State<Playback>,
    Path(id): Path<String>,
) -> Result<Json<RecordingDetail>, StatusCode> {
    task::spawn_blocking(move || {
        let view = api
            .presentation(id)?
            .view
            .into_inner()
            .map_err(|_| INTERNAL)?;
        Ok(Json(view.detail()))
    })
    .await
    .map_err(|_| INTERNAL)?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Seek {
    revision: Option<u64>,
}

async fn open(
    State(api): State<Playback>,
    Path(id): Path<String>,
    Query(query): Query<Seek>,
) -> Result<Response, StatusCode> {
    task::spawn_blocking(move || {
        let session = api.presentation(id)?;
        let id = std::fs::read_to_string("/proc/sys/kernel/random/uuid")
            .map_err(|_| INTERNAL)?
            .trim()
            .to_owned();
        let response = session
            .view
            .lock()
            .map_err(|_| INTERNAL)?
            .session(id.clone())
            .ok_or(StatusCode::CONFLICT)?;
        if query
            .revision
            .is_some_and(|rev| rev != response.detail.recording.revision)
        {
            return Err(StatusCode::CONFLICT);
        }
        api.expire();
        let mut sessions = api.sessions.lock().map_err(|_| INTERNAL)?;
        if sessions.len() >= MAX_SESSIONS {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        sessions.insert(
            id,
            Lease {
                touched: Instant::now(),
                session: Arc::new(session),
            },
        );
        drop(sessions);
        Ok((
            StatusCode::CREATED,
            [(header::LOCATION, response.manifest_url.clone())],
            Json(response),
        )
            .into_response())
    })
    .await
    .map_err(|_| INTERNAL)?
}

async fn close(State(api): State<Playback>, Path(id): Path<String>) -> StatusCode {
    api.sessions.lock().unwrap().remove(&id);
    StatusCode::NO_CONTENT
}

async fn refresh(
    State(api): State<Playback>,
    Path(id): Path<String>,
) -> Result<Json<PlaybackSession>, StatusCode> {
    let session = api.lease(&id)?;
    task::spawn_blocking(move || {
        Ok(Json(
            session.refresh(&api)?.session(id).ok_or(StatusCode::GONE)?,
        ))
    })
    .await
    .map_err(|_| INTERNAL)?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    window: usize,
}

async fn manifest(
    State(api): State<Playback>,
    Path(id): Path<String>,
    Query(query): Query<Manifest>,
) -> Result<Response, StatusCode> {
    let session = api.lease(&id)?;
    task::spawn_blocking(move || {
        let view = session.refresh(&api)?;
        Ok((
            [
                (header::CONTENT_TYPE, "application/dash+xml"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            view.manifest(query.window).ok_or(StatusCode::NOT_FOUND)?,
        )
            .into_response())
    })
    .await
    .map_err(|_| INTERNAL)?
}

// Open and verify the pinned source off the async executor. No session or
// journal lock is held while FFmpeg runs or the client consumes the body.
async fn media(
    State(api): State<Playback>,
    Path((id, period, track, name)): Path<(String, usize, usize, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let session = api.lease(&id)?;
    let init = name == "init.mp4";
    let number = if init {
        1
    } else {
        name.strip_suffix(".m4s")
            .and_then(|n| n.parse().ok())
            .ok_or(StatusCode::NOT_FOUND)?
    };
    let _permit = api.workers.acquire().await.map_err(|_| INTERNAL)?;
    let (selection, bytes) = task::spawn_blocking(move || {
        let selection = session
            .view
            .lock()
            .map_err(|_| INTERNAL)?
            .segment(period, track, number)
            .ok_or(StatusCode::NOT_FOUND)?;
        let data = selection
            .segment
            .file
            .read(&session.recording.directory)
            .map_err(|_| StatusCode::GONE)?;
        Ok::<_, StatusCode>((selection, data))
    })
    .await
    .map_err(|_| INTERNAL)??;
    let bytes = remux::package(&bytes, &selection, number, init)
        .await
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    let content_type = match (selection.segment.audio.is_some(), init) {
        (false, true) => "video/mp4",
        (true, true) => "audio/mp4",
        (false, false) => "video/iso.segment",
        (true, false) => "audio/iso.segment",
    };
    Ok(response(bytes, content_type, &headers))
}

fn response(bytes: Bytes, content_type: &'static str, headers: &HeaderMap) -> Response {
    let total = bytes.len();
    let common = [
        (header::CONTENT_TYPE, content_type),
        (header::CACHE_CONTROL, "private, max-age=120, immutable"),
        (header::ACCEPT_RANGES, "bytes"),
    ];
    let Some(range) = headers.get(header::RANGE) else {
        return (common, bytes).into_response();
    };
    let bounds = range
        .to_str()
        .ok()
        .and_then(|s| s.strip_prefix("bytes="))
        .and_then(|s| s.split_once('-'))
        .and_then(|(a, b)| {
            if a.is_empty() {
                Some(total.saturating_sub(b.parse().ok()?)..total)
            } else {
                let end = if b.is_empty() {
                    total
                } else {
                    b.parse::<usize>().ok()?.saturating_add(1).min(total)
                };
                Some(a.parse().ok()?..end)
            }
        });
    let Some(span) = bounds.filter(|r| !r.is_empty()) else {
        return (
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{total}"))],
        )
            .into_response();
    };
    let value = format!("bytes {}-{}/{total}", span.start, span.end - 1);
    (
        StatusCode::PARTIAL_CONTENT,
        common,
        [(header::CONTENT_RANGE, value)],
        bytes.slice(span),
    )
        .into_response()
}
