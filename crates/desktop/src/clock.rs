//! The archive owns broadcast time. Each session chooses its own playback
//! clock, and each gap-free MPD starts at zero again.

use std::{ops::Range, time::Duration};

use ephemera_api::playback::PlaybackSession;

pub const SECOND: i64 = 1_000_000;
const LIVE_DELAY: i64 = 3 * SECOND;

pub fn speed(rate: f64) -> f64 {
    (rate.clamp(1., 2.) * 100.).round() / 100.
}

#[derive(Debug, Clone, Copy)]
pub enum Target {
    Beginning,
    Live,
    Broadcast(i64),
    Playback(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub window: usize,
    pub local: Duration,
    pub playback_us: i64,
    pub broadcast_us: i64,
}

impl Position {
    /// Seek into an unresolved gap at the first playable frame after it.
    /// A permanent gap is already compressed on the playback clock.
    pub fn resolve(session: &PlaybackSession, target: Target) -> Option<Self> {
        let ranges = &session.detail.ranges;
        let windows = &session.windows;
        let end = windows.last()?.playback_us.end;
        let seek = match target {
            Target::Beginning => 0,
            Target::Live => (end - LIVE_DELAY).max(windows.last()?.playback_us.start),
            Target::Broadcast(offset) => {
                let i = ranges.partition_point(|r| r.broadcast_us.end <= offset);
                let r = ranges.get(i).or_else(|| ranges.last())?;
                r.playback_us.start
                    + (offset.clamp(r.broadcast_us.start, r.broadcast_us.end)
                        - r.broadcast_us.start)
            }
            Target::Playback(offset) => offset,
        };
        let seek = seek.min(end - 1);
        let i = ranges.partition_point(|r| r.playback_us.end <= seek);
        let range = ranges.get(i)?;
        let playback_us = seek.max(range.playback_us.start);
        let window = windows.partition_point(|w| w.playback_us.end <= playback_us);
        let span = &windows.get(window)?.playback_us;
        let local = Duration::from_micros((playback_us - span.start).try_into().ok()?);
        Some(Self {
            window,
            local,
            playback_us,
            broadcast_us: range.broadcast_us.start + (playback_us - range.playback_us.start),
        })
    }

    /// Use the sink's media position. Pauses, stalls and rate changes do
    /// not advance this clock via a wall-time estimate.
    pub fn sample(&mut self, session: &PlaybackSession, time: Duration) {
        let span = &session.windows[self.window].playback_us;
        let elapsed = i64::try_from(time.as_micros()).unwrap_or(i64::MAX);
        let at = span.start.saturating_add(elapsed).min(span.end - 1);
        if let Some(actual) = Self::resolve(session, Target::Playback(at)) {
            *self = actual;
        }
    }

    /// Only reveal messages whose original and adjusted timestamps belong
    /// to the continuous stretch of video containing the presented frame.
    /// A change of rendition or timestamp epoch alone doesn't lose chat.
    pub fn chat(&self, session: &PlaybackSession, delay_us: i64) -> Range<i64> {
        let ranges = &session.detail.ranges;
        let i = ranges.partition_point(|r| r.broadcast_us.end <= self.broadcast_us);
        let Some(current) = ranges
            .get(i)
            .filter(|r| r.broadcast_us.contains(&self.broadcast_us))
        else {
            return 0..0;
        };
        let mut clip = current.broadcast_us.clone();
        for r in ranges[..i].iter().rev() {
            if r.broadcast_us.end != clip.start {
                break;
            }
            clip.start = r.broadcast_us.start;
        }
        let through = self.broadcast_us.saturating_sub(delay_us).saturating_add(1);
        for r in &ranges[i + 1..] {
            if through <= clip.end || r.broadcast_us.start != clip.end {
                break;
            }
            clip.end = r.broadcast_us.end;
        }
        clip.start.max(clip.start.saturating_sub(delay_us))..through.min(clip.end)
    }

    pub fn behind(&self, session: &PlaybackSession) -> i64 {
        session.windows.last().unwrap().playback_us.end - self.playback_us
    }

    /// Allow for a burst of incoming segments before leaving live mode. Without
    /// hysteresis, the player repeatedly flushes as new segments land.
    pub fn near_live(&self, session: &PlaybackSession, at_edge: bool) -> bool {
        session.detail.recording.growing
            && self.window + 1 == session.windows.len()
            && self.behind(session) <= if at_edge { 10 * SECOND } else { 4 * SECOND }
    }
}

pub fn time(us: i64) -> String {
    let s = us.max(0) / SECOND;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ephemera_api::playback::{
        PlayableRange, PlaybackWindow, RecordingDetail, RecordingSummary,
    };

    pub(crate) fn session() -> PlaybackSession {
        // The first 30s weren't captured. A permanent 7s loss is compressed,
        // a 4s gap still awaiting backfill separates the two MPDs.
        let ranges = [(30, 0, 20, 0), (57, 20, 10, 7), (71, 34, 25, 0)]
            .into_iter()
            .map(|(start, playback, length, skipped)| PlayableRange {
                broadcast_us: start * SECOND..(start + length) * SECOND,
                playback_us: playback * SECOND..(playback + length) * SECOND,
                skipped_before_us: skipped * SECOND,
            })
            .collect();
        PlaybackSession {
            id: "abc".into(),
            manifest_url: String::new(),
            windows: [(0, 30), (34, 59)]
                .into_iter()
                .enumerate()
                .map(|(i, (start, end))| PlaybackWindow {
                    playback_us: start * SECOND..end * SECOND,
                    manifest_url: format!("/playback/abc/manifest.mpd?window={i}"),
                })
                .collect(),
            idle_timeout_seconds: 120,
            detail: RecordingDetail {
                recording: RecordingSummary {
                    platform: "kick".into(),
                    broadcast_id: "fixture".into(),
                    channel: None,
                    growing: true,
                    revision: 1,
                    platform_start_utc_us: 0,
                    capture_start_utc_us: 30 * SECOND,
                    earliest_chat_utc_us: None,
                    earliest_video_utc_us: Some(30 * SECOND),
                    end_us: Some(96 * SECOND),
                    stored_bytes: 1,
                },
                ranges,
                video: vec![],
                audio: vec![],
            },
        }
    }

    #[test]
    fn resume_remaps_broadcast_time_when_backfill_changes_the_clock() {
        let mut s = session();
        let from = Position::resolve(&s, Target::Beginning).unwrap();
        assert_eq!(from.broadcast_us, 30 * SECOND);
        assert_eq!(from.local, Duration::ZERO);
        let saved = Position::resolve(&s, Target::Playback(24 * SECOND)).unwrap();
        assert_eq!(saved.broadcast_us, 61 * SECOND);
        s.detail.ranges[0].broadcast_us.start = 0;
        for range in &mut s.detail.ranges {
            range.playback_us.start += 30 * SECOND;
            range.playback_us.end += 30 * SECOND;
        }
        s.detail.ranges[0].playback_us.start = 0;
        s.windows[0].playback_us.end = 60 * SECOND;
        s.windows[1].playback_us = 64 * SECOND..89 * SECOND;
        let resume = Position::resolve(&s, Target::Broadcast(saved.broadcast_us)).unwrap();
        assert_eq!(resume.local, Duration::from_secs(54));
        assert_eq!(resume.broadcast_us, saved.broadcast_us);
    }

    #[test]
    fn seek_over_gaps_and_sample_only_inside_the_current_mpd() {
        let s = session();
        let mut p = Position::resolve(&s, Target::Broadcast(52 * SECOND)).unwrap();
        assert_eq!((p.broadcast_us, p.playback_us), (57 * SECOND, 20 * SECOND));
        p.sample(&s, Duration::from_secs(31));
        assert_eq!(p.playback_us, 30 * SECOND - 1);
        assert_eq!(p.window, 0);
        for target in [
            Target::Broadcast(69 * SECOND),
            Target::Playback(30 * SECOND),
            Target::Playback(32 * SECOND),
        ] {
            p = Position::resolve(&s, target).unwrap();
            assert_eq!(p.window, 1);
            assert_eq!(p.local, Duration::ZERO);
            assert_eq!(p.broadcast_us, 71 * SECOND);
        }
        p.sample(&s, Duration::from_millis(3380));
        assert_eq!(p.playback_us, 37_380_000);
        assert_eq!(p.broadcast_us, 74_380_000);
    }

    #[test]
    fn live_override_tracks_sink_time_and_tolerates_segment_arrivals() {
        let mut s = session();
        let mut p = Position::resolve(&s, Target::Live).unwrap();
        assert_eq!(p.behind(&s), 3 * SECOND);
        assert!(p.near_live(&s, false));
        p.sample(&s, Duration::from_secs(20));
        assert!(p.near_live(&s, true));
        assert!(!p.near_live(&s, false)); // explicit rewind
        p.sample(&s, Duration::from_secs(16));
        assert!(p.near_live(&s, true));
        p.sample(&s, Duration::from_secs(14));
        assert!(!p.near_live(&s, true));
        p.sample(&s, Duration::from_secs(21));
        assert!(p.near_live(&s, false));
        s.detail.recording.growing = false;
        assert!(!p.near_live(&s, true));
    }

    #[test]
    fn every_hundredth_is_selectable_with_bounded_keyboard_steps() {
        for i in 100..=200 {
            let rate = f64::from(i) / 100.;
            assert_eq!(speed(rate), rate);
        }
        assert_eq!(speed(1.37 + 0.05), 1.42);
        assert_eq!(speed(1.02 - 0.05), 1.);
        assert_eq!(speed(1.98 + 0.05), 2.);
    }
}
