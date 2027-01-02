//! One visible Curiosa surface and its server lease. Playback time always
//! comes from the video sink. Wall time is only used for UI and lease timers.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use curiosa_video::{State, Video};
use ephemera_api::playback::{PlaybackSession, RecordingSummary};

use crate::{
    chat::{MAX_DELAY_MS, Replay},
    client::Server,
    clock::{self, Position, Target},
    history::Progress,
};

pub struct Media {
    pub session: Arc<PlaybackSession>,
    pub video: Video,
    pub position: Position,
    pub at_edge: bool,
}

pub struct Watch {
    pub row: RecordingSummary,
    pub progress: Progress,
    pub media: Option<Media>,
    pub chat: Replay,
    pub paused: Option<Instant>,
    pub loading: bool,
    pub refreshing: bool,
    pub failure: Option<&'static str>,
    pub notice: Option<&'static str>,
    pub seek_preview: Option<i64>,
    pub rate_preview: Option<f64>,
    pub rate_menu: bool,
    pub volume: f64,
    pub muted: bool,
    pub moved: Instant,
    pub saved: Instant,
    pub fullscreen: bool,
}

impl Watch {
    pub fn new(row: RecordingSummary, mut progress: Progress) -> Self {
        progress.preferred = clock::speed(progress.preferred);
        progress.chat.delay_ms = progress.chat.delay_ms.clamp(-MAX_DELAY_MS, MAX_DELAY_MS);
        Self {
            row,
            progress,
            media: None,
            chat: Replay::default(),
            paused: None,
            loading: true,
            refreshing: false,
            failure: None,
            notice: None,
            seek_preview: None,
            rate_preview: None,
            rate_menu: false,
            volume: 0.7,
            muted: false,
            moved: Instant::now(),
            saved: Instant::now(),
            fullscreen: false,
        }
    }

    /// A seek in the current window needs no new pipeline. A seek over a
    /// hole must use the MPD whose local clock covers that side of the gap.
    pub fn start(
        &mut self,
        server: &Server,
        session: Arc<PlaybackSession>,
        target: Target,
    ) -> Result<(), &'static str> {
        let position = Position::resolve(&session, target)
            .ok_or("This recording has no playable video yet.")?;
        self.row = session.detail.recording.clone();
        let at_edge = position.near_live(&session, false);
        let reuse = self
            .media
            .as_ref()
            .is_some_and(|m| m.session.id == session.id && m.position.window == position.window);
        if reuse {
            let m = self.media.as_mut().unwrap();
            m.position = position;
            m.at_edge = at_edge;
        } else {
            let path = &session.windows[position.window].manifest_url;
            let uri = format!("{}{path}", server.address());
            let video = Video::new(&uri).map_err(|_| {
                "Could not initialize the Wayland video player. Check GStreamer and its plugins."
            })?;
            video.set_volume(self.volume);
            video.set_muted(self.muted);
            self.media = Some(Media {
                session,
                video,
                position,
                at_edge,
            });
        }
        self.failure = None;
        self.chat.reset();
        self.notice = None;
        self.progress.finished = false;
        self.seek_preview = None;
        self.rate_menu = false;
        self.loading = false;
        self.apply_rate();
        let m = self.media.as_ref().unwrap();
        m.video.seek(position.local);
        if self.paused.is_none() {
            m.video.play()
        } else {
            m.video.pause()
        }
        Ok(())
    }

    /// Never overwrite the user's preferred speed with the live override.
    pub fn apply_rate(&mut self) {
        let Some(m) = &self.media else { return };
        let rate = if m.at_edge {
            1.
        } else {
            self.progress.preferred
        };
        if m.video.speed() == rate {
            return;
        }
        if rate != 1. && gstreamer::ElementFactory::find("scaletempo").is_none() {
            self.notice =
                Some("Install GStreamer's scaletempo plugin for pitch-preserving playback.");
            return;
        }
        m.video.set_speed(rate);
    }

    pub fn sample(&mut self) {
        let Some(m) = &mut self.media else { return };
        if !matches!(m.video.state(), State::Playing | State::Paused) {
            return;
        }
        m.position.sample(&m.session, m.video.position());
        self.progress.broadcast_us = m.position.broadcast_us;
        let at_edge = m.position.near_live(&m.session, m.at_edge);
        if m.at_edge != at_edge {
            m.at_edge = at_edge;
            if m.session.detail.recording.growing {
                self.apply_rate();
            }
        }
    }

    pub fn paused_too_long(&self) -> bool {
        self.media.as_ref().is_some_and(|m| {
            self.paused.is_some_and(|since| {
                since.elapsed()
                    >= Duration::from_secs((m.session.idle_timeout_seconds / 2).clamp(1, 60))
            })
        })
    }

    pub fn ended(&self) -> bool {
        self.media
            .as_ref()
            .is_some_and(|m| m.video.state() == State::Ended)
    }

    pub fn show_controls(&self) -> bool {
        !self.fullscreen
            || self.paused.is_some()
            || self.rate_menu
            || self.seek_preview.is_some()
            || self.moved.elapsed() < Duration::from_secs(3)
            || self.ended()
    }
}
