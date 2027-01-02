//! Demux the original TS. No remuxing, resampling or frame conversion.

use crate::transport::{Probe, ratio};
use ephemerad::recording::{
    AudioFragment, AudioTrack, Fragment, FragmentId, Quality, Source, SourceFragment, Video,
};
use serde_json::Value;

use super::{
    Job, Result, Track,
    playlist::{self, Delivery},
};

fn codec(stream: &Value) -> Result<String> {
    stream["codec_name"]
        .as_str()
        .and_then(playlist::label)
        .ok_or_else(|| "unknown codec".into())
}

pub(super) async fn inspect(job: &Job, data: &[u8], broadcast: &str) -> Result<SourceFragment> {
    let probe: Probe = serde_json::from_slice(&crate::transport::probe(data, false).await?)?;
    let video = probe.streams.iter().find(|s| s["codec_type"] == "video");
    let mut audio = Vec::new();
    let mut declarations = job.track.audio();
    for stream in probe.streams.iter().filter(|s| s["codec_type"] == "audio") {
        let declaration = declarations.next();
        let language = declaration.and_then(|a| a.language.clone()).or_else(|| {
            stream["tags"]["language"]
                .as_str()
                .and_then(playlist::label)
        });
        let role = declaration.map_or_else(
            || {
                if audio.is_empty() {
                    "main"
                } else {
                    "alternate"
                }
                .into()
            },
            |a| a.role.clone(),
        );
        let id = match declaration {
            Some(a) if matches!(a.delivery, Delivery::Muxed) => a.id.clone(),
            _ => format!("{}-{}", job.track.id(), audio.len()),
        };
        audio.push(AudioTrack {
            source: Source::Live(broadcast.into()),
            id,
            language,
            role,
            codec: codec(stream)?,
            channels: stream["channels"]
                .as_u64()
                .ok_or("missing audio channels")?
                .try_into()?,
            sample_rate: stream["sample_rate"]
                .as_str()
                .ok_or("missing sample rate")?
                .parse()?,
        });
    }
    let primary = match (&*job.track, video) {
        (Track::Video(source), Some(stream)) => {
            if stream["width"] != source.width || stream["height"] != source.height {
                return Err("unexpected video resolution".into());
            }
            stream
        }
        (Track::Audio(_), None) => probe
            .streams
            .iter()
            .find(|s| s["codec_type"] == "audio")
            .ok_or("missing audio")?,
        _ => return Err("unexpected track layout".into()),
    };
    let (1, ticks_per_second) = ratio(&primary["time_base"]).ok_or("missing time base")? else {
        return Err("unsupported time base".into());
    };
    let index = primary["index"].as_u64().ok_or("missing stream index")?;
    let mut packets = probe.packets.iter().filter(|p| p.stream_index == index);
    let first = packets.next().ok_or("no packets")?;
    let first_pts = first.pts.ok_or("missing presentation time")?;
    let mut last = first_pts;
    let mut count = 0;
    let mut pts_sorted = Vec::new();
    for p in std::iter::once(first).chain(packets) {
        if p.flags.contains('C') {
            return Err("corrupt packet".into());
        }
        let pts = p.pts.ok_or("missing packet timestamp")?;
        let end = pts
            .checked_add(p.duration.unwrap_or(0))
            .ok_or("packet timestamp overflow")?;
        last = last.max(end);
        pts_sorted.push(pts);
        count += 1;
    }
    pts_sorted.sort_unstable();
    let seconds = (job.span.end - job.span.start) as f64 / 1_000_000.;
    let observed = last.abs_diff(first_pts) as f64 / f64::from(ticks_per_second);
    let id = |rendition: String| FragmentId {
        source: Source::Live(broadcast.into()),
        rendition,
        sequence: job.sequence,
        discontinuity: job.discontinuity,
    };
    if let (Track::Video(source), Some(stream)) = (&*job.track, video) {
        let (fps_num, fps_den) = ratio(&stream["avg_frame_rate"])
            .or_else(|| ratio(&stream["r_frame_rate"]))
            .ok_or("missing frame rate")?;
        let fps = f64::from(fps_num) / f64::from(fps_den);
        if (observed - seconds).abs() * fps > 1.5 || (f64::from(count) - seconds * fps).abs() > 1.5
        {
            return Err("incomplete video duration".into());
        }
        let frame_shortfall = (f64::from(count) - seconds * fps).abs() > 0.5;
        let max_gap_ticks = 1.5 * f64::from(ticks_per_second) / fps;
        let interior_drop = pts_sorted
            .windows(2)
            .any(|w| (w[1] - w[0]) as f64 > max_gap_ticks);
        let video = Video {
            codec: codec(stream)?,
            width: source.width.try_into()?,
            height: source.height.try_into()?,
            fps_num,
            fps_den,
        };
        let rendition = format!("{}x{}-{}-{}", source.width, source.height, fps_num, fps_den);
        Ok(SourceFragment::Video(Fragment {
            id: id(rendition),
            video,
            audio,
            needs_preroll: !first.flags.contains('K'),
            quality: if (source.frame_rate > 0. && fps + 0.15 < source.frame_rate)
                || frame_shortfall
                || interior_drop
            {
                Quality::Degraded
            } else {
                job.quality
            },
            first_pts,
            first_dts: first.dts,
            ticks_per_second,
        }))
    } else {
        if (observed - seconds).abs() > 0.08 {
            return Err("incomplete audio duration".into());
        }
        Ok(SourceFragment::Audio(AudioFragment {
            id: id(job.track.id().into()),
            tracks: audio,
            first_pts,
            first_dts: first.dts,
            ticks_per_second,
        }))
    }
}
