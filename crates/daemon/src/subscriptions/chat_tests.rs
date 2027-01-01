//! A local Kick guest endpoint and a real WebSocket. Video is unavailable
//! throughout, including during token refresh and a forced reconnect.

use std::time::Duration;

use axum::{
    Json, Router,
    routing::{get, post},
};
use ephemera_api::{
    Subscription, SubscriptionError,
    chat::{ChatEvent, ChatPage, ChatStatus},
};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

use super::{monitor, open, store};
use crate::kick::{self, Broadcast, capture::Selection, chat::Service};

#[derive(Clone)]
struct Feed {
    api: String,
    socket: Url,
}

impl monitor::Feed for Feed {
    fn chat_service(&self) -> Option<Service> {
        Some(Service::local(self.api.clone(), self.socket.clone()))
    }

    async fn discover(&self, channel: &str) -> Result<Option<Broadcast>, SubscriptionError> {
        let info = json!({
            "slug":channel,"id":22,"chatroom":{"id":33},
            "livestream":{"is_live":true,"vod_id":"stream","start_time":"2025-01-01 00:00:00"}
        });
        Ok(kick::broadcast(&info, channel).unwrap())
    }

    async fn check_media(&self, live: &Broadcast) -> Result<Option<Selection>, SubscriptionError> {
        live.check_media(&Client::new())
            .await
            .map(Some)
            .map_err(|_| SubscriptionError::Media)
    }
}

fn message(id: &str) -> Value {
    json!({
        "id":id, "created_at":"2025-01-01T00:00:01Z",
        "type":"message", "content":format!("text {id}"),
        "sender":{"id":7,"username":"Author"}, "metadata":{"message_ref":"private"},
        "chat_id":22,"chatroom_id":33
    })
}

fn push(event: &str, data: Value) -> Value {
    json!({"push":{"channel":"chatrooms.33.v2","pub":{"data":{
        "event":format!(r"App\Events\{event}Event"), "data":data
    }}}})
}

async fn command(socket: &mut WebSocketStream<TcpStream>) -> Value {
    let msg = socket.next().await.unwrap().unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}

async fn frames(socket: &mut WebSocketStream<TcpStream>, values: &[Value]) {
    let text = values
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    socket.send(Message::text(text)).await.unwrap();
}

async fn subscribe(listener: &TcpListener, expires: bool) -> WebSocketStream<TcpStream> {
    let mut socket = accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    let connect = command(&mut socket).await;
    assert_eq!(connect["connect"]["token"], "private-token");
    frames(
        &mut socket,
        &[json!({"id":1,"connect":{"expires":expires,"ttl":2,"ping":25,"pong":true}})],
    )
    .await;
    let subscribe = command(&mut socket).await;
    assert_eq!(subscribe["subscribe"]["channel"], "chatrooms.33.v2");
    let mut wrong = push("ChatMessage", message("wrong"));
    wrong["push"]["channel"] = json!("chatrooms.22.v2");
    frames(
        &mut socket,
        &[
            json!({"id":2,"subscribe":{}}),
            wrong,
            push("ChatMessage", message("b")),
            push("ChatMessage", message("c")),
            json!({}),
        ],
    )
    .await;
    assert_eq!(command(&mut socket).await, json!({}));
    socket
}

async fn page(client: &Client, url: &str) -> ChatPage {
    let response = client
        .get(url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let body = response.text().await.unwrap();
    assert!(!body.contains("private"));
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn reconnects_with_live_overlap_during_media_failure_and_drains_on_stop() {
    let dir = tempdir().unwrap();
    store::save(dir.path(), &[("example".to_owned(), true)].into()).unwrap();
    let connection = async |Json(body): Json<Value>| {
        assert_eq!(body["client"]["id"].as_str().unwrap().len(), 36);
        Json(json!({"data":{"connections":[{
            "provider":"centrifugo",
            "credentials":{"url":"wss://realtime.test.platform.kick.com/connection/websocket"}
        }]}}))
    };
    let token = async || Json(json!({"data":{"token":"private-token"}}));
    let history = async || Json(json!({"data":{"messages":[message("b"),message("a")]}}));
    let platform = Router::new()
        .route("/realtime/channels/22/chat/connection", post(connection))
        .route("/realtime/auth/connection", post(token))
        .route("/chat/22/history", get(history));
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let feed = Feed {
        api: format!("http://{}", api.local_addr().unwrap()),
        socket: format!("ws://{}", ws.local_addr().unwrap())
            .parse()
            .unwrap(),
    };
    let platform_task = tokio::spawn(async move { axum::serve(api, platform).await.unwrap() });
    let (stop, stopped) = oneshot::channel();
    let (app, manage) = open(crate::storage::Storage::fixture(dir.path()), feed, stopped).unwrap();
    let manager = tokio::spawn(manage);
    let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", local.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(local, app).await.unwrap() });
    let client = Client::builder().no_proxy().build().unwrap();
    let history =
        format!("{base}/recordings/kick/stream/chat?start_us=0&end_us=9223372036854775807");
    let subscription = format!("{base}/subscriptions/kick/example");
    let _silent = timeout(Duration::from_secs(12), async {
        let mut first = subscribe(&ws, true).await;
        let renewal = command(&mut first).await;
        assert_eq!(renewal["refresh"]["token"], "private-token");
        frames(
            &mut first,
            &[
                push("MessageDeleted", json!({"message":{"id":"b"}})),
                json!({"id":3,"refresh":{"expires":true,"ttl":2700}}),
                push("ChatMessage", message("d")),
                json!({"push":{"disconnect":{"code":3001}}}),
            ],
        )
        .await;
        let mut second = subscribe(&ws, false).await;
        frames(&mut second, &[push("ChatMessage", message("e")), json!({})]).await;
        assert_eq!(command(&mut second).await, json!({}));
        let status: Subscription = serde_json::from_slice(
            &client
                .get(&subscription)
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(status.error, Some(SubscriptionError::Media));
        assert_eq!(status.chat, Some(ChatStatus::Live));
        loop {
            let active = page(&client, &history).await;
            if active.entries.len() >= 6 {
                assert_eq!(active.entries.len(), 6);
                assert!(
                    active
                        .gaps
                        .iter()
                        .any(|gap| gap.reason == "disconnect" && gap.end_us.is_some())
                );
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        let first = page(&client, &format!("{history}&limit=2")).await;
        let cursor = first.next.unwrap();
        let next = page(
            &client,
            &format!(
                "{history}&after_us={}&after_sequence={}&through_sequence={}",
                cursor.after_us, cursor.after_sequence, cursor.through_sequence
            ),
        )
        .await;
        assert_eq!(next.entries.len(), 4);
        let bodies: Vec<_> = first
            .entries
            .iter()
            .chain(&next.entries)
            .filter_map(|entry| match &entry.event {
                ChatEvent::Message(m) => Some(m.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(bodies, ["text a", "text b", "text c", "text d", "text e"]);
        assert_eq!(
            first.entries[1].deleted_at_us,
            Some(next.entries[3].broadcast_us)
        );
        assert!(matches!(next.entries[3].event, ChatEvent::Delete { .. }));
        second
    })
    .await
    .unwrap();

    // No close frame or heartbeats on the second socket. An idle timeout
    // should force a new connection even during media retries.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(36)).await;
    tokio::time::resume();
    timeout(Duration::from_secs(8), async {
        let mut third = subscribe(&ws, false).await;
        // Leave a final accepted event queued for the writer and hold the
        // socket open through deletion of the subscription.
        frames(&mut third, &[push("ChatMessage", message("f")), json!({})]).await;
        assert_eq!(command(&mut third).await, json!({}));
        let response = timeout(Duration::from_secs(2), client.delete(&subscription).send())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), 204);
        assert_eq!(page(&client, &history).await.entries.len(), 7);
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    manager.await.unwrap();
    server.abort();
    platform_task.abort();
}
