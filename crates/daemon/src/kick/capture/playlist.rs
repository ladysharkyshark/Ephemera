use std::fmt::Write;
use std::ops::Range;

use m3u8_rs::{AlternativeMediaType, MasterPlaylist, MediaPlaylist, VariantStream};
use reqwest::Url;
use sha2::{Digest, Sha256};

use super::{Result, media};

#[derive(Clone)]
pub(in crate::kick) struct Audio {
    pub id: String,
    pub language: Option<String>,
    pub role: String,
    pub(super) delivery: Delivery,
}

#[derive(Clone)]
pub(super) enum Delivery {
    Muxed,
    Separate(Url),
    Unavailable,
}

// HLS display strings are untrusted. Retain only short technical labels,
// never paths, queries, or arbitrary playlist text.
pub(super) fn label(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()
        && value.len() <= 80
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_. ,".contains(&b)))
    .then(|| value.replace([' ', ','], "-"))
}

impl Audio {
    pub(in crate::kick) fn from_master(
        master_url: &Url,
        master: &MasterPlaylist,
        selected: &VariantStream,
    ) -> Vec<Self> {
        let mut tracks: Vec<Self> = Vec::new();
        let mut declarations: Vec<_> = master
            .alternatives
            .iter()
            .filter(|a| a.media_type == AlternativeMediaType::Audio)
            .collect();
        declarations.sort_by_key(|a| Some(&a.group_id) != selected.audio.as_ref());
        for a in declarations {
            let delivery = match &a.uri {
                Some(uri) => match media::resolve(master_url, uri) {
                    Ok(_) if *uri == selected.uri => Delivery::Muxed,
                    Ok(_)
                        if master
                            .variants
                            .iter()
                            .any(|v| v.resolution.is_some() && v.uri == *uri) =>
                    {
                        Delivery::Unavailable
                    }
                    Ok(url) => Delivery::Separate(url),
                    Err(_) => Delivery::Unavailable,
                },
                None if Some(&a.group_id) == selected.audio.as_ref() => Delivery::Muxed,
                None => Delivery::Unavailable,
            };
            // Groups for different video bitrates can repeat the same mix.
            // Tokens, paths and group IDs must not change its stored identity.
            let mut hash = Sha256::new();
            for field in [
                Some(a.name.as_str()),
                a.language.as_deref(),
                a.assoc_language.as_deref(),
                a.characteristics.as_deref(),
                a.channels.as_deref(),
            ] {
                hash.update(field.unwrap_or_default().as_bytes());
                hash.update([0]);
            }
            let mut id = String::from("audio-");
            for byte in hash.finalize() {
                write!(id, "{byte:02x}").unwrap();
            }
            if tracks.iter().any(|track| {
                matches!((&track.delivery, &delivery),
                    (Delivery::Separate(left), Delivery::Separate(right)) if left == right)
            }) {
                continue;
            }
            if let Some(existing) = tracks.iter_mut().find(|track| track.id == id) {
                if matches!(existing.delivery, Delivery::Unavailable) {
                    existing.delivery = delivery;
                }
                continue;
            }
            let role = a
                .characteristics
                .as_deref()
                .and_then(label)
                .or_else(|| label(&a.name))
                .unwrap_or_else(|| if a.default { "main" } else { "alternate" }.into());
            tracks.push(Self {
                id,
                role,
                language: a.language.as_deref().and_then(label),
                delivery,
            });
        }
        tracks
    }
}

pub(super) struct Segment {
    pub span: Range<i64>,
    pub sequence: u64,
    pub discontinuity: u64,
    pub url: Option<Url>,
}

/// Anchor each playlist independently. Alternate audio can have a different
/// sequence space, segment duration and encoder clock from the video.
pub(super) fn segments(base: &Url, window: &MediaPlaylist, origin: i64) -> Result<Vec<Segment>> {
    let mut elapsed = 0_i64;
    let mut anchor = None;
    let mut durations = Vec::with_capacity(window.segments.len());
    for segment in &window.segments {
        let duration = (f64::from(segment.duration) * 1_000_000.).round() as i64;
        if duration <= 0 || !segment.duration.is_finite() {
            return Err("invalid segment duration".into());
        }
        if anchor.is_none()
            && let Some(date) = segment.program_date_time
        {
            anchor = date.timestamp_micros().checked_sub(elapsed);
        }
        elapsed = elapsed
            .checked_add(duration)
            .ok_or("playlist duration overflow")?;
        durations.push(duration);
    }
    let mut start = anchor
        .ok_or("missing program time")?
        .checked_sub(origin)
        .ok_or("invalid program time")?;
    let mut discontinuity = window.discontinuity_sequence;
    let mut planned = Vec::new();
    for (i, segment) in window.segments.iter().enumerate() {
        if segment.discontinuity {
            discontinuity = discontinuity
                .checked_add(1)
                .ok_or("invalid discontinuity")?;
        }
        if let Some(time) = segment.program_date_time {
            start = time
                .timestamp_micros()
                .checked_sub(origin)
                .ok_or("invalid program time")?;
        }
        let mut end = start.checked_add(durations[i]).ok_or("invalid end time")?;
        // PROGRAM-DATE-TIME can have only millisecond precision while
        // EXTINF has six decimals. Keep real jumps, absorb rounding noise.
        if let Some(next) = window.segments.get(i + 1).and_then(|s| s.program_date_time)
            && let Some(next) = next.timestamp_micros().checked_sub(origin)
            && next > start
            && next.abs_diff(end) <= 1000
        {
            end = next;
        }
        if start >= 0 {
            let gap = segment.unknown_tags.iter().any(|tag| tag.tag == "X-GAP");
            planned.push(Segment {
                span: start..end,
                sequence: window
                    .media_sequence
                    .checked_add(i as u64)
                    .ok_or("invalid sequence")?,
                discontinuity,
                url: if gap {
                    None
                } else {
                    media::resolve(base, &segment.uri).ok()
                },
            });
        }
        start = end;
    }
    if planned.is_empty() || planned.windows(2).any(|w| w[0].span.end > w[1].span.start) {
        return Err("unusable program times".into());
    }
    Ok(planned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_program_times_anchor_both_directions_and_keep_real_holes() {
        let url = media::master_url("https://test.live-video.net/index.m3u8").unwrap();
        let mut window = m3u8_rs::parse_media_playlist_res(
            br#"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:98
#EXTINF:1.5,
first.ts
#EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:02Z
#EXT-X-GAP
#EXTINF:2,
absent.ts
#EXTINF:2,
next.ts
#EXT-X-DISCONTINUITY
#EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:08Z
#EXTINF:2,
last.ts
"#,
        )
        .unwrap();
        let plan = segments(&url, &window, 500_000).unwrap();
        assert_eq!(plan[0].span, 0..1_500_000);
        assert!(plan[1].url.is_none());
        assert_eq!(plan[2].span, 3_500_000..5_500_000);
        assert_eq!(plan[3].span, 7_500_000..9_500_000);
        assert_eq!((plan[3].sequence, plan[3].discontinuity), (101, 1));
        window.media_sequence = u64::MAX;
        assert!(segments(&url, &window, 0).is_err());
        window.media_sequence = 0;
        for segment in &mut window.segments {
            segment.program_date_time = None;
        }
        assert!(segments(&url, &window, 0).is_err());
    }

    #[test]
    fn accessible_audio_aliases_share_stable_ids_across_group_and_token_changes() {
        let url = media::master_url("https://test.live-video.net/index.m3u8").unwrap();
        let master = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="high",NAME="voice",LANGUAGE="fr",URI="https://outside.invalid/private"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="low",NAME="voice",LANGUAGE="fr",URI="mix.m3u8?token=first"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="low",NAME="second mix",LANGUAGE="fr",URI="other.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=10,RESOLUTION=320x180,AUDIO="high"
video.m3u8
"#;
        let parse = |text: &str| {
            let master = m3u8_rs::parse_master_playlist_res(text.as_bytes()).unwrap();
            Audio::from_master(&url, &master, &master.variants[0])
        };
        let tracks = parse(master);
        let renewed = parse(&master.replace("low", "other").replace("first", "next"));
        assert_eq!(tracks.len(), 2);
        assert!(matches!(tracks[0].delivery, Delivery::Separate(_)));
        assert_eq!(tracks[0].id, renewed[0].id);
        assert_ne!(tracks[0].id, tracks[1].id);
        assert_eq!(tracks[1].role, "second-mix");
        assert!(label("https://invalid.example/private").is_none());
    }
}
