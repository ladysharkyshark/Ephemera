//! All platform traffic belongs to ephemerad. The desktop talks to one
//! configured HTTP origin, including when handed a new manifest URL.

use std::{sync::Arc, time::Duration};

use ephemera_api::{
    NewSubscription, Subscription, SubscriptionEdit,
    chat::{ChatPage, ChatQuery},
    playback::{PlaybackSession, RecordingSummary},
    storage::StorageStatus,
};
use iced::{
    futures::{SinkExt, Stream},
    stream,
};
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url, redirect::Policy};
use serde::de::DeserializeOwned;

#[derive(Debug, Clone, Copy)]
pub enum Error {
    Offline,
    Invalid,
    Status(StatusCode),
}

impl Error {
    pub fn message(self) -> &'static str {
        match self {
            Self::Offline => "Cannot reach the daemon. Check the server address and connection.",
            Self::Invalid => "The daemon returned an invalid response.",
            Self::Status(StatusCode::NOT_FOUND) => "This item is no longer available.",
            Self::Status(StatusCode::CONFLICT) => {
                "No playable video yet. Try again after capture advances."
            }
            Self::Status(StatusCode::GONE) => "The playback session expired. Reopen to continue.",
            Self::Status(StatusCode::TOO_MANY_REQUESTS) => {
                "Too many open players. Close one and retry."
            }
            Self::Status(StatusCode::SERVICE_UNAVAILABLE) => {
                "The daemon is verifying the recording. Try again shortly."
            }
            Self::Status(StatusCode::BAD_REQUEST) => "Enter a Kick channel name or channel URL.",
            Self::Status(_) => "The daemon could not complete this request.",
        }
    }
}

pub type Reply<T> = Result<T, Error>;

#[derive(Debug, Clone)]
pub enum Edit {
    Add(String),
    Enable(String, bool),
    Remove(String),
}

#[derive(Clone)]
pub struct Server {
    http: Client,
    origin: Url,
}

impl Server {
    pub fn new(address: &str) -> Result<Self, &'static str> {
        let message = "Expected an HTTP or HTTPS daemon origin such as http://127.0.0.1:8787";
        let origin = Url::parse(address).map_err(|_| message)?;
        if !matches!(origin.scheme(), "http" | "https")
            || !origin.has_host()
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err(message);
        }
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(35))
            .redirect(Policy::none())
            .build()
            .map_err(|_| "Could not initialize the HTTP client")?;
        Ok(Self { http, origin })
    }

    pub fn address(&self) -> &str {
        self.origin.as_str().trim_end_matches('/')
    }

    fn url(&self, parts: &[&str]) -> Url {
        let mut url = self.origin.clone();
        url.path_segments_mut().unwrap().clear().extend(parts);
        url
    }

    pub fn key(&self, broadcast: &str) -> String {
        self.url(&["recordings", "kick", broadcast]).into()
    }

    pub async fn library(self) -> Reply<Vec<RecordingSummary>> {
        get(self.http.get(self.url(&["recordings"]))).await
    }

    pub async fn storage(self) -> Reply<Arc<StorageStatus>> {
        get(self.http.get(self.url(&["storage"])))
            .await
            .map(Arc::new)
    }

    pub async fn chat(self, broadcast: String, query: ChatQuery) -> Reply<Arc<ChatPage>> {
        let url = self.url(&["recordings", "kick", &broadcast, "chat"]);
        let page: ChatPage = get(self.http.get(url).query(&query)).await?;
        if page.broadcast_id != broadcast
            || page.entries.len() > usize::from(query.limit.unwrap_or(100))
            || !page
                .entries
                .is_sorted_by_key(|e| (e.broadcast_us, e.sequence))
            || page
                .entries
                .iter()
                .any(|e| !(0..query.end_us).contains(&e.broadcast_us))
        {
            return Err(Error::Invalid);
        }
        Ok(Arc::new(page))
    }

    pub async fn edit(self, edit: Edit) -> Reply<()> {
        let request = match edit {
            Edit::Add(input) => {
                let channel = input.trim();
                let url = if channel.contains("://") {
                    channel.to_owned()
                } else {
                    format!("https://kick.com/{channel}")
                };
                self.http
                    .post(self.url(&["subscriptions"]))
                    .json(&NewSubscription { url, enabled: true })
            }
            Edit::Enable(channel, enabled) => self
                .http
                .patch(self.url(&["subscriptions", "kick", &channel]))
                .json(&SubscriptionEdit { enabled }),
            Edit::Remove(channel) => {
                self.http
                    .delete(self.url(&["subscriptions", "kick", &channel]))
            }
        };
        send(request).await?;
        Ok(())
    }

    pub async fn session(
        self,
        broadcast: String,
        active: Option<String>,
    ) -> Reply<Arc<PlaybackSession>> {
        let request = match &active {
            Some(id) => self.http.get(self.url(&["playback", id])),
            None => self
                .http
                .post(self.url(&["recordings", "kick", &broadcast, "playback"])),
        };
        let session: PlaybackSession = get(request).await?;
        if session.detail.recording.broadcast_id != broadcast
            || session.detail.recording.platform != "kick"
            || active.as_ref().is_some_and(|id| id != &session.id)
            || session.id.is_empty()
            || !session
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || session.windows.is_empty()
            || session.detail.ranges.is_empty()
        {
            return Err(Error::Invalid);
        }
        // Both lists use half-open, ordered microsecond ranges. Reject bad
        // clocks before feeding them to a slider or the seek calculations.
        let mut last = 0;
        let mut previous = 0;
        for r in &session.detail.ranges {
            if r.playback_us.start < last
                || r.broadcast_us.start < previous
                || r.playback_us.is_empty()
                || r.broadcast_us.is_empty()
                || r.playback_us.end - r.playback_us.start
                    != r.broadcast_us.end - r.broadcast_us.start
            {
                return Err(Error::Invalid);
            }
            last = r.playback_us.end;
            previous = r.broadcast_us.end;
        }
        let mut ranges = session.detail.ranges.iter();
        for (i, window) in session.windows.iter().enumerate() {
            if window.manifest_url != format!("/playback/{}/manifest.mpd?window={i}", session.id)
                || window.playback_us.is_empty()
            {
                return Err(Error::Invalid);
            }
            let mut time = window.playback_us.start;
            while time < window.playback_us.end {
                let range = ranges.next().ok_or(Error::Invalid)?;
                if range.playback_us.start != time {
                    return Err(Error::Invalid);
                }
                time = range.playback_us.end;
            }
            if time != window.playback_us.end {
                return Err(Error::Invalid);
            }
        }
        if ranges.next().is_some() {
            return Err(Error::Invalid);
        }
        Ok(Arc::new(session))
    }

    pub async fn release(self, id: String) {
        // Sessions have a server-side idle lease if the daemon has gone away.
        let _ = self
            .http
            .delete(self.url(&["playback", &id]))
            .timeout(Duration::from_secs(2))
            .send()
            .await;
    }

    /// The daemon emits complete subscription arrays in one data line.
    /// Axum keepalives are comments. HTTP chunks can split a UTF-8 string.
    pub fn events(self) -> impl Stream<Item = Reply<Vec<Subscription>>> {
        stream::channel(4, async move |mut output| {
            loop {
                let response = self.http.get(self.url(&["events"])).send().await;
                if let Ok(mut response) = response
                    && response.status().is_success()
                {
                    let mut line = Vec::new();
                    'read: while let Ok(Some(chunk)) = response.chunk().await {
                        for byte in chunk {
                            if byte == b'\n' {
                                if let Some(data) = line.strip_prefix(b"data:") {
                                    let Ok(rows) = serde_json::from_slice(data) else {
                                        break 'read;
                                    };
                                    if output.send(Ok(rows)).await.is_err() {
                                        return;
                                    }
                                }
                                line.clear();
                            } else if line.len() < 4 << 20 {
                                line.push(byte);
                            } else {
                                break 'read;
                            }
                        }
                    }
                }
                if output.send(Err(Error::Offline)).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        })
    }
}

async fn send(request: RequestBuilder) -> Reply<Response> {
    let response = request
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| Error::Offline)?;
    if !response.status().is_success() {
        return Err(Error::Status(response.status()));
    }
    Ok(response)
}

async fn get<T: DeserializeOwned>(request: RequestBuilder) -> Reply<T> {
    send(request)
        .await?
        .json()
        .await
        .map_err(|_| Error::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keys_use_the_canonical_daemon_origin() {
        for invalid in [
            "file:///tmp/example",
            "https://name:pass@dvr.example/",
            "https://dvr.example/recordings",
            "https://dvr.example/?token=private",
            "http://dvr.example/#id",
        ] {
            assert!(Server::new(invalid).is_err());
        }
        let server = Server::new("https://DVR.example:443/").unwrap();
        assert_eq!(server.address(), "https://dvr.example");
        assert_eq!(
            server.key("a/b?#"),
            "https://dvr.example/recordings/kick/a%2Fb%3F%23"
        );
    }
}
