//! A bounded page of broadcast timestamps. Fetching can get ahead of the
//! video, but only the sampled media position can reveal an event.

mod panel;
#[cfg(test)]
mod tests;

use std::{
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

use ephemera_api::{
    chat::{ChatEvent, ChatMessage, ChatPage, ChatQuery},
    playback::RecordingSummary,
};
use iced::{Task, task};
use serde::{Deserialize, Serialize};

use crate::{
    Message,
    client::{Reply, Server},
    clock::SECOND,
    watch::Watch,
};

const AHEAD: i64 = 10 * SECOND;
const CONTEXT: u16 = 64;
pub const MAX_DELAY_MS: i32 = 60_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub visible: Option<bool>,
    pub hide_deleted: bool,
    pub delay_ms: i32,
}

#[derive(Default)]
pub struct Replay {
    ticket: u64,
    pending: Option<task::Handle>,
    loaded: Option<Loaded>,
    retry: Option<Instant>,
    waiting_for: Option<u64>,
}

struct Loaded {
    page: Arc<ChatPage>,
    start: i64,
    refresh: i64,
    growing: bool,
}

struct Line<'a> {
    message: &'a ChatMessage,
    deleted: bool,
}

impl Replay {
    pub fn reset(&mut self) {
        // A seek within the same MPD keeps the video generation, and a
        // cancelled HTTP task may already have queued its result.
        *self = Self {
            ticket: self.ticket + 1,
            ..Self::default()
        };
    }

    fn due(&self, at: i64, row: &RecordingSummary, near_live: bool) -> bool {
        if self.pending.is_some()
            || self.retry.is_some_and(|deadline| Instant::now() < deadline)
            || self
                .waiting_for
                .is_some_and(|revision| revision > row.revision)
        {
            return false;
        }
        self.loaded.as_ref().is_none_or(|data| {
            at < data.start
                || at >= data.refresh
                || (near_live && at - data.start >= SECOND)
                || (data.growing && !row.growing)
        })
    }

    pub fn receive(
        &mut self,
        ticket: u64,
        start: i64,
        result: Reply<Arc<ChatPage>>,
        row: &RecordingSummary,
    ) {
        if self.ticket != ticket {
            return;
        }
        self.pending = None;
        let Some(page) = result
            .ok()
            .filter(|p| p.platform_start_utc_us == row.platform_start_utc_us)
        else {
            self.retry = Some(Instant::now() + Duration::from_secs(2));
            return;
        };
        self.retry = None;
        if page.revision != row.revision {
            // A live write can land between the session and history reads.
            // Wait for the next session refresh or retry a superseded page.
            self.waiting_for = Some(page.revision);
            return;
        }
        self.waiting_for = None;
        // On a busy channel the page may fill before the requested end.
        // Recenter on the player before exhausting it, using a new context
        // query so a late arrival or deletion can appear on the next read.
        let horizon = page.next.as_ref().map_or(AHEAD, |next| {
            next.after_us.saturating_sub(start).clamp(0, AHEAD)
        });
        self.loaded = Some(Loaded {
            page,
            start,
            refresh: start.saturating_add((horizon * 3 / 4).max(SECOND / 5)),
            growing: row.growing,
        });
    }

    fn lines(&self, span: &Range<i64>, hide_deleted: bool) -> Vec<Line<'_>> {
        let mut lines = Vec::new();
        let Some(data) = &self.loaded else {
            return lines;
        };
        let entries = &data.page.entries;
        let end = entries.partition_point(|e| e.broadcast_us < span.end);
        let mut cleared = false;
        for entry in entries[..end].iter().rev() {
            if entry.broadcast_us < span.start || lines.len() == 40 {
                break;
            }
            match &entry.event {
                ChatEvent::Clear => cleared = true,
                ChatEvent::Message(message) => {
                    // A deletion may be joined from beyond the page. Its
                    // existence must not spoil a future moderation event.
                    let deleted = cleared || entry.deleted_at_us.is_some_and(|t| t < span.end);
                    if !deleted || !hide_deleted {
                        lines.push(Line { message, deleted });
                    }
                }
                _ => {}
            }
        }
        lines.reverse();
        lines
    }

    fn status(&self, span: &Range<i64>, row: &RecordingSummary) -> Option<&'static str> {
        if self.retry.is_some() {
            return Some("Chat unavailable. Retrying…");
        }
        if self.waiting_for.is_some() && !row.growing {
            return Some("Recording changed. Reopen to refresh chat.");
        }
        let Some(data) = &self.loaded else {
            return Some("Loading chat…");
        };
        let at = span.end.saturating_sub(1);
        if let Some(gap) = data
            .page
            .gaps
            .iter()
            .find(|g| g.start_us <= at && g.end_us.is_none_or(|end| at < end))
        {
            return Some(match gap.reason.as_str() {
                "unrecorded" => "Chat was not recorded.",
                "late_start" if gap.end_us.is_none() => "Waiting for chat…",
                "late_start" => "Chat capture started later.",
                _ => "Some messages may be missing.",
            });
        }
        None
    }
}

impl Watch {
    #[cfg(feature = "hardware-check")]
    pub fn visible_lines(&self) -> usize {
        if self.chat_open() && self.media.is_some() {
            self.chat
                .lines(&self.chat_span(), self.progress.chat.hide_deleted)
                .len()
        } else {
            0
        }
    }

    pub fn chat_open(&self) -> bool {
        self.progress
            .chat
            .visible
            .unwrap_or(self.row.earliest_chat_utc_us.is_some())
    }

    fn chat_span(&self) -> Range<i64> {
        let m = self.media.as_ref().unwrap();
        m.position
            .chat(&m.session, i64::from(self.progress.chat.delay_ms) * 1000)
    }

    pub fn poll_chat(&mut self, server: &Server, generation: u64) -> Task<Message> {
        let Some(m) = &self.media else {
            return Task::none();
        };
        if !self.chat_open() {
            return Task::none();
        }
        let start = self.chat_span().end.max(0);
        let near_live = self.row.growing && m.position.behind(&m.session) < 30 * SECOND;
        if !self.chat.due(start, &self.row, near_live) || start == i64::MAX {
            return Task::none();
        }
        let query = ChatQuery {
            start_us: start,
            end_us: start.saturating_add(AHEAD),
            limit: Some(320),
            before: Some(CONTEXT),
            after_us: None,
            after_sequence: None,
            through_sequence: None,
        };
        self.chat.ticket += 1;
        let ticket = self.chat.ticket;
        let fetch = server.clone().chat(self.row.broadcast_id.clone(), query);
        let (task, handle) = Task::perform(fetch, move |reply| {
            Message::ChatReady(generation, ticket, start, reply)
        })
        .abortable();
        self.chat.pending = Some(handle.abort_on_drop());
        task
    }
}
