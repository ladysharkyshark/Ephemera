//! Matroska Tracks parsing, strict cross-job compatibility validation,
//! and TrackEntry rewriting for late-track companion files.

use serde::{Deserialize, Serialize};

use super::ebml::{self, element_bytes, id, read_float, read_uint, read_utf8, scan_slice};
use crate::recording::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackType {
    Video,
    Audio,
    Subtitle,
    Other(u64),
}

impl TrackType {
    fn from_mkv(raw: u64) -> Self {
        match raw {
            1 => Self::Video,
            2 => Self::Audio,
            17 => Self::Subtitle,
            other => Self::Other(other),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoConfig {
    pub pixel_width: u64,
    pub pixel_height: u64,
    pub display_width: Option<u64>,
    pub display_height: Option<u64>,
    pub display_unit: Option<u64>,
    pub flag_interlaced: Option<u64>,
    pub colour_raw: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfig {
    /// IEEE-754 f64 bits for lossless cross-job comparison.
    pub sampling_frequency_bits: u64,
    pub output_sampling_frequency_bits: Option<u64>,
    pub channels: u64,
    pub bit_depth: Option<u64>,
}

impl AudioConfig {
    pub fn sampling_frequency(&self) -> f64 {
        f64::from_bits(self.sampling_frequency_bits)
    }

    pub fn output_sampling_frequency(&self) -> Option<f64> {
        self.output_sampling_frequency_bits.map(f64::from_bits)
    }

    pub fn effective_sample_rate(&self) -> u32 {
        let rate = self
            .output_sampling_frequency()
            .unwrap_or_else(|| self.sampling_frequency());
        rate.round() as u32
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackConfig {
    pub track_number: u64,
    pub track_type: TrackType,
    pub codec_id: String,
    pub codec_private: Vec<u8>,
    pub codec_delay_ns: u64,
    pub seek_pre_roll_ns: u64,
    pub default_duration_ns: Option<u64>,
    pub language: Option<String>,
    pub language_bcp47: Option<String>,
    pub name: Option<String>,
    pub flag_default: Option<bool>,
    pub flag_enabled: Option<bool>,
    pub flag_forced: Option<bool>,
    #[serde(default)]
    pub flag_hearing_impaired: Option<bool>,
    #[serde(default)]
    pub flag_visual_impaired: Option<bool>,
    #[serde(default)]
    pub flag_text_descriptions: Option<bool>,
    #[serde(default)]
    pub flag_original: Option<bool>,
    #[serde(default)]
    pub flag_commentary: Option<bool>,
    pub video: Option<VideoConfig>,
    pub audio: Option<AudioConfig>,
    /// Raw TrackEntry body with ephemeral TrackUID and CRC-32 stripped,
    /// used to materialize companion Tracks headers cleanly.
    pub raw_entry_body: Vec<u8>,
}

impl TrackConfig {
    /// Compare all decoder- and container-critical fields, ignoring generated TrackUIDs.
    pub fn compatible_with(&self, other: &Self) -> std::result::Result<(), String> {
        if self.track_type != other.track_type {
            return Err(format!(
                "track {} type changed ({:?} -> {:?})",
                self.track_number, self.track_type, other.track_type
            ));
        }
        if self.codec_id != other.codec_id {
            return Err(format!(
                "track {} codec changed ({} -> {})",
                self.track_number, self.codec_id, other.codec_id
            ));
        }
        if self.codec_private != other.codec_private {
            return Err(format!(
                "track {} CodecPrivate changed ({} bytes -> {} bytes)",
                self.track_number,
                self.codec_private.len(),
                other.codec_private.len()
            ));
        }
        if self.codec_delay_ns != other.codec_delay_ns {
            return Err(format!(
                "track {} CodecDelay changed ({} ns -> {} ns)",
                self.track_number, self.codec_delay_ns, other.codec_delay_ns
            ));
        }
        if self.seek_pre_roll_ns != other.seek_pre_roll_ns {
            return Err(format!(
                "track {} SeekPreRoll changed ({} ns -> {} ns)",
                self.track_number, self.seek_pre_roll_ns, other.seek_pre_roll_ns
            ));
        }
        if self.video != other.video {
            return Err(format!(
                "track {} video parameters changed ({:?} -> {:?})",
                self.track_number, self.video, other.video
            ));
        }
        if self.audio != other.audio {
            return Err(format!(
                "track {} audio parameters changed ({:?} -> {:?})",
                self.track_number, self.audio, other.audio
            ));
        }
        if self.language != other.language || self.language_bcp47 != other.language_bcp47 {
            return Err(format!(
                "track {} language changed ({:?}/{:?} -> {:?}/{:?})",
                self.track_number,
                self.language,
                self.language_bcp47,
                other.language,
                other.language_bcp47
            ));
        }
        if self.name != other.name {
            return Err(format!(
                "track {} name changed ({:?} -> {:?})",
                self.track_number, self.name, other.name
            ));
        }
        if self.effective_role_flags() != other.effective_role_flags() {
            return Err(format!(
                "track {} role or disposition flags changed",
                self.track_number
            ));
        }
        Ok(())
    }

    fn effective_role_flags(&self) -> (bool, bool, bool, bool, bool, bool, bool, bool) {
        (
            self.flag_default.unwrap_or(true),
            self.flag_enabled.unwrap_or(true),
            self.flag_forced.unwrap_or(false),
            self.flag_hearing_impaired.unwrap_or(false),
            self.flag_visual_impaired.unwrap_or(false),
            self.flag_text_descriptions.unwrap_or(false),
            self.flag_original.unwrap_or(false),
            self.flag_commentary.unwrap_or(false),
        )
    }

    /// Stable label suffix for routing a late track to a companion archive file.
    pub fn companion_key(&self) -> String {
        let kind = match self.track_type {
            TrackType::Video => "video",
            TrackType::Audio => "audio",
            TrackType::Subtitle => "sub",
            TrackType::Other(_) => "track",
        };
        let lang = self
            .language_bcp47
            .as_deref()
            .or(self.language.as_deref())
            .filter(|l| {
                !l.is_empty()
                    && l.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
            .unwrap_or("und");
        format!("companion-{kind}-{}-{}", self.track_number, lang)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackLayout {
    pub tracks: Vec<TrackConfig>,
}

impl TrackLayout {
    pub fn track(&self, number: u64) -> Option<&TrackConfig> {
        self.tracks.iter().find(|t| t.track_number == number)
    }

    pub fn primary_video(&self) -> Option<&TrackConfig> {
        self.tracks
            .iter()
            .find(|t| t.track_type == TrackType::Video)
    }

    pub fn audio_tracks(&self) -> impl Iterator<Item = &TrackConfig> {
        self.tracks
            .iter()
            .filter(|t| t.track_type == TrackType::Audio)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackMatch {
    /// All tracks match the locked header layout exactly.
    Exact,
    /// All locked tracks match identically, and one or more additional tracks
    /// appeared after the main MKV header was already committed.
    LateTracks {
        base_track_numbers: Vec<u64>,
        extra_tracks: Vec<TrackConfig>,
    },
    /// An existing track changed incompatibly or disappeared.
    Incompatible(String),
}

pub fn compare_tracks(locked: &TrackLayout, incoming: &TrackLayout) -> TrackMatch {
    if incoming.tracks.len() < locked.tracks.len() {
        return TrackMatch::Incompatible(format!(
            "track count shrank from {} to {}",
            locked.tracks.len(),
            incoming.tracks.len()
        ));
    }
    let mut base_track_numbers = Vec::with_capacity(locked.tracks.len());
    for expected in &locked.tracks {
        let Some(actual) = incoming.track(expected.track_number) else {
            return TrackMatch::Incompatible(format!(
                "missing locked track number {}",
                expected.track_number
            ));
        };
        if let Err(reason) = expected.compatible_with(actual) {
            return TrackMatch::Incompatible(reason);
        }
        base_track_numbers.push(expected.track_number);
    }
    if incoming.tracks.len() == locked.tracks.len() {
        return TrackMatch::Exact;
    }
    let extra_tracks: Vec<TrackConfig> = incoming
        .tracks
        .iter()
        .filter(|t| !base_track_numbers.contains(&t.track_number))
        .cloned()
        .collect();
    TrackMatch::LateTracks {
        base_track_numbers,
        extra_tracks,
    }
}

fn parse_video(body: &[u8]) -> Result<VideoConfig> {
    let mut pixel_width = 0u64;
    let mut pixel_height = 0u64;
    let mut display_width = None;
    let mut display_height = None;
    let mut display_unit = None;
    let mut flag_interlaced = None;
    let mut colour_raw = None;
    for child in scan_slice(body)? {
        let cbody = child.body(body);
        match child.id {
            id::PIXEL_WIDTH => pixel_width = read_uint(cbody)?,
            id::PIXEL_HEIGHT => pixel_height = read_uint(cbody)?,
            id::DISPLAY_WIDTH => display_width = Some(read_uint(cbody)?),
            id::DISPLAY_HEIGHT => display_height = Some(read_uint(cbody)?),
            id::DISPLAY_UNIT => display_unit = Some(read_uint(cbody)?),
            id::FLAG_INTERLACED => flag_interlaced = Some(read_uint(cbody)?),
            id::COLOUR => colour_raw = Some(cbody.to_vec()),
            _ => {}
        }
    }
    if pixel_width == 0 || pixel_height == 0 {
        return Err("video track missing non-zero PixelWidth/PixelHeight".into());
    }
    Ok(VideoConfig {
        pixel_width,
        pixel_height,
        display_width,
        display_height,
        display_unit,
        flag_interlaced,
        colour_raw,
    })
}

fn parse_audio(body: &[u8]) -> Result<AudioConfig> {
    // Per RFC 9559: default SamplingFrequency is 8000.0, default Channels is 1.
    let mut sampling_frequency = 8000.0f64;
    let mut output_sampling_frequency = None;
    let mut channels = 1u64;
    let mut bit_depth = None;
    for child in scan_slice(body)? {
        let cbody = child.body(body);
        match child.id {
            id::SAMPLING_FREQUENCY => sampling_frequency = read_float(cbody)?,
            id::OUTPUT_SAMPLING_FREQUENCY => output_sampling_frequency = Some(read_float(cbody)?),
            id::CHANNELS => channels = read_uint(cbody)?,
            id::BIT_DEPTH => bit_depth = Some(read_uint(cbody)?),
            _ => {}
        }
    }
    if !sampling_frequency.is_finite() || sampling_frequency <= 0.0 || channels == 0 {
        return Err("audio track has invalid SamplingFrequency or Channels".into());
    }
    if let Some(out_sr) = output_sampling_frequency
        && (!out_sr.is_finite() || out_sr <= 0.0)
    {
        return Err("audio track has invalid OutputSamplingFrequency".into());
    }
    Ok(AudioConfig {
        sampling_frequency_bits: sampling_frequency.to_bits(),
        output_sampling_frequency_bits: output_sampling_frequency.map(f64::to_bits),
        channels,
        bit_depth,
    })
}

pub fn parse_tracks(tracks_body: &[u8]) -> Result<TrackLayout> {
    let mut tracks = Vec::new();
    for entry in scan_slice(tracks_body)? {
        if entry.id == id::CRC32 || entry.id == id::VOID {
            continue;
        }
        if entry.id != id::TRACK_ENTRY {
            return Err("unexpected element inside Tracks".into());
        }
        let body = entry.body(tracks_body);
        let mut track_number = 0u64;
        let mut track_type = None;
        let mut codec_id = None;
        let mut codec_private = Vec::new();
        let mut codec_delay_ns = 0u64;
        let mut seek_pre_roll_ns = 0u64;
        let mut default_duration_ns = None;
        let mut language = None;
        let mut language_bcp47 = None;
        let mut name = None;
        let mut flag_default = None;
        let mut flag_enabled = None;
        let mut flag_forced = None;
        let mut flag_hearing_impaired = None;
        let mut flag_visual_impaired = None;
        let mut flag_text_descriptions = None;
        let mut flag_original = None;
        let mut flag_commentary = None;
        let mut video = None;
        let mut audio = None;
        let mut raw_without_uid = Vec::with_capacity(body.len());

        for field in scan_slice(body)? {
            let fbody = field.body(body);
            if !matches!(field.id, id::TRACK_UID | id::CRC32) {
                raw_without_uid.extend_from_slice(field.whole(body));
            }
            match field.id {
                id::TRACK_NUMBER => track_number = read_uint(fbody)?,
                id::TRACK_TYPE => track_type = Some(TrackType::from_mkv(read_uint(fbody)?)),
                id::CODEC_ID => codec_id = Some(read_utf8(fbody)?),
                id::CODEC_PRIVATE => codec_private = fbody.to_vec(),
                id::CODEC_DELAY => codec_delay_ns = read_uint(fbody)?,
                id::SEEK_PRE_ROLL => seek_pre_roll_ns = read_uint(fbody)?,
                id::DEFAULT_DURATION => default_duration_ns = Some(read_uint(fbody)?),
                id::LANGUAGE => language = Some(read_utf8(fbody)?),
                id::LANGUAGE_BCP47 => language_bcp47 = Some(read_utf8(fbody)?),
                id::NAME => name = Some(read_utf8(fbody)?),
                id::FLAG_DEFAULT => flag_default = Some(read_uint(fbody)? != 0),
                id::FLAG_ENABLED => flag_enabled = Some(read_uint(fbody)? != 0),
                id::FLAG_FORCED => flag_forced = Some(read_uint(fbody)? != 0),
                id::FLAG_HEARING_IMPAIRED => flag_hearing_impaired = Some(read_uint(fbody)? != 0),
                id::FLAG_VISUAL_IMPAIRED => flag_visual_impaired = Some(read_uint(fbody)? != 0),
                id::FLAG_TEXT_DESCRIPTIONS => flag_text_descriptions = Some(read_uint(fbody)? != 0),
                id::FLAG_ORIGINAL => flag_original = Some(read_uint(fbody)? != 0),
                id::FLAG_COMMENTARY => flag_commentary = Some(read_uint(fbody)? != 0),
                id::VIDEO => video = Some(parse_video(fbody)?),
                id::AUDIO => audio = Some(parse_audio(fbody)?),
                _ => {}
            }
        }

        if track_number == 0 {
            return Err("TrackEntry missing non-zero TrackNumber".into());
        }
        if tracks
            .iter()
            .any(|t: &TrackConfig| t.track_number == track_number)
        {
            return Err("duplicate TrackNumber in Tracks".into());
        }
        let track_type = track_type.ok_or("TrackEntry missing TrackType")?;
        let codec_id = codec_id
            .filter(|s| !s.is_empty())
            .ok_or("TrackEntry missing CodecID")?;
        if track_type == TrackType::Video && video.is_none() {
            return Err("video TrackEntry missing Video parameters".into());
        }
        if track_type == TrackType::Audio && audio.is_none() {
            return Err("audio TrackEntry missing Audio parameters".into());
        }

        tracks.push(TrackConfig {
            track_number,
            track_type,
            codec_id,
            codec_private,
            codec_delay_ns,
            seek_pre_roll_ns,
            default_duration_ns,
            language,
            language_bcp47,
            name,
            flag_default,
            flag_enabled,
            flag_forced,
            flag_hearing_impaired,
            flag_visual_impaired,
            flag_text_descriptions,
            flag_original,
            flag_commentary,
            video,
            audio,
            raw_entry_body: raw_without_uid,
        });
    }
    if tracks.is_empty() {
        return Err("Tracks element contains no tracks".into());
    }
    Ok(TrackLayout { tracks })
}

/// Build a valid `Tracks` element body for a companion MKV from a slice of
/// late tracks, renumbering them `1..=tracks.len()` and assigning deterministic UIDs.
pub fn build_companion_tracks_body(tracks: &[TrackConfig]) -> Result<Vec<u8>> {
    let mut tracks_body = Vec::new();
    for (idx, track) in tracks.iter().enumerate() {
        let new_num = (idx as u64) + 1;
        let mut entry_body = Vec::with_capacity(track.raw_entry_body.len() + 16);
        let mut replaced_num = false;
        for field in scan_slice(&track.raw_entry_body)? {
            if field.id == id::TRACK_NUMBER {
                entry_body.extend(ebml::uint_element(id::TRACK_NUMBER, new_num)?);
                replaced_num = true;
            } else {
                entry_body.extend_from_slice(field.whole(&track.raw_entry_body));
            }
        }
        if !replaced_num {
            entry_body.extend(ebml::uint_element(id::TRACK_NUMBER, new_num)?);
        }
        entry_body.extend(ebml::uint_element(id::TRACK_UID, new_num)?);
        tracks_body.extend(element_bytes(id::TRACK_ENTRY, &entry_body)?);
    }
    Ok(tracks_body)
}
