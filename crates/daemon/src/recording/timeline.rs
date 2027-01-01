use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::{BroadcastId, Interval, Recording, Recovery, Result};

/// Save this in personal state. A playback offset only belongs to one revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub broadcast: BroadcastId,
    pub offset_us: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlayableRange {
    pub broadcast_us: Range<i64>,
    pub playback_us: Range<i64>,
    /// Duration of permanent losses removed since the preceding range.
    /// A timestamp reset on its own skips no time.
    pub skipped_before_us: i64,
}

/// One consistent view for media, seeking and chat. Both clocks use
/// half-open ranges, so a jump lands on the first frame after the gap.
#[derive(Debug)]
pub struct Timeline {
    pub recording: Recording,
    pub revision: u64,
    pub earliest_chat_utc_us: Option<i64>,
    intervals: Vec<Interval>,
    ranges: Vec<PlayableRange>,
}

impl Timeline {
    pub(super) fn new(
        recording: Recording,
        revision: u64,
        earliest_chat_utc_us: Option<i64>,
        intervals: Vec<Interval>,
    ) -> Result<Self> {
        let mut ranges: Vec<PlayableRange> = Vec::new();
        let mut skipped_before_us = 0;
        let mut previous_epoch = None;
        let mut end = 0;
        for interval in &intervals {
            let span = &interval.broadcast_us;
            if span.start < end || span.is_empty() {
                return Err("invalid or overlapping broadcast intervals".into());
            }
            end = span.end;
            match interval.recovery {
                Recovery::Irrecoverable => {
                    if !ranges.is_empty() {
                        skipped_before_us += span.end - span.start;
                    }
                    continue;
                }
                Recovery::Pending | Recovery::Corrupt => continue,
                Recovery::Verified | Recovery::Repaired => {}
            }
            let id = &interval
                .fragment
                .as_ref()
                .ok_or("missing media identity")?
                .id;
            let epoch = (&id.source, &id.rendition, id.discontinuity);
            // Playback begins at the first available frame. Unresolved
            // holes between playable ranges keep their duration.
            let start = ranges.last().map_or(0, |last| {
                let gap = span.start - last.broadcast_us.end;
                last.playback_us.end + (gap - skipped_before_us)
            });
            let playback_us = start..start + (span.end - span.start);
            if let Some(last) = ranges.last_mut()
                && last.broadcast_us.end == span.start
                && previous_epoch == Some(epoch)
            {
                last.broadcast_us.end = span.end;
                last.playback_us.end = playback_us.end;
            } else {
                ranges.push(PlayableRange {
                    broadcast_us: span.clone(),
                    playback_us,
                    skipped_before_us,
                });
            }
            skipped_before_us = 0;
            previous_epoch = Some(epoch);
        }
        Ok(Self {
            recording,
            revision,
            earliest_chat_utc_us,
            intervals,
            ranges,
        })
    }

    pub fn intervals(&self) -> &[Interval] {
        &self.intervals
    }

    pub fn ranges(&self) -> &[PlayableRange] {
        &self.ranges
    }

    pub fn earliest_media_utc_us(&self) -> Option<i64> {
        self.recording
            .platform_start_utc_us
            .checked_add(self.ranges.first()?.broadcast_us.start)
    }

    /// A message inside a gap has no playback instant. Never queue it at
    /// the next available frame.
    pub fn playback_at_utc(&self, utc_us: i64) -> Option<i64> {
        self.playback_at_broadcast(utc_us.checked_sub(self.recording.platform_start_utc_us)?)
    }

    pub fn playback_at_broadcast(&self, offset_us: i64) -> Option<i64> {
        let index = self
            .ranges
            .partition_point(|r| r.broadcast_us.end <= offset_us);
        let range = self.ranges.get(index)?;
        range
            .broadcast_us
            .contains(&offset_us)
            .then(|| range.playback_us.start + (offset_us - range.broadcast_us.start))
    }

    pub fn position_at(&self, playback_us: i64) -> Option<Position> {
        let index = self
            .ranges
            .partition_point(|r| r.playback_us.end <= playback_us);
        let range = self.ranges.get(index)?;
        range.playback_us.contains(&playback_us).then(|| Position {
            broadcast: self.recording.broadcast.clone(),
            offset_us: range.broadcast_us.start + (playback_us - range.playback_us.start),
        })
    }

    pub fn resume(&self, position: &Position) -> Option<i64> {
        if position.broadcast != self.recording.broadcast {
            return None;
        }
        self.playback_at_broadcast(position.offset_us)
    }
}
