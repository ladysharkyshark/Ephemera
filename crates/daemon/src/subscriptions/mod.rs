//! The daemon owns edits and monitoring. An HTTP request or event stream can
//! go away without cancelling an accepted edit or an active broadcast.

#[cfg(test)]
mod capture_tests;
#[cfg(test)]
mod chat_tests;
mod monitor;
mod store;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::sync::Arc;

use axum::extract::{
    DefaultBodyLimit, Path, Query, State,
    rejection::{JsonRejection, QueryRejection},
};
use axum::http::{StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::get};
use ephemera_api::chat::{ChatPage, ChatQuery};
use ephemera_api::{NewSubscription, Subscription, SubscriptionEdit, SubscriptionStatus};
use ephemerad::recording::{BroadcastId, chat_history};
use futures_util::stream;
use tokio::sync::{mpsc, oneshot, watch};

use crate::{encoding, kick, playback::Playback, storage};

pub(crate) type Snapshot = BTreeMap<String, Subscription>;
#[cfg(test)]
pub(crate) use monitor::Feed;

#[derive(Clone)]
struct Api {
    commands: mpsc::Sender<Command>,
    current: watch::Receiver<Snapshot>,
    storage: Arc<storage::Storage>,
}

enum Edit {
    Create(bool),
    Update(bool),
    Delete,
}

struct Command {
    channel: String,
    edit: Edit,
    reply: oneshot::Sender<Response>,
}

impl Api {
    async fn edit(&self, channel: String, edit: Edit) -> Response {
        let (reply, result) = oneshot::channel();
        let command = Command {
            channel,
            edit,
            reply,
        };
        if self.commands.send(command).await.is_err() {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        result
            .await
            .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())
    }
}

async fn list(State(api): State<Api>) -> Json<Vec<Subscription>> {
    Json(api.current.borrow().values().cloned().collect())
}

async fn item(
    State(api): State<Api>,
    Path(channel): Path<String>,
) -> Result<Json<Subscription>, StatusCode> {
    api.current
        .borrow()
        .get(&channel)
        .cloned()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn create(
    State(api): State<Api>,
    body: Result<Json<NewSubscription>, JsonRejection>,
) -> Result<Response, StatusCode> {
    // Deserialization errors can include private strings from a bad request.
    let Json(input) = body.map_err(|error| error.status())?;
    let Ok(channel) = kick::channel_slug(OsStr::new(&input.url)) else {
        return Ok((StatusCode::BAD_REQUEST, "expected a Kick channel URL").into_response());
    };
    Ok(api.edit(channel, Edit::Create(input.enabled)).await)
}

async fn update(
    State(api): State<Api>,
    Path(channel): Path<String>,
    body: Result<Json<SubscriptionEdit>, JsonRejection>,
) -> Result<Response, StatusCode> {
    let Json(input) = body.map_err(|error| error.status())?;
    Ok(api.edit(channel, Edit::Update(input.enabled)).await)
}

async fn delete(State(api): State<Api>, Path(channel): Path<String>) -> Response {
    api.edit(channel, Edit::Delete).await
}

async fn history(
    State(api): State<Api>,
    Path(id): Path<String>,
    query: Result<Query<ChatQuery>, QueryRejection>,
) -> Result<Json<ChatPage>, StatusCode> {
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    if !query.valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    tokio::task::spawn_blocking(move || {
        let recording = storage::recording(&api.storage.root, &id)?;
        let expected = BroadcastId {
            platform: "kick".into(),
            id,
        };
        chat_history(&recording.directory, &expected, &query)
            .map(Json)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}

async fn capacity(
    State(api): State<Api>,
) -> Result<Json<ephemera_api::storage::StorageStatus>, StatusCode> {
    tokio::task::spawn_blocking(move || api.storage.status().map(Json))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn events(State(api): State<Api>) -> impl IntoResponse {
    // Every event is a full snapshot. A slow client can skip intermediate
    // updates without missing a deletion or blocking the monitor.
    let mut current = api.current;
    current.mark_changed();
    let updates = stream::unfold(current, |mut current| async move {
        current.changed().await.ok()?;
        let view = current
            .borrow_and_update()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let event = Event::default().event("subscriptions").json_data(view);
        Some((event, current))
    });
    Sse::new(updates).keep_alive(KeepAlive::default())
}

fn initial(channel: &str, enabled: bool) -> Subscription {
    Subscription {
        channel: channel.to_owned(),
        enabled,
        status: if enabled {
            SubscriptionStatus::Checking
        } else {
            SubscriptionStatus::Disabled
        },
        broadcast_id: None,
        error: None,
        retry_after_seconds: None,
        capture: None,
        chat: None,
    }
}

#[cfg(test)]
pub(super) fn open(
    storage: Arc<storage::Storage>,
    client: impl monitor::Feed + Clone,
    stop: oneshot::Receiver<()>,
) -> std::io::Result<(Router, impl Future<Output = ()>)> {
    let encoding = encoding::Encoding::disabled(storage.clone());
    open_with_encoding(storage, encoding, client, stop)
}

pub(super) fn open_with_encoding(
    storage: Arc<storage::Storage>,
    encoding: Arc<encoding::Encoding>,
    client: impl monitor::Feed + Clone,
    mut stop: oneshot::Receiver<()>,
) -> std::io::Result<(Router, impl Future<Output = ()>)> {
    let directory = storage.root.clone();
    let mut settings = store::load(&directory)?;
    let snapshot: Snapshot = settings
        .iter()
        .map(|(channel, &enabled)| (channel.clone(), initial(channel, enabled)))
        .collect();
    let (updates, current) = watch::channel(snapshot);
    let (commands, mut requests) = mpsc::channel::<Command>(32);
    let playback = Playback::new(directory.clone(), current.clone());
    let encoder_view = current.clone();
    let app = Router::new()
        .route("/subscriptions", get(list).post(create))
        .route(
            "/subscriptions/kick/{channel}",
            get(item).patch(update).delete(delete),
        )
        .route("/events", get(events))
        .route("/storage", get(capacity))
        .route("/recordings/kick/{id}/chat", get(history))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(Api {
            commands,
            current,
            storage: storage.clone(),
        })
        .merge(playback.clone().router())
        .merge(encoding.clone().router());

    let manage = async move {
        let (enc_stop_tx, enc_stop_rx) = watch::channel(false);
        let encoder_task = tokio::spawn(encoding.run(encoder_view, enc_stop_rx));
        let mut reap = tokio::time::interval(std::time::Duration::from_secs(30));
        let mut maintenance: Option<tokio::task::JoinHandle<()>> = None;
        let start = |channel: &str| {
            monitor::start(
                channel.to_owned(),
                storage.clone(),
                client.clone(),
                updates.clone(),
            )
        };
        let mut workers = BTreeMap::new();
        for (channel, enabled) in &settings {
            if *enabled {
                workers.insert(channel.clone(), start(channel));
            }
        }
        loop {
            let command = tokio::select! {
                biased;
                _ = &mut stop => break,
                _ = reap.tick() => {
                    playback.expire();
                    if maintenance.as_ref().is_none_or(|t| t.is_finished()) {
                        let storage = storage.clone();
                        maintenance = Some(tokio::task::spawn_blocking(move || {
                            if storage.maintain().is_err() {
                                eprintln!("ephemerad: cannot check archive capacity");
                            }
                        }));
                    }
                    continue;
                }
                command = requests.recv() => command,
            };
            let Some(Command {
                channel,
                edit,
                reply,
            }) = command
            else {
                break;
            };
            let old = settings.get(&channel).copied();
            let next = match (&edit, old) {
                (Edit::Create(_), Some(_)) => {
                    let _ = reply.send(StatusCode::CONFLICT.into_response());
                    continue;
                }
                (Edit::Update(_) | Edit::Delete, None) => {
                    let _ = reply.send(StatusCode::NOT_FOUND.into_response());
                    continue;
                }
                (Edit::Create(enabled) | Edit::Update(enabled), _) => Some(*enabled),
                (Edit::Delete, _) => None,
            };
            if next != old {
                // Persist before publishing. Serialize edits even if the
                // requesting client disconnects partway through the write.
                let mut proposed = settings.clone();
                match next {
                    Some(enabled) => {
                        proposed.insert(channel.clone(), enabled);
                    }
                    None => {
                        proposed.remove(&channel);
                    }
                }
                let root = directory.clone();
                let saved = tokio::task::spawn_blocking(move || {
                    store::save(&root, &proposed).map(|()| proposed)
                })
                .await;
                let Ok(Ok(saved)) = saved else {
                    let _ = reply.send(
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "subscription write failed",
                        )
                            .into_response(),
                    );
                    continue;
                };
                settings = saved;
                if let Some(worker) = workers.remove(&channel) {
                    worker.stop().await;
                }
                match next {
                    Some(enabled) => {
                        updates.send_modify(|view| {
                            view.insert(channel.clone(), initial(&channel, enabled));
                        });
                        if enabled {
                            workers.insert(channel.clone(), start(&channel));
                        }
                    }
                    None => {
                        updates.send_modify(|view| {
                            view.remove(&channel);
                        });
                    }
                }
            }
            let response = match edit {
                Edit::Create(_) => (
                    StatusCode::CREATED,
                    [(header::LOCATION, format!("/subscriptions/kick/{channel}"))],
                    Json(updates.borrow()[&channel].clone()),
                )
                    .into_response(),
                Edit::Update(_) => Json(updates.borrow()[&channel].clone()).into_response(),
                Edit::Delete => StatusCode::NO_CONTENT.into_response(),
            };
            let _ = reply.send(response);
        }
        drop(requests);
        let _ = enc_stop_tx.send(true);
        for worker in workers.into_values() {
            worker.stop().await;
        }
        let _ = encoder_task.await;
        if let Some(task) = maintenance {
            let _ = task.await;
        }
    };
    Ok((app, manage))
}
