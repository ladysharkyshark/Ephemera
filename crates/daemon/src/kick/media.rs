//! Bounded, cookie-free reads of the media delegated by Kick.

use std::fmt::Write;
use std::process::Stdio;
use std::time::Duration;

use m3u8_rs::{
    AlternativeMediaType, MasterPlaylist, MediaPlaylist, MediaSegment, Playlist, Resolution,
    VariantStream,
};
use reqwest::{Client, Url};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

use super::{Result, capture::Audio, read};

const PLAYLIST_LIMIT: usize = 2 << 20;
const SEGMENT_LIMIT: usize = 16 << 20;

#[derive(Clone)]
pub(super) struct Source {
    pub playlist: Url,
    pub height: u64,
    pub width: u64,
    pub frame_rate: f64,
    pub audio_declarations: usize,
    pub audio: Vec<Audio>,
}

impl Source {
    pub fn report(&self) {
        println!(
            "Master HTTP 200, selected {}x{} at {:.3} fps, {} audio declarations",
            self.width, self.height, self.frame_rate, self.audio_declarations
        );
    }
}

fn checked(url: Url) -> Result<Url> {
    #[cfg(test)]
    if url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some() {
        return Ok(url);
    }
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !url
            .host_str()
            .is_some_and(|host| host.ends_with(".live-video.net"))
    {
        return Err("unsupported media origin".into());
    }
    Ok(url)
}

pub(super) fn resolve(base: &Url, path: &str) -> Result<Url> {
    if path.is_empty() {
        return Err("missing media URL".into());
    }
    checked(base.join(path).map_err(|_| "invalid media URL")?)
}

pub(super) fn master_url(value: &str) -> Result<Url> {
    checked(Url::parse(value).map_err(|_| "invalid playback URL")?)
}

fn parse(bytes: &[u8]) -> Result<Playlist> {
    let (remaining, playlist) =
        m3u8_rs::parse_playlist(bytes).map_err(|_| "invalid HLS playlist")?;
    if !remaining.iter().all(u8::is_ascii_whitespace) {
        return Err("incomplete HLS playlist parse".into());
    }
    Ok(playlist)
}

fn best(master: &MasterPlaylist) -> Result<(&VariantStream, Resolution)> {
    master
        .variants
        .iter()
        .filter_map(|v| Some((v, v.resolution?)))
        .filter(|(v, r)| !v.is_i_frame && !v.uri.is_empty() && r.width > 0 && r.height > 0)
        .max_by_key(|(v, resolution)| {
            (
                resolution.height,
                resolution.width,
                (v.frame_rate.unwrap_or_default() * 1000.0) as u64,
                v.bandwidth,
            )
        })
        .ok_or_else(|| "no suitable video rendition".into())
}

pub(super) async fn select(client: &Client, url: &Url) -> Result<Source> {
    let body = read(client.get(url.clone()), PLAYLIST_LIMIT, "master").await?;
    let Playlist::MasterPlaylist(master) = parse(&body)? else {
        return Err("expected an HLS master, received a media playlist".into());
    };
    let (selected, resolution) = best(&master)?;
    let audio_declarations = master
        .alternatives
        .iter()
        .filter(|a| a.media_type == AlternativeMediaType::Audio)
        .count();
    Ok(Source {
        playlist: resolve(url, &selected.uri)?,
        width: resolution.width,
        height: resolution.height,
        frame_rate: selected.frame_rate.unwrap_or_default(),
        audio_declarations,
        audio: Audio::from_master(url, &master, selected),
    })
}

pub(super) async fn window(client: &Client, playlist: &Url) -> Result<MediaPlaylist> {
    let body = read(
        client.get(playlist.clone()),
        PLAYLIST_LIMIT,
        "media playlist",
    )
    .await?;
    let Playlist::MediaPlaylist(playlist) = parse(&body)? else {
        return Err("expected a media playlist".into());
    };
    if playlist.i_frames_only || playlist.target_duration == 0 || playlist.segments.is_empty() {
        return Err("no playable media segments".into());
    }
    if playlist
        .segments
        .iter()
        .any(|seg| seg.key.is_some() || seg.map.is_some() || seg.byte_range.is_some())
    {
        return Err("expected standalone unencrypted TS segments".into());
    }
    Ok(playlist)
}

// Start at the live edge. After the first sample, a continuous check must
// decode every new segment, including those published during rediscovery.
pub(super) fn pending(
    window: &MediaPlaylist,
    previous: Option<u64>,
    continuous: bool,
) -> Result<(u64, &[MediaSegment])> {
    let last = window
        .segments
        .len()
        .checked_sub(1)
        .ok_or("empty media window")?;
    let latest = window
        .media_sequence
        .checked_add(last as u64)
        .ok_or("invalid sequence")?;
    let first = match previous {
        Some(seq) if seq > latest => return Err("media sequence moved backwards".into()),
        Some(seq) if seq == latest => return Ok((latest, &[])),
        Some(seq) if continuous => (seq + 1)
            .checked_sub(window.media_sequence)
            .ok_or("missed media during verification")? as usize,
        _ => last,
    };
    Ok((latest, &window.segments[first..]))
}

pub(super) async fn sample(
    client: &Client,
    source: &Source,
    segment: &MediaSegment,
    hd: bool,
) -> Result<(u32, String)> {
    let url = resolve(&source.playlist, &segment.uri)?;
    let data = segment_bytes(client, url).await?;
    let output = probe(&data, true).await?;
    inspect(&output, source, segment.duration, hd)
}

pub(super) async fn segment_bytes(client: &Client, url: Url) -> Result<Vec<u8>> {
    let data = read(client.get(url), SEGMENT_LIMIT, "segment").await?;
    let (packets, remainder) = data.as_chunks::<188>();
    if packets.is_empty() || !remainder.is_empty() || packets.iter().any(|packet| packet[0] != 0x47)
    {
        return Err("incomplete or invalid MPEG-TS segment".into());
    }
    Ok(data)
}

pub(super) async fn probe(data: &[u8], decode: bool) -> Result<Vec<u8>> {
    let mut command = Command::new("ffprobe");
    command.args(["-v", "error", "-protocol_whitelist", "pipe", "-f", "mpegts"]);
    if decode {
        command.args(["-count_frames", "-show_entries",
            "stream=codec_type,codec_name,width,height,avg_frame_rate,nb_read_frames,sample_rate,channels"]);
    } else {
        // Demux packets for timing and completeness without decoding every
        // frame of every channel. The standalone verification probe decodes.
        command.args(["-show_entries",
            "packet=stream_index,pts,dts,duration,flags:stream=index,codec_type,codec_name,width,height,avg_frame_rate,r_frame_rate,time_base,sample_rate,channels:stream_tags=language"]);
    }
    let mut probe = command
        .args(["-of", "json", "pipe:0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "could not start ffprobe")?;
    let mut input = probe.stdin.take().unwrap();
    let mut stdout = probe.stdout.take().unwrap().take(2 << 20);
    let mut stderr = probe.stderr.take().unwrap().take(4096);
    let mut output = Vec::new();
    let mut errors = Vec::new();
    let status = timeout(Duration::from_secs(15), async {
        let write = async move { input.write_all(data).await };
        let (_, _, _, status) = tokio::try_join!(
            write,
            stdout.read_to_end(&mut output),
            stderr.read_to_end(&mut errors),
            probe.wait()
        )?;
        Ok::<_, std::io::Error>(status)
    })
    .await
    .map_err(|_| "ffprobe timed out")??;
    if !status.success() || !errors.is_empty() {
        return Err("ffprobe rejected segment".into());
    }
    Ok(output)
}

fn inspect(bytes: &[u8], source: &Source, duration: f32, hd: bool) -> Result<(u32, String)> {
    let info: Value = serde_json::from_slice(bytes).map_err(|_| "bad ffprobe output")?;
    let streams = info["streams"].as_array().ok_or("missing streams")?;
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .ok_or("missing video")?;
    if video["width"] != source.width || video["height"] != source.height {
        return Err("sample dimensions differ from selected rendition".into());
    }
    let rate = video["avg_frame_rate"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .and_then(|(frames, seconds)| {
            Some(frames.parse::<u32>().ok()? as f64 / seconds.parse::<u32>().ok()? as f64)
        })
        .filter(|rate| rate.is_finite() && *rate > 0.0)
        .ok_or("unknown video rate")?;
    let decoded = video["nb_read_frames"]
        .as_str()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or("missing video frame count")?;
    if !duration.is_finite() || duration <= 0.0 || decoded == 0 {
        return Err("no playable video in segment".into());
    }
    if hd && (f64::from(decoded) - f64::from(duration) * rate).abs() > 1.5 {
        return Err("frame count does not match advertised segment duration".into());
    }
    if hd && (source.width < 1920 || source.height < 1080 || rate < 59.9) {
        return Err("the highest rendition falls below the 1080p60 verification minimum".into());
    }
    let mut summary = format!(
        "Segment HTTP 200, {}x{} at {rate:.3} fps, {decoded} decoded frames",
        source.width, source.height
    );
    for audio in streams.iter().filter(|s| s["codec_type"] == "audio") {
        let codec = if audio["codec_name"] == "aac" {
            "AAC"
        } else {
            "other"
        };
        let channels = audio["channels"].as_u64().unwrap_or_default();
        let hz = audio["sample_rate"]
            .as_str()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_default();
        write!(summary, "\nAudio {codec}, {channels} channels, {hz} Hz")?;
    }
    Ok((decoded, summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_decode_unseen_segments_across_a_playlist_refresh() {
        let mut window = MediaPlaylist {
            media_sequence: 20,
            segments: vec![MediaSegment::default(); 3],
            ..Default::default()
        };
        assert_eq!(pending(&window, None, true).unwrap().1.len(), 1);
        let (latest, pending_media) = pending(&window, Some(19), true).unwrap();
        assert_eq!((latest, pending_media.len()), (22, 3));
        assert_eq!(pending(&window, Some(20), true).unwrap().1.len(), 2);
        assert!(pending(&window, Some(22), true).unwrap().1.is_empty());
        assert!(pending(&window, Some(23), true).is_err());
        assert!(pending(&window, Some(18), true).is_err());
        assert_eq!(pending(&window, Some(18), false).unwrap().1.len(), 1);
        window.media_sequence = u64::MAX;
        assert!(pending(&window, None, true).is_err());
        window.segments.clear();
        assert!(pending(&window, None, false).is_err());
    }

    #[test]
    fn rank_video_by_dimensions_then_rate_and_bandwidth() {
        let Playlist::MasterPlaylist(master) = parse(
            br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="mix",NAME="Main",LANGUAGE="en",DEFAULT=YES,URI="audio.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=9000000,RESOLUTION=1280x720,FRAME-RATE=60,AUDIO="mix"
low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=1920x1080,FRAME-RATE=60,AUDIO="mix"
source.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=7200000,RESOLUTION=1920x1080,FRAME-RATE=60,AUDIO="mix"
smaller.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=8100000,RESOLUTION=1920x1080,FRAME-RATE=30
slow.m3u8
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=9999999,RESOLUTION=3840x2160,URI="thumbnail.m3u8"
"#,
        )
        .unwrap() else {
            panic!("expected master")
        };
        assert_eq!(best(&master).unwrap().0.uri, "source.m3u8");
        assert_eq!(
            master.alternatives[0].media_type,
            AlternativeMediaType::Audio
        );
    }

    #[test]
    fn select_720p_only_when_it_is_the_best_available_video() {
        let mut master = MasterPlaylist::default();
        assert!(best(&master).is_err());
        for (width, height) in [(854, 480), (1280, 720), (1920, 1080), (3840, 2160)] {
            let resolution = Resolution { width, height };
            master.variants.push(VariantStream {
                uri: format!("{height}.m3u8"),
                resolution: Some(resolution),
                frame_rate: Some(60.0),
                ..Default::default()
            });
            assert_eq!(best(&master).unwrap().1, resolution);
        }
    }

    #[test]
    fn media_links_are_scoped_and_errors_are_redacted() {
        let base = master_url("https://cdn.live-video.net/a/master.m3u8").unwrap();
        assert_eq!(
            resolve(&base, "media.m3u8").unwrap().path(),
            "/a/media.m3u8"
        );
        for invalid in [
            "https://cdn.live-video.net.example.invalid/private",
            "http://cdn.live-video.net/private",
            "//localhost/private",
            "https://private@cdn.live-video.net/segment",
            "https://cdn.live-video.net:8080/private",
        ] {
            let message = resolve(&base, invalid).unwrap_err().to_string();
            assert!(!message.contains("private"));
        }
        assert!(
            !parse(b"invalid private")
                .unwrap_err()
                .to_string()
                .contains("private")
        );
    }

    #[test]
    fn verify_decoded_stream_metadata_instead_of_trusting_playlist_dimensions() {
        let source = Source {
            playlist: master_url("https://cdn.live-video.net/media.m3u8").unwrap(),
            width: 1920,
            height: 1080,
            frame_rate: 60.0,
            audio_declarations: 0,
            audio: Vec::new(),
        };
        let mut streams = serde_json::json!({"streams":[
            {"codec_type":"video", "width":1920, "height":1080, "avg_frame_rate":"60000/1001", "nb_read_frames":"120"},
            {"codec_type":"audio", "codec_name":"aac", "sample_rate":"48000","channels":2}
        ]});
        let (frames, summary) =
            inspect(&serde_json::to_vec(&streams).unwrap(), &source, 2.0, true).unwrap();
        assert_eq!(frames, 120);
        assert!(summary.contains("Audio AAC, 2 channels, 48000 Hz"));
        streams["streams"][0]["nb_read_frames"] = "60".into();
        assert!(inspect(&serde_json::to_vec(&streams).unwrap(), &source, 2.0, true).is_err());
        streams["streams"][0]["avg_frame_rate"] = "30/1".into();
        assert!(inspect(&serde_json::to_vec(&streams).unwrap(), &source, 2.0, true).is_err());
        assert!(inspect(&serde_json::to_vec(&streams).unwrap(), &source, 2.0, false).is_ok());
        streams["streams"][0]["height"] = 720.into();
        assert!(inspect(&serde_json::to_vec(&streams).unwrap(), &source, 2.0, false).is_err());
    }

    #[test]
    fn hd_verification_accepts_higher_resolution_and_frame_rate() {
        let source = Source {
            playlist: master_url("https://cdn.live-video.net/media.m3u8").unwrap(),
            width: 3840,
            height: 2160,
            frame_rate: 120.0,
            audio_declarations: 0,
            audio: Vec::new(),
        };
        let streams = br#"{"streams":[{"codec_type":"video","width":3840,"height":2160,
            "avg_frame_rate":"120/1","nb_read_frames":"240"}]}"#;
        assert_eq!(inspect(streams, &source, 2.0, true).unwrap().0, 240);
    }
}
