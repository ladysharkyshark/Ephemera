//! One request maps one verified transport stream into one fMP4 track.
//! FFmpeg writes the sample table and preserves decode order. Only the
//! sequence and decode origin of the self-contained fragment need rebasing.

use std::ops::Range;

use axum::body::Bytes;
use ephemerad::recording::Result;
use iso_639::Language;
use tokio::process::Command;

use super::dash::Selection;
use crate::transport::{self, Probe};

pub(super) async fn package(
    source: &[u8],
    selection: &Selection,
    number: u32,
    init: bool,
) -> Result<Bytes> {
    let segment = &selection.segment;
    let probe: Probe = serde_json::from_slice(&transport::probe(source, false).await?)?;
    let kind = if segment.audio.is_some() {
        "audio"
    } else {
        "video"
    };
    let stream = probe
        .streams
        .iter()
        .filter(|s| s["codec_type"] == kind)
        .nth(segment.audio.unwrap_or(0))
        .ok_or("missing stream")?;
    let index = stream["index"].as_u64().ok_or("missing stream index")?;
    let packet = probe
        .packets
        .iter()
        .find(|p| p.stream_index == index)
        .ok_or("missing samples")?;
    if !packet.flags.contains('K') || packet.flags.contains('C') {
        return Err("not a random access point".into());
    }
    if transport::ratio(&stream["time_base"]) != Some((1, segment.ticks_per_second)) {
        return Err("inconsistent source clock".into());
    }
    let dts = packet
        .dts
        .or(packet.pts)
        .ok_or("missing decode timestamp")?;
    let mut command = Command::new("ffmpeg");
    command.args([
        "-v",
        "error",
        "-nostdin",
        "-protocol_whitelist",
        "pipe",
        "-f",
        "mpegts",
        "-i",
        "pipe:0",
        "-map",
        &format!("0:{index}"),
        "-map_metadata",
        "-1",
        "-c",
        "copy",
    ]);
    let timescale = match stream["codec_name"].as_str() {
        Some("h264" | "hevc") if segment.audio.is_none() => {
            let tag = if stream["codec_name"] == "h264" {
                "avc1"
            } else {
                "hvc1"
            };
            command.args(["-tag:v", tag, "-video_track_timescale", "90000"]);
            90_000
        }
        Some("aac") if segment.audio.is_some() => {
            command.args(["-tag:a", "mp4a", "-bsf:a", "aac_adtstoasc"]);
            // MP4 mdhd needs ISO 639-2. The playlist may be the only
            // source of a language, and can include a region (e.g. es-MX).
            let language = selection
                .language
                .as_deref()
                .and_then(|s| s.split('-').next())
                .and_then(|s| Language::from_str(&s.to_ascii_lowercase()));
            if let Some(code) = language
                .as_ref()
                .and_then(|lang| lang.alpha3_t().or_else(|| lang.alpha3_b()))
                .or_else(|| {
                    stream["tags"]["language"]
                        .as_str()
                        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_lowercase()))
                })
            {
                command.args(["-metadata:s:a:0", &format!("language={code}")]);
            }
            stream["sample_rate"]
                .as_str()
                .ok_or("missing sample rate")?
                .parse::<u32>()?
        }
        _ => return Err("unsupported source codec".into()),
    };
    // delay_moov waits for AAC's AudioSpecificConfig. One fragment at EOF,
    // movie-fragment-relative offsets, no edit list or file-relative trailer.
    command.args([
        "-use_editlist",
        "0",
        "-movflags",
        "delay_moov+frag_custom+default_base_moof+skip_trailer",
        "-f",
        "mp4",
        "pipe:1",
    ]);
    let mut bytes = transport::run(&mut command, source, 20 << 20).await?;
    let moov = child(&bytes, *b"moov")?;
    let moof = child(&bytes, *b"moof")?;
    let mdat = child(&bytes, *b"mdat")?;
    if moov.end + 8 != moof.start || moof.end + 8 != mdat.start || mdat.end != bytes.len() {
        return Err("unexpected fragment layout".into());
    }
    if init {
        return Ok(Bytes::copy_from_slice(&bytes[..moov.end]));
    }

    // Anchor every segment independently. Muxed audio uses the *video*
    // anchor, even if its first packet starts before that video's PTS.
    let ticks = i128::from(segment.ticks_per_second);
    let elapsed = i128::from(segment.file.span.start) - i128::from(selection.origin);
    let delta = i128::from(dts) - i128::from(segment.first_pts);
    let units = (elapsed * ticks + delta * 1_000_000) * i128::from(timescale);
    let decode = u64::try_from((units + ticks * 500_000).div_euclid(ticks * 1_000_000))?;
    let fragment = &mut bytes[moof];
    let mfhd = child(fragment, *b"mfhd")?;
    let traf = child(fragment, *b"traf")?;
    if mfhd.len() != 8 {
        return Err("invalid sequence field".into());
    }
    fragment[mfhd.start + 4..mfhd.end].copy_from_slice(&number.to_be_bytes());
    let track = &mut fragment[traf];
    let tfdt = child(track, *b"tfdt")?;
    if tfdt.len() != 12 || track[tfdt.start] != 1 {
        return Err("invalid decode time".into());
    }
    track[tfdt.start + 4..tfdt.end].copy_from_slice(&decode.to_be_bytes());
    Ok(Bytes::from(bytes).slice(moov.end..))
}

// Only the bounded output of our own muxer is accepted. Walk immediate
// children by length so a fourcc in the compressed payload is never edited.
fn child(data: &[u8], name: [u8; 4]) -> Result<Range<usize>> {
    let mut start = 0;
    while let Some(header) = data.get(start..start + 8) {
        let size = u32::from_be_bytes(header[..4].try_into()?) as usize;
        if size < 8 || size > data.len() - start {
            return Err("invalid MP4 box length".into());
        }
        if header[4..] == name {
            return Ok(start + 8..start + size);
        }
        start += size;
    }
    Err("missing MP4 box".into())
}
