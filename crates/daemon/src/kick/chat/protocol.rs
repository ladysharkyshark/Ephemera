//! Guest access to Kick's Centrifugo JSON transport.

use std::time::Duration;

use ephemera_api::chat::ChatStatus;
use ephemerad::recording::{ChatUpdate, ObservedEvent};
use futures_util::{SinkExt, StreamExt};
use jiff::Timestamp;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

use super::events;
use crate::kick::{Result, read};

const LIMIT: usize = 1 << 20;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(crate) struct Service {
    client: Client,
    api: String,
    #[cfg(test)]
    test_socket: Option<Url>,
}

fn endpoint(data: &Value) -> Result<Url> {
    let raw = data["data"]["connections"]
        .as_array()
        .and_then(|list| list.iter().find(|item| item["provider"] == "centrifugo"))
        .and_then(|entry| entry["credentials"]["url"].as_str())
        .ok_or("missing chat endpoint")?;
    let url = Url::parse(raw).map_err(|_| "invalid chat endpoint")?;
    if url.scheme() != "wss"
        || url.port().is_some()
        || url.password().is_some()
        || !url.username().is_empty()
        || url.path() != "/connection/websocket"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url
            .host_str()
            .and_then(|h| h.strip_prefix("realtime."))
            .and_then(|h| h.strip_suffix(".platform.kick.com"))
            .is_some_and(|region| {
                !region.is_empty()
                    && region
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
    {
        return Err("unsupported chat endpoint".into());
    }
    Ok(url)
}

impl Service {
    pub(crate) fn new(client: Client) -> Self {
        Self {
            client,
            api: "https://web.kick.com/api/v1".into(),
            #[cfg(test)]
            test_socket: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn local(api: String, socket: Url) -> Self {
        Self {
            client: Client::new(),
            api,
            test_socket: Some(socket),
        }
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        let request = self
            .client
            .post(format!("{}/realtime/{path}", self.api))
            .header("content-type", "application/json")
            .header("x-app-platform", "web")
            .header("origin", "https://kick.com")
            .body(body.to_string());
        let bytes = read(request, LIMIT, "chat connection").await?;
        serde_json::from_slice(&bytes).map_err(|_| "invalid chat response".into())
    }

    async fn token(&self, id: &str) -> Result<String> {
        let data = self
            .post("auth/connection", json!({"client_id":id}))
            .await?;
        data["data"]["token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "missing chat token".into())
    }

    async fn connect(&self, channel_id: u64, id: &str) -> Result<Socket> {
        let response = self
            .post(
                &format!("channels/{channel_id}/chat/connection"),
                json!({
                    "client":{"id":id,"type":"web"},
                    "capabilities":{"accepted_providers":[{"provider":"centrifugo"}]}
                }),
            )
            .await?;
        let url = endpoint(&response)?;
        #[cfg(test)]
        let url = self.test_socket.as_ref().unwrap_or(&url);
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|_| "invalid chat request")?;
        request
            .headers_mut()
            .insert("origin", "https://kick.com".parse()?);
        let config = WebSocketConfig::default()
            .max_message_size(Some(LIMIT))
            .max_frame_size(Some(LIMIT));
        let (mut socket, _) = connect_async_with_config(request, Some(config), false)
            .await
            .map_err(|_| "chat socket unavailable")?;

        let command = json!({"id":1,"connect":{"token":self.token(id).await?,"name":"ephemera"}});
        send(&mut socket, command).await?;
        Ok(socket)
    }

    async fn history(&self, channel: u64) -> Result<Vec<ObservedEvent>> {
        let request = self
            .client
            .get(format!("{}/chat/{channel}/history", self.api))
            .header("x-app-platform", "web");
        let data = read(request, 4 * LIMIT, "chat history").await?;
        let response = serde_json::from_slice(&data).map_err(|_| "invalid chat history")?;
        Ok(events::history(&response, channel))
    }

    pub(super) async fn session(
        &self,
        channel: u64,
        room: u64,
        updates: &mpsc::Sender<ChatUpdate>,
        status: &(impl Fn(ChatStatus) + Sync),
    ) -> Result<()> {
        let client_id = std::fs::read_to_string("/proc/sys/kernel/random/uuid")?;
        let id = client_id.trim();
        let topic = format!("chatrooms.{room}.v2");
        let mut socket = timeout(Duration::from_secs(25), self.connect(channel, id)).await??;
        let mut pending = Some((1, Instant::now() + COMMAND_TIMEOUT));
        let mut subscribed = false;
        let mut pong = false;
        let mut idle = COMMAND_TIMEOUT;
        let mut refresh = None;
        let mut next_id = 3;
        let mut last_read = Instant::now();
        loop {
            let idle_deadline = last_read + idle;
            let deadline = pending.map_or(idle_deadline, |(_, ack)| ack.min(idle_deadline));
            let incoming = tokio::select! {
                biased;
                _ = sleep_until(deadline) => return Err("chat socket timed out".into()),
                _ = sleep_until(refresh.unwrap_or(deadline)), if refresh.is_some() && pending.is_none() => {
                    let token = timeout(COMMAND_TIMEOUT,self.token(id)).await??;
                    send(&mut socket, json!({"id":next_id,"refresh":{"token":token}})).await?;
                    pending = Some((next_id,Instant::now()+COMMAND_TIMEOUT));
                    refresh = None;
                    next_id += 1;
                    continue;
                }
                incoming = socket.next() => incoming,
            };
            last_read = Instant::now();
            let received_utc_us = Timestamp::now().as_microsecond();
            let text = match incoming {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => return Err("chat socket closed".into()),
            };
            // Acknowledgements and publications can share a WebSocket frame.
            for line in text.lines() {
                let value: Value = serde_json::from_str(line).map_err(|_| "invalid chat frame")?;
                if value.as_object().is_some_and(|map| map.is_empty()) {
                    if pong {
                        send(&mut socket, json!({})).await?;
                    }
                    if subscribed {
                        updates
                            .send(ChatUpdate::Batch {
                                received_utc_us,
                                from_history: false,
                                events: Vec::new(),
                            })
                            .await?;
                    }
                } else if let Some(push) = value.get("push") {
                    if push.get("disconnect").is_some() || push.get("unsubscribe").is_some() {
                        return Err("chat subscription lost".into());
                    }
                    if subscribed
                        && push["channel"] == topic
                        && let Some(event) = events::publication(&push["pub"]["data"], room)
                    {
                        // Persist before processing any later disconnect in this frame.
                        updates
                            .send(ChatUpdate::Batch {
                                received_utc_us,
                                from_history: false,
                                events: vec![event],
                            })
                            .await?;
                    }
                } else {
                    let (command, _) = pending.take().ok_or("unexpected chat response")?;
                    if value["id"] != command || value.get("error").is_some() {
                        return Err("chat command rejected".into());
                    }
                    match command {
                        1 => {
                            let options = &value["connect"];
                            refresh = refresh_at(options)?;
                            let ping = options["ping"].as_u64().unwrap_or(25).clamp(1, 120);
                            idle = Duration::from_secs(ping + 10);
                            pong = options["pong"] == true;
                            send(&mut socket, json!({"id":2,"subscribe":{"channel":topic}}))
                                .await?;
                            pending = Some((2, Instant::now() + COMMAND_TIMEOUT));
                        }
                        2 if value["subscribe"].is_object() => {
                            subscribed = true;
                            updates.send(ChatUpdate::Connected(received_utc_us)).await?;
                            status(ChatStatus::Live);
                            // Subscribe first so the socket buffers new messages while
                            // we backfill the most recent page in chronological order.
                            if let Ok(Ok(recent)) =
                                timeout(Duration::from_secs(5), self.history(channel)).await
                            {
                                updates
                                    .send(ChatUpdate::Batch {
                                        received_utc_us: Timestamp::now().as_microsecond(),
                                        from_history: true,
                                        events: recent,
                                    })
                                    .await?;
                            }
                        }
                        2 => return Err("chat subscription failed".into()),
                        _ => refresh = refresh_at(&value["refresh"])?,
                    }
                }
            }
        }
    }
}

async fn send(socket: &mut Socket, command: Value) -> Result<()> {
    timeout(
        COMMAND_TIMEOUT,
        socket.send(Message::text(command.to_string())),
    )
    .await?
    .map_err(|_| "chat send failed".into())
}

fn refresh_at(options: &Value) -> Result<Option<Instant>> {
    if !options.is_object() {
        return Err("missing chat session options".into());
    }
    if options["expires"] != true {
        return Ok(None);
    }
    let ttl = options["ttl"]
        .as_u64()
        .filter(|&ttl| ttl > 0)
        .ok_or("invalid chat token lifetime")?;
    let delay = ttl.saturating_sub((ttl / 10).clamp(1, 60)).clamp(1, 86400);
    Ok(Some(Instant::now() + Duration::from_secs(delay)))
}

#[test]
fn guest_token_can_only_go_to_the_kick_realtime_service() {
    for raw in [
        "ws://realtime.test.platform.kick.com/connection/websocket",
        "wss://realtime.test.platform.kick.com.other.test/connection/websocket",
        "wss://realtime.test.platform.kick.com:1234/connection/websocket",
        "wss://realtime.test.platform.kick.com/connection/websocket?private",
        "wss://private@realtime.test.platform.kick.com/connection/websocket",
        "wss://realtime.test.platform.kick.com/redirect",
    ] {
        let data = json!({"data":{"connections":[{
            "provider":"centrifugo","credentials":{"url":raw}
        }]}});
        assert_eq!(
            endpoint(&data).unwrap_err().to_string(),
            "unsupported chat endpoint"
        );
    }
}
