//! A presentation owns immutable references to the published source files,
//! never a second set of media bytes. Append to the live edge only. A new
//! seek session can include earlier backfill without renumbering old URLs.

use std::{fmt::Write, ops::Range, sync::Arc, time::Duration};

use ephemera_api::playback::{
    AudioRendition, PlayableRange, PlaybackSession, PlaybackWindow, RecordingDetail,
    RecordingSummary,
};
use ephemerad::recording::{AudioTrack, Recovery, SourceFile, SourceSnapshot, Video};
use jiff::Timestamp;
use tokio::time::Instant;

// Allow a slow transfer and a retry before sealing the current live MPD.
const GAP_WAIT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(super) struct Segment {
    pub file: Arc<SourceFile>,
    pub first_pts: i64,
    pub ticks_per_second: u32,
    /// None selects the video. Audio indices are local to the input file.
    pub audio: Option<usize>,
}

pub(super) struct Selection {
    pub segment: Segment,
    pub origin: i64,
    pub language: Option<String>,
}

#[derive(PartialEq, Eq)]
enum Format {
    Video(Video),
    Audio(AudioTrack, bool),
}

struct Track {
    format: Format,
    segments: Vec<Segment>,
}

struct Period {
    index: usize,
    range: PlayableRange,
    tracks: Vec<Track>,
}

impl Period {
    // A newly observed program timestamp can refine the preceding duration
    // by up to one millisecond. No source, start time or URL may change.
    fn refine_edge(&mut self, snapshot: &SourceSnapshot) {
        let previous = self.tracks[0].segments.last().unwrap().file.clone();
        let Some(next) = snapshot.video.get(&previous.span.start) else {
            return;
        };
        let delta = next.span.end - previous.span.end;
        if delta == 0 || delta.abs() > 1000 {
            return;
        }
        self.range.playback_us.end += delta;
        self.range.broadcast_us.end += delta;
        for track in &mut self.tracks {
            let segment = track.segments.last_mut().unwrap();
            if Arc::ptr_eq(&segment.file, &previous) {
                Arc::make_mut(&mut segment.file).span.end = next.span.end;
            }
        }
    }

    fn add(&mut self, format: Format, segment: Segment) {
        let track = if let Some(t) = self.tracks.iter_mut().find(|t| t.format == format) {
            t
        } else {
            self.tracks.push(Track {
                format,
                segments: Vec::new(),
            });
            self.tracks.last_mut().unwrap()
        };
        if let Some(last) = track.segments.last_mut() {
            let span = &segment.file.span;
            if last.file.span.start == span.start
                && last.file.span.end.abs_diff(span.end) <= 1000
                && last.file.span.end != span.end
            {
                Arc::make_mut(&mut last.file).span.end = span.end;
            }
            if last.file.span.start >= span.start {
                return;
            }
        }
        track.segments.push(segment);
    }
}

pub(super) struct Presentation {
    pub summary: RecordingSummary,
    periods: Vec<Period>,
    available_from: Timestamp,
    pending_gap: Option<PendingGap>,
}

struct PendingGap {
    deadline: Instant,
    previous_revision: u64,
}

impl Presentation {
    pub fn new(snapshot: SourceSnapshot) -> Self {
        let mut view = Self {
            summary: snapshot.summary.clone(),
            periods: Vec::new(),
            available_from: Timestamp::now(),
            pending_gap: None,
        };
        view.extend(snapshot);
        view
    }

    // An unresolved hole must retain its time in the journal. A DASH
    // presentation needs consecutive Periods, so expose separate windows
    // until the hole is repaired or explicitly declared irrecoverable.
    fn windows(&self) -> impl DoubleEndedIterator<Item = &[Period]> {
        self.periods
            .chunk_by(|a, b| a.range.playback_us.end == b.range.playback_us.start)
    }

    pub fn session(&self, id: String) -> Option<PlaybackSession> {
        let windows: Vec<_> = self
            .windows()
            .enumerate()
            .map(|(i, periods)| PlaybackWindow {
                playback_us: periods[0].range.playback_us.start
                    ..periods.last().unwrap().range.playback_us.end,
                manifest_url: format!("/playback/{id}/manifest.mpd?window={i}"),
            })
            .collect();
        let default = if self.summary.growing {
            windows.last()
        } else {
            windows.first()
        }?;
        Some(PlaybackSession {
            id,
            manifest_url: default.manifest_url.clone(),
            windows,
            idle_timeout_seconds: super::IDLE.as_secs(),
            detail: self.detail(),
        })
    }

    pub fn cursor(&self, growing: bool) -> Option<(u64, i64)> {
        // Include the last video and a short overlap for independently
        // arriving audio. A fresh session always reads the full history.
        let last = self.periods.last()?.tracks[0].segments.last()?;
        // Revisit the withheld tail on timeout or finalization, even if
        // there have been no further journal writes.
        let revision = match &self.pending_gap {
            Some(gap) if !growing || Instant::now() >= gap.deadline => gap.previous_revision,
            _ => self.summary.revision,
        };
        Some((revision, (last.file.span.start - 30_000_000).max(0)))
    }

    pub fn extend(&mut self, mut snapshot: SourceSnapshot) {
        let previous_len = self.periods.len();
        if let Some(last) = self.periods.last_mut() {
            last.refine_edge(&snapshot);
        }
        let mut pending = self.pending_gap.take();
        let now = Instant::now();
        let can_wait = previous_len != 0 && snapshot.summary.growing;
        let mut skipped = 0;
        for interval in snapshot.timeline.intervals() {
            let span = &interval.broadcast_us;
            if self
                .periods
                .last()
                .is_some_and(|p| span.start < p.range.broadcast_us.end)
            {
                continue;
            }
            if interval.recovery == Recovery::Irrecoverable {
                if !self.periods.is_empty() {
                    skipped += span.end - span.start;
                }
                continue;
            }
            let Some(meta) = &interval.fragment else {
                continue;
            };
            if meta.needs_preroll || !matches!(meta.video.codec.as_str(), "h264" | "hevc") {
                continue;
            }
            let Some(file) = snapshot.video.remove(&span.start) else {
                continue;
            };
            // Downloads can finish out of order. Publishing beyond a hole
            // makes this window static and pins the next window's URLs, so
            // a late fragment could never be appended to this session.
            // Initial opens and explicit seeks still see all known windows.
            if can_wait
                && let Some(last) = self.periods.last()
                && span.start - last.range.broadcast_us.end > skipped
            {
                // Release the whole withheld tail on timeout. A new hole
                // beyond the previous snapshot gets its own deadline.
                if self.summary.end_us.is_some_and(|end| span.start >= end) {
                    pending = None;
                }
                let gap = pending.get_or_insert(PendingGap {
                    deadline: now + GAP_WAIT,
                    previous_revision: self.summary.revision,
                });
                if now < gap.deadline {
                    self.pending_gap = pending;
                    break;
                }
            }
            let format = Format::Video(meta.video.clone());
            let split = self.periods.last().is_none_or(|last| {
                last.range.broadcast_us.end != span.start
                    || last.tracks[0].format != format
                    || snapshot
                        .timeline
                        .ranges()
                        .binary_search_by_key(&span.start, |r| r.broadcast_us.start)
                        .is_ok()
            });
            if split {
                let start = self.periods.last().map_or(0, |last| {
                    last.range.playback_us.end
                        + (span.start - last.range.broadcast_us.end - skipped)
                });
                self.periods.push(Period {
                    index: self.periods.len(),
                    range: PlayableRange {
                        broadcast_us: span.clone(),
                        playback_us: start..start,
                        skipped_before_us: skipped,
                    },
                    tracks: Vec::new(),
                });
                skipped = 0;
            }
            let period = self.periods.last_mut().unwrap();
            period.range.broadcast_us.end = span.end;
            period.range.playback_us.end += span.end - span.start;
            let segment = Segment {
                file: Arc::new(file),
                first_pts: meta.first_pts,
                ticks_per_second: meta.ticks_per_second,
                audio: None,
            };
            period.add(format, segment.clone());
            for (index, track) in meta.audio.iter().enumerate() {
                period.add(
                    Format::Audio(track.clone(), true),
                    Segment {
                        audio: Some(index),
                        ..segment.clone()
                    },
                );
            }
        }
        self.summary = snapshot.summary;
        // A new live window has its own wall-clock origin. Keep it fixed
        // through stalls, but never let it lag behind committed media when
        // upstream delivers fragments in a burst.
        let latest = self.windows().next_back();
        if let Some(periods) = latest {
            let duration =
                periods.last().unwrap().range.playback_us.end - periods[0].range.playback_us.start;
            let floor = Timestamp::from_microsecond(
                Timestamp::now().as_microsecond().saturating_sub(duration),
            )
            .unwrap_or(Timestamp::MIN);
            if periods[0].index >= previous_len || floor < self.available_from {
                self.available_from = floor;
            }
        }
        // A separate playlist can have unrelated boundaries and sequence
        // numbers. Include packets overlapping either boundary of the Period.
        for (file, meta) in snapshot.audio {
            let from = self
                .periods
                .partition_point(|p| p.range.broadcast_us.end <= file.span.start);
            let file = Arc::new(file);
            for period in self.periods[from..]
                .iter_mut()
                .take_while(|p| p.range.broadcast_us.start < file.span.end)
            {
                for (index, track) in meta.tracks.iter().enumerate() {
                    period.add(
                        Format::Audio(track.clone(), false),
                        Segment {
                            file: file.clone(),
                            first_pts: meta.first_pts,
                            ticks_per_second: meta.ticks_per_second,
                            audio: Some(index),
                        },
                    );
                }
            }
        }
    }

    pub fn segment(&self, period: usize, track: usize, number: u32) -> Option<Selection> {
        let p = self.periods.get(period)?;
        let track = p.tracks.get(track)?;
        if !track.supported() {
            return None;
        }
        Some(Selection {
            segment: track.segments.get(number.checked_sub(1)? as usize)?.clone(),
            origin: track.time_origin(p.range.broadcast_us.start),
            language: match &track.format {
                Format::Video(_) => None,
                Format::Audio(track, _) => track.language.clone(),
            },
        })
    }

    pub fn detail(&self) -> RecordingDetail {
        let mut result = RecordingDetail {
            recording: self.summary.clone(),
            ranges: Vec::new(),
            video: Vec::new(),
            audio: Vec::new(),
        };
        for period in &self.periods {
            result.ranges.push(period.range.clone());
            for track in &period.tracks {
                match &track.format {
                    Format::Video(video) => {
                        if !result.video.contains(video) {
                            result.video.push(video.clone());
                        }
                    }
                    Format::Audio(audio, muxed) => {
                        let mix = if let Some(existing) = result.audio.iter_mut().find(|a| {
                            a.id == audio.id
                                && a.source == audio.source
                                && a.language == audio.language
                                && a.role == audio.role
                                && a.muxed == *muxed
                                && a.codec == audio.codec
                                && a.sample_rate == audio.sample_rate
                                && a.channels == audio.channels
                        }) {
                            existing
                        } else {
                            result.audio.push(AudioRendition {
                                source: audio.source.clone(),
                                id: audio.id.clone(),
                                language: audio.language.clone(),
                                role: audio.role.clone(),
                                codec: audio.codec.clone(),
                                channels: audio.channels,
                                sample_rate: audio.sample_rate,
                                muxed: *muxed,
                                playable: track.supported(),
                                broadcast_us: Vec::new(),
                            });
                            result.audio.last_mut().unwrap()
                        };
                        for s in &track.segments {
                            let span = &s.file.span;
                            let clipped = span.start.max(period.range.broadcast_us.start)
                                ..span.end.min(period.range.broadcast_us.end);
                            if let Some(prev) = mix.broadcast_us.last_mut()
                                && prev.end == clipped.start
                            {
                                prev.end = clipped.end;
                            } else {
                                mix.broadcast_us.push(clipped);
                            }
                        }
                    }
                }
            }
        }
        result
    }
}

fn seconds(us: i64) -> String {
    format!("PT{}.{:06}S", us / 1_000_000, us % 1_000_000)
}

impl Presentation {
    pub fn manifest(&self, index: usize) -> Option<String> {
        let periods = self.windows().nth(index)?;
        let origin = periods[0].range.playback_us.start;
        let last = periods.last()?;
        let duration = last.range.playback_us.end - origin;
        let mut out = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" "#,
        );
        let dynamic = self.summary.growing && last.index + 1 == self.periods.len();
        if dynamic {
            let now = Timestamp::now();
            let depth = (now.as_microsecond() - self.available_from.as_microsecond()).max(duration);
            let delay = seconds(duration.min(1_000_000));
            let depth = seconds(depth.saturating_add(60_000_000));
            writeln!(
                out,
                r#"type="dynamic" availabilityStartTime="{:.3}" publishTime="{now:.3}"
minimumUpdatePeriod="PT0.5S" suggestedPresentationDelay="{delay}" timeShiftBufferDepth="{depth}">"#,
                self.available_from,
            )
            .unwrap();
        } else {
            writeln!(
                out,
                r#"type="static" mediaPresentationDuration="{}">"#,
                seconds(duration)
            )
            .unwrap();
        }
        for period in periods {
            let p = period.index;
            let time = &period.range.playback_us;
            if dynamic && period.index == last.index {
                writeln!(
                    out,
                    r#"<Period id="{p}" start="{}">"#,
                    seconds(time.start - origin)
                )
                .unwrap();
            } else {
                writeln!(
                    out,
                    r#"<Period id="{p}" start="{}" duration="{}">"#,
                    seconds(time.start - origin),
                    seconds(time.end - time.start)
                )
                .unwrap();
            }
            for (i, track) in period.tracks.iter().enumerate() {
                if track.supported() {
                    track.write(&mut out, p, i, &period.range.broadcast_us);
                }
            }
            out.push_str("</Period>\n");
        }
        out.push_str("</MPD>\n");
        Some(out)
    }
}

impl Track {
    // Leave room for decoder preroll, including when independent audio
    // begins before the first frame of the Period. The MPD and tfdt use
    // this same origin for the lifetime of the track.
    fn time_origin(&self, start: i64) -> i64 {
        start.min(self.segments[0].file.span.start) - 10_000_000
    }

    fn supported(&self) -> bool {
        match &self.format {
            Format::Video(_) => true,
            Format::Audio(track, _) => track.codec == "aac",
        }
    }

    fn write(&self, out: &mut String, period: usize, index: usize, span: &Range<i64>) {
        let origin = self.time_origin(span.start);
        let offset = i128::from(span.start) - i128::from(origin);
        let first = &self.segments[0].file;
        let duration = first.span.end - first.span.start;
        let mut bandwidth = 0;
        let mut constant = true;
        let mut next = span.start;
        for item in &self.segments {
            let file = &item.file;
            let length = file.span.end - file.span.start;
            bandwidth = bandwidth.max((file.bytes * 8_000_000).div_ceil(length as u64));
            constant &= length == duration && file.span.start == next;
            next = file.span.end;
        }
        // All source labels have already passed the journal's strict ASCII
        // validation. Paths use numeric positions only.
        match &self.format {
            Format::Video(v) => {
                let codec = match v.codec.as_str() {
                    "h264" => "avc1",
                    "hevc" => "hvc1",
                    _ => &v.codec,
                };
                writeln!(
                    out,
                    r#"<AdaptationSet id="{index}" contentType="video" mimeType="video/mp4" startWithSAP="1" segmentAlignment="true">
<Representation id="{index}" codecs="{codec}" bandwidth="{bandwidth}" width="{}" height="{}" frameRate="{}/{}">"#,
                    v.width, v.height, v.fps_num, v.fps_den
                ).unwrap();
            }
            Format::Audio(a, muxed) => {
                if *muxed {
                    bandwidth = 512_000;
                }
                let role = if a.role.eq_ignore_ascii_case("main") {
                    "main"
                } else {
                    "alternate"
                };
                let lang = a.language.as_deref().unwrap_or("und");
                writeln!(
                    out,
                    r#"<AdaptationSet id="{index}" contentType="audio" mimeType="audio/mp4" lang="{lang}" startWithSAP="1">
<Label>{}</Label><Role schemeIdUri="urn:mpeg:dash:role:2011" value="{role}"/>
<Representation id="{index}" codecs="mp4a.40.2" bandwidth="{bandwidth}" audioSamplingRate="{}">
<AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="{}"/>"#,
                    a.role, a.sample_rate, a.channels
                ).unwrap();
            }
        }
        write!(
            out,
            r#"<SegmentTemplate timescale="1000000" presentationTimeOffset="{offset}" startNumber="1"
initialization="{period}/{index}/init.mp4" media="{period}/{index}/$Number$.m4s" "#
        ).unwrap();
        // An implicit template would advertise nonexistent segments past
        // the end of an incomplete audio track.
        if constant && next >= span.end {
            writeln!(out, r#"duration="{duration}"/>"#).unwrap();
        } else {
            out.push_str("><SegmentTimeline>\n");
            for segment in &self.segments {
                let span = &segment.file.span;
                writeln!(
                    out,
                    r#"<S t="{}" d="{}"/>"#,
                    i128::from(span.start) - i128::from(origin),
                    span.end - span.start
                )
                .unwrap();
            }
            out.push_str("</SegmentTimeline></SegmentTemplate>\n");
        }
        out.push_str("</Representation></AdaptationSet>\n");
    }
}
