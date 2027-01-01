//! Kick discovery for the daemon and probe. Issued URLs stay inside the daemon.

pub(crate) mod capture;
pub(crate) mod chat;
mod media;

use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Read};
use std::time::Duration;

use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use reqwest::{
    Client, RequestBuilder, Url,
    header::{COOKIE, HeaderValue},
    redirect,
};
use serde_json::Value;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{Instant, sleep, sleep_until, timeout};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(super) struct Broadcast {
    pub id: String,
    master: Option<Url>,
    pub channel_id: u64,
    pub chatroom_id: Option<u64>,
    pub start_utc_us: Option<i64>,
}

impl Broadcast {
    /// Check the selected media window before reporting a usable live
    /// session. The subscription API must never expose either signed URL.
    pub(super) async fn check_media(&self, client: &Client) -> Result<capture::Selection> {
        let source =
            media::select(client, self.master.as_ref().ok_or("missing playback URL")?).await?;
        let window = media::window(client, &source.playlist).await?;
        Ok(capture::Selection {
            client: client.clone(),
            source,
            window,
        })
    }

    pub(super) fn renew(&self, next: Option<Self>) -> Result<Self> {
        let next = next.ok_or("broadcast ended")?;
        if next.channel_id != self.channel_id || next.id != self.id {
            return Err("broadcast changed, start a new recording".into());
        }
        Ok(next)
    }
}

pub(super) fn channel_slug(input: &OsStr) -> Result<String> {
    let value = input.to_str().ok_or("expected a Kick channel URL")?;
    let slug = value
        .strip_prefix("https://kick.com/")
        .or_else(|| value.strip_prefix("https://www.kick.com/"))
        .ok_or("expected a Kick channel URL")?;
    let slug = slug.strip_suffix('/').unwrap_or(slug);
    if !valid_slug(slug) {
        return Err("expected one Kick channel slug".into());
    }
    Ok(slug.to_ascii_lowercase())
}

pub(super) fn valid_slug(slug: &str) -> bool {
    (1..=25).contains(&slug.len())
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn start_time(value: &str) -> Option<i64> {
    // Kick's /info endpoint gives UTC wall time without a zone. Honor
    // explicit offsets as well, independently of the daemon's local zone.
    let timestamp = value
        .parse::<Timestamp>()
        .or_else(|_| {
            let utc = DateTime::strptime("%Y-%m-%d %H:%M:%S", value)?;
            TimeZone::UTC.to_timestamp(utc)
        })
        .ok()?;
    Some(timestamp.as_microsecond())
}

pub(super) fn valid_broadcast_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(super) fn broadcast(info: &Value, channel: &str) -> Result<Option<Broadcast>> {
    if info["slug"] != channel {
        return Err("unexpected channel in Kick response".into());
    }
    let stream = info.get("livestream").ok_or("missing livestream field")?;
    if stream.is_null() {
        return Ok(None);
    }
    if stream["is_live"] != true {
        return Err("unconfirmed broadcast state".into());
    }
    let id = stream["vod_id"]
        .as_str()
        .filter(|id| valid_broadcast_id(id))
        .ok_or("invalid or missing broadcast ID")?;
    // Public chat can still be recorded while playback is unavailable.
    let master = info["playback_url"]
        .as_str()
        .and_then(|url| media::master_url(url).ok());
    Ok(Some(Broadcast {
        id: id.to_owned(),
        master,
        channel_id: info["id"].as_u64().ok_or("missing channel ID")?,
        chatroom_id: info["chatroom"]["id"].as_u64(),
        start_utc_us: stream["start_time"].as_str().and_then(start_time),
    }))
}

// Never propagate reqwest errors or parser snippets. A URL may contain
// authorization in either its query or its path.
async fn read(request: RequestBuilder, limit: usize, stage: &str) -> Result<Vec<u8>> {
    let mut response = request
        .send()
        .await
        .map_err(|_| io::Error::other(format!("{stage} request failed")))?;
    if response.status() != 200 {
        return Err(format!("{stage} returned HTTP {}", response.status().as_u16()).into());
    }
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| io::Error::other(format!("{stage} read failed")))?
    {
        if chunk.len() > limit - data.len() {
            return Err(format!("{stage} exceeded size limit").into());
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

fn viewer_cookie(input: impl Read) -> Result<HeaderValue> {
    const LIMIT: usize = 32 * 1024;
    let mut bytes = Vec::new();
    input.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err("Kick cookie exceeds size limit".into());
    }
    let line = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if !line.contains(&b'=')
        || line.iter().any(u8::is_ascii_control)
        || line
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"cookie:"))
    {
        return Err("expected a single Kick cookie value".into());
    }
    let mut value = HeaderValue::from_bytes(line).map_err(|_| "invalid Kick cookie")?;
    value.set_sensitive(true);
    Ok(value)
}

fn verify_viewer(page: &[u8]) -> Result<()> {
    // The public channel endpoint still succeeds after a session expires.
    let html = std::str::from_utf8(page).map_err(|_| "invalid viewer page")?;
    if html.contains(r#"\"status\":\"unauthenticated\""#) || html.contains(r#"data-testid="login""#)
    {
        return Err("Kick sign-in required again".into());
    }
    if !html.contains(r#"\"status\":\"authenticated\",\"user\":{"#) {
        return Err("could not confirm Kick sign-in state".into());
    }
    Ok(())
}

pub(super) async fn discover(
    client: &Client,
    channel: &str,
    cookie: Option<&HeaderValue>,
) -> Result<Option<Broadcast>> {
    // Never set a default Cookie header on the shared media client. Only
    // these two fixed-origin requests may carry the viewer session.
    let mut request = client.get(format!("https://kick.com/api/v2/channels/{channel}/info"));
    if let Some(cookie) = cookie {
        let page = client
            .get(format!("https://kick.com/{channel}"))
            .header(COOKIE, cookie);
        verify_viewer(&read(page, 4 << 20, "viewer page").await?)?;
        request = request.header(COOKIE, cookie);
    }
    let bytes = read(request, 1 << 20, "channel info").await?;
    let info = serde_json::from_slice(&bytes).map_err(|_| "invalid channel info")?;
    broadcast(&info, channel)
}

async fn vod_status(client: &Client, live: &Broadcast) -> Result<&'static str> {
    let url = Url::parse(&format!(
        "https://web.kick.com/api/v1/channels/{}/videos",
        live.channel_id
    ))?;
    let bytes = read(client.get(url), 2 << 20, "video listing").await?;
    let listing: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid video listing")?;
    let entries = listing["data"].as_array().ok_or("missing video list")?;
    Ok(match entries.iter().find(|item| item["id"] == live.id) {
        Some(item)
            if item["recording_url"]
                .as_str()
                .is_some_and(|link| !link.is_empty()) =>
        {
            "listed with recording URL"
        }
        Some(_) => "listed without recording URL",
        None => "absent from first page",
    })
}

pub(super) fn client() -> Result<Client> {
    Client::builder()
        .user_agent(concat!("Ephemera/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .redirect(redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| "media client initialization failed".into())
}

async fn check(cookie: Option<&HeaderValue>, channel: &str, hd: bool) -> Result<()> {
    let client = client()?;
    let Some(live) = discover(&client, channel, cookie).await? else {
        println!("Channel info HTTP 200, offline");
        return if hd {
            Err("cannot verify offline broadcast".into())
        } else {
            Ok(())
        };
    };
    println!("Channel info HTTP 200, live");
    let master = live.master.as_ref().ok_or("missing playback URL")?;
    let (source, vod) = tokio::join!(media::select(&client, master), vod_status(&client, &live));
    match vod {
        Ok(status) => println!("VOD {status}"),
        Err(error) => println!("VOD unknown ({error})"),
    }
    let mut source = source?;
    source.report();
    let start = Instant::now();
    // Check a fresh master beyond the one-minute guest quality transition.
    let refresh_at = Duration::from_secs(75);
    let mut refreshed = false;
    let mut last_sequence = None;
    let mut seconds = 0.0;
    let mut frames = 0_u64;
    let mut segments = 0_u64;
    let mut last_summary = String::new();
    loop {
        if !refreshed && start.elapsed() >= refresh_at {
            let next = live.renew(discover(&client, channel, cookie).await?)?;
            let renewal =
                media::select(&client, next.master.as_ref().ok_or("missing playback URL")?).await?;
            renewal.report();
            println!(
                "Same broadcast, master URL changed {}, rendition URL changed {}",
                live.master != next.master,
                source.playlist != renewal.playlist
            );
            source = renewal;
            refreshed = true;
            last_summary.clear();
        }
        let window = media::window(&client, &source.playlist).await?;
        let (latest, pending) = media::pending(&window, last_sequence, hd)?;
        for segment in pending {
            let (decoded, summary) = media::sample(&client, &source, segment, hd).await?;
            if last_summary != summary {
                println!("{summary}");
                last_summary = summary;
            }
            frames += u64::from(decoded);
            segments += 1;
            seconds += f64::from(segment.duration);
            if refreshed && (!hd || seconds >= 120.0) {
                println!(
                    "Verified {seconds:.1}s of media across renewal, {segments} segments and {frames} decoded video frames"
                );
                return Ok(());
            }
        }
        last_sequence = Some(latest);
        if window.end_list {
            return Err("stream ended during verification".into());
        }
        if hd || refreshed {
            sleep(Duration::from_secs(window.target_duration.clamp(1, 5))).await;
        } else {
            sleep_until(start + refresh_at).await;
        }
    }
}

fn probe_flags(options: &[OsString]) -> Result<(bool, bool)> {
    let mut login = false;
    let mut hd = false;
    for flag in options {
        match flag.to_str() {
            Some("--cookie-stdin") if !login => login = true,
            Some("--verify-hd") if !hd => hd = true,
            _ => {
                return Err(
                    "expected --probe-kick <channel-url> [--cookie-stdin] [--verify-hd]".into(),
                );
            }
        }
    }
    Ok((login, hd))
}

pub(super) async fn probe(url: &OsStr, options: &[OsString]) -> Result<()> {
    let channel = channel_slug(url)?;
    let (login, hd) = probe_flags(options)?;
    let cookie = if login {
        if io::stdin().is_terminal() {
            return Err("pipe the Kick cookie on stdin to avoid terminal echo".into());
        }
        Some(viewer_cookie(io::stdin().lock())?)
    } else {
        None
    };
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        result = timeout(Duration::from_secs(240), check(cookie.as_ref(), &channel, hd)) =>
            result.unwrap_or_else(|_| Err("Kick probe timed out".into())),
        _ = terminate.recv() => Err("interrupted".into()),
        _ = interrupt.recv() => Err("interrupted".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn continuous_verification_is_independent_of_login() {
        assert_eq!(probe_flags(&[]).unwrap(), (false, false));
        assert_eq!(probe_flags(&["--verify-hd".into()]).unwrap(), (false, true));
        assert_eq!(
            probe_flags(&["--cookie-stdin".into()]).unwrap(),
            (true, false)
        );
        assert_eq!(
            probe_flags(&["--cookie-stdin".into(), "--verify-hd".into()]).unwrap(),
            (true, true)
        );
    }

    #[test]
    fn viewer_cookie_is_a_single_bounded_sensitive_value() {
        let header = viewer_cookie(&b"example=private; second=example\r\n"[..]).unwrap();
        assert!(header.is_sensitive());
        assert!(!format!("{header:?}").contains("private"));
        for malformed in ["", "private", "Cookie: example=private", "a=private\r\nb=c"] {
            let error = viewer_cookie(malformed.as_bytes()).unwrap_err();
            assert!(!error.to_string().contains("private"));
        }
        assert!(viewer_cookie(&vec![b'='; 32769][..]).is_err());
    }

    #[test]
    fn a_public_success_after_expiry_requires_a_new_login() {
        let signed_in = br#"{\"status\":\"authenticated\",\"user\":{}}"#;
        verify_viewer(signed_in).unwrap();
        let guest = br#"{\"status\":\"unauthenticated\"}"#;
        assert!(
            verify_viewer(guest)
                .unwrap_err()
                .to_string()
                .contains("sign-in")
        );
        assert!(verify_viewer(b"<html>unknown state</html>").is_err());
        let mut inconsistent = signed_in.to_vec();
        inconsistent.extend_from_slice(br#"<button data-testid="login">"#);
        assert!(verify_viewer(&inconsistent).is_err());
    }

    #[tokio::test]
    async fn http_failures_do_not_expose_request_uris_or_response_bodies() {
        use axum::{Router, http::StatusCode, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/expired",
                get(async || (StatusCode::UNAUTHORIZED, "private")),
            )
            .route("/denied", get(async || (StatusCode::FORBIDDEN, "private")))
            .route("/large", get(async || "private"));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder().no_proxy().build().unwrap();
        for (path, expected) in [
            ("expired", "viewer page returned HTTP 401"),
            ("denied", "viewer page returned HTTP 403"),
            ("large", "viewer page exceeded size limit"),
        ] {
            let request = client.get(format!("http://{address}/{path}?private"));
            let error = read(request, 3, "viewer page").await.unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
        server.abort();
    }

    #[test]
    fn restrict_channel_urls_to_one_kick_slug() {
        assert_eq!(
            channel_slug(OsStr::new("https://www.kick.com/Some_User-1/")).unwrap(),
            "some_user-1"
        );
        for url in [
            "https://kick.com/",
            "https://kick.com/../other",
            "https://kick.com.evil.invalid/x",
            "https://kick.com/user?token=private",
            "https://kick.com/user/videos",
        ] {
            assert!(channel_slug(OsStr::new(url)).is_err());
        }
    }

    #[test]
    fn broadcast_start_honors_utc_and_offsets() {
        assert_eq!(start_time("1970-01-01 00:00:07"), Some(7_000_000));
        assert_eq!(
            start_time("1970-01-01T01:00:07.123456+01:00"),
            Some(7_123_456)
        );
        for invalid in ["", "1970-02-31 01:02:03", "1970-01-01", "private"] {
            assert_eq!(start_time(invalid), None);
        }
    }

    #[test]
    fn reject_broadcast_ids_that_could_escape_the_archive() {
        for id in [
            "../outside",
            "/absolute",
            ".",
            "..",
            "private?token=x",
            "a\\b",
        ] {
            let info = json!({
                "slug": "example", "id": 42,
                "livestream": {"is_live": true, "vod_id": id},
                "playback_url": "https://test.playback.live-video.net/master.m3u8"
            });
            assert!(broadcast(&info, "example").is_err());
        }
    }

    #[test]
    fn offline_requires_a_matching_channel_and_explicit_null() {
        let mut info = json!({
            "slug": "example", "id": 42, "livestream": null,
            "playback_url": "https://test.playback.live-video.net/master.m3u8",
        });
        assert!(broadcast(&info, "example").unwrap().is_none());
        assert!(broadcast(&info, "other").is_err());
        info["livestream"] = json!({"is_live": false});
        assert!(broadcast(&info, "example").is_err());
        info.as_object_mut().unwrap().remove("livestream");
        assert!(broadcast(&info, "example").is_err());
    }

    #[test]
    fn refresh_follows_the_broadcast_id_across_media_url_changes() {
        let mut info = json!({
            "slug": "example", "id": 42,
            "livestream": {"is_live": true, "id": 123, "vod_id": "recording"},
            "playback_url": "https://test.playback.live-video.net/master.m3u8",
        });
        let first = broadcast(&info, "example").unwrap().unwrap();
        assert_eq!(first.id, "recording");
        info["playback_url"] = json!("https://test.playback.live-video.net/next.m3u8");
        let next = first.renew(broadcast(&info, "example").unwrap()).unwrap();
        assert!(first.master != next.master);
        assert!(first.renew(None).is_err());
        info["id"] = json!(43);
        assert!(first.renew(broadcast(&info, "example").unwrap()).is_err());
        info["id"] = json!(42);
        info["livestream"]["vod_id"] = json!("another-recording");
        assert!(first.renew(broadcast(&info, "example").unwrap()).is_err());
        info["livestream"]["vod_id"] = Value::Null;
        assert!(broadcast(&info, "example").is_err());
    }
}
