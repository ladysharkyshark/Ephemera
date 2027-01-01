mod buffering;
mod chat;
mod client;
mod clock;
mod controls;
#[cfg(feature = "hardware-check")]
mod hardware;
mod history;
mod look;
mod view;
mod watch;

use curiosa_video::{Event, State};
use ephemera_api::{
    Subscription as Channel,
    chat::ChatPage,
    playback::{PlaybackSession, RecordingSummary},
    storage::StorageStatus,
};
use iced::{Color, Subscription, Task, Theme, keyboard, theme, window};
use std::{
    env,
    sync::Arc,
    time::{Duration, Instant},
};

use client::{Edit, Error, Reply, Server};
use clock::{SECOND, Target};
use history::History;
use watch::Watch;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let address = args
        .next()
        .unwrap_or_else(|| "http://127.0.0.1:8787".into());
    if matches!(address.as_str(), "-h" | "--help") {
        println!("Usage: ephemera-desktop [http://127.0.0.1:8787]");
        return Ok(());
    }
    if args.next().is_some() {
        return Err("expected a single daemon origin".into());
    }
    let server = Server::new(&address)?;
    gstreamer::glib::set_application_name("Ephemera");
    gstreamer::init()?;
    let _buffering = gstreamer::glib::Object::new::<buffering::DashBuffering>();
    let update = App::update;
    #[cfg(feature = "hardware-check")]
    let update = hardware::observe(update);
    iced::application(move || App::new(server.clone()), update, App::view)
        .title("Ephemera")
        .subscription(App::subscription)
        .theme(|_: &App| look::theme())
        .settings(iced::Settings {
            default_text_size: 16.into(),
            ..Default::default()
        })
        // Curiosa draws the video in a subsurface below the Iced window.
        .style(|_, theme: &Theme| theme::Style {
            background_color: Color::TRANSPARENT,
            ..theme::default(theme)
        })
        .window(window::Settings {
            size: (1160., 760.).into(),
            min_size: Some((740., 500.).into()),
            transparent: true,
            exit_on_close_request: false,
            platform_specific: window::settings::PlatformSpecific {
                application_id: "io.github.ladysharkyshark.ephemera".into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .run()?;
    Ok(())
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Page {
    Recordings,
    Channels,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Filter {
    All,
    Live,
    Finished,
}

#[derive(Debug, Clone)]
enum Message {
    Page(Page),
    Filter(Filter),
    Search(String),
    Channel(String),
    Submit,
    Edit(Edit),
    Confirm(Option<String>),
    Edited(Reply<()>),
    Library,
    Recordings(Reply<Vec<RecordingSummary>>),
    Capacity(Reply<Arc<StorageStatus>>),
    ToggleStorage,
    Channels(Reply<Vec<Channel>>),
    Open(String, Target),
    Opened(u64, Target, Reply<Arc<PlaybackSession>>),
    Poll,
    Refreshed(u64, Reply<Arc<PlaybackSession>>),
    ChatReady(u64, u64, i64, Reply<Arc<ChatPage>>),
    ToggleChat,
    ChatDelay(i32),
    HideDeleted(bool),
    Video((u64, Event)),
    Tick,
    Toggle,
    Back,
    Close,
    Fullscreen,
    Moved,
    Seek(i64),
    CommitSlider,
    Jump(i64),
    Beginning,
    Live,
    Retry,
    RateMenu,
    Rate(f64),
    PreviewRate(f64),
    Volume(f64),
    Mute,
    Key(keyboard::Event),
}

struct App {
    server: Server,
    history: History,
    recordings: Vec<RecordingSummary>,
    storage: Option<Arc<StorageStatus>>,
    storage_open: bool,
    channels: Vec<Channel>,
    library_error: Option<Error>,
    connected: bool,
    fetching: bool,
    page: Page,
    filter: Filter,
    search: String,
    channel: String,
    edit_error: Option<&'static str>,
    editing: Option<Edit>,
    confirm: Option<String>,
    watch: Option<Watch>,
    // Ignore responses and events from a player which has since closed.
    generation: u64,
}

impl App {
    fn new(server: Server) -> (Self, Task<Message>) {
        let tasks = Task::batch([
            #[cfg(feature = "hardware-check")]
            hardware::commands(),
            Task::perform(server.clone().library(), Message::Recordings),
            Task::perform(server.clone().storage(), Message::Capacity),
            Task::run(server.clone().events(), Message::Channels),
        ]);
        (
            Self {
                server,
                history: History::open().unwrap_or_default(),
                recordings: vec![],
                storage: None,
                storage_open: false,
                channels: vec![],
                library_error: None,
                connected: false,
                fetching: true,
                page: Page::Recordings,
                filter: Filter::All,
                search: String::new(),
                channel: String::new(),
                edit_error: None,
                editing: None,
                confirm: None,
                watch: None,
                generation: 0,
            },
            tasks,
        )
    }

    fn subscription(&self) -> Subscription<Message> {
        use iced::{Event as Input, event::Status, keyboard::Event::KeyPressed, mouse};

        let mut subs = vec![
            window::close_requests().map(|_| Message::Close),
            iced::event::listen_with(|event, status, _| match (status, event) {
                (Status::Ignored, Input::Keyboard(key @ KeyPressed { .. })) => {
                    Some(Message::Key(key))
                }
                // Slider arrow keys and Ctrl+wheel publish changes without
                // a pointer release. Apply those changes immediately too.
                (
                    Status::Captured,
                    Input::Keyboard(KeyPressed { .. })
                    | Input::Mouse(mouse::Event::WheelScrolled { .. }),
                ) => Some(Message::CommitSlider),
                _ => None,
            }),
        ];
        if let Some(w) = &self.watch {
            if let Some(m) = &w.media {
                subs.push(m.video.events().with(self.generation).map(Message::Video));
                let interval = if w.chat_open() { 50 } else { 150 };
                subs.push(
                    iced::time::every(Duration::from_millis(interval)).map(|_| Message::Tick),
                );
                if m.session.detail.recording.growing {
                    subs.push(iced::time::every(Duration::from_secs(1)).map(|_| Message::Poll));
                }
            }
        } else {
            subs.push(iced::time::every(Duration::from_secs(5)).map(|_| Message::Library));
        }
        Subscription::batch(subs)
    }

    fn load(&mut self, target: Target) -> Task<Message> {
        let release = self.release();
        let Some(w) = &mut self.watch else {
            return release;
        };
        w.loading = true;
        w.failure = None;
        w.notice = None;
        w.refreshing = false;
        w.rate_menu = false;
        w.rate_preview = None;
        w.seek_preview = None;
        w.paused = None;
        let token = self.generation;
        let session = self
            .server
            .clone()
            .session(w.row.broadcast_id.clone(), None);
        Task::batch([
            release,
            Task::perform(session, move |result| {
                Message::Opened(token, target, result)
            }),
        ])
    }

    fn save(&mut self) {
        if let Some(w) = &mut self.watch {
            w.sample();
            w.saved = Instant::now();
            // History keeps unsaved changes visible in the UI and retries
            // them on the next save. A failed open leaves the file alone.
            let _ = self
                .history
                .save(&self.server.key(&w.row.broadcast_id), w.progress);
        }
    }

    fn release(&mut self) -> Task<Message> {
        self.generation += 1;
        if let Some(w) = &mut self.watch
            && let Some(media) = w.media.take()
        {
            w.chat.reset();
            return Task::future(self.server.clone().release(media.session.id.clone())).discard();
        }
        Task::none()
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        use Message::*;
        match message {
            Library if !self.fetching => {
                self.fetching = true;
                return Task::batch([
                    Task::perform(self.server.clone().library(), Recordings),
                    Task::perform(self.server.clone().storage(), Capacity),
                ]);
            }
            Library => {}
            Capacity(result) => self.storage = result.ok(),
            ToggleStorage => self.storage_open = !self.storage_open,
            Recordings(result) => {
                self.fetching = false;
                self.library_error = result.as_ref().err().copied();
                if let Ok(rows) = result {
                    self.recordings = rows
                }
            }
            Channels(result) => {
                let reconnecting = !self.connected;
                self.connected = result.is_ok();
                if let Ok(rows) = result {
                    let changed = rows.len() != self.channels.len()
                        || rows
                            .iter()
                            .zip(&self.channels)
                            .any(|(a, b)| a.broadcast_id != b.broadcast_id || a.status != b.status);
                    self.channels = rows;
                    if self.watch.is_none() && (changed || reconnecting) {
                        return self.update(Library);
                    }
                }
            }
            Page(to) => {
                self.page = to;
                self.confirm = None;
                self.edit_error = None;
                return self.update(Library);
            }
            Filter(filter) => self.filter = filter,
            Search(value) => self.search = value,
            Channel(value) => {
                self.channel = value;
                self.edit_error = None
            }
            Submit if !self.channel.trim().is_empty() => {
                return self.update(Edit(client::Edit::Add(self.channel.clone())));
            }
            Confirm(channel) => self.confirm = channel,
            Edit(edit) if self.editing.is_none() => {
                self.editing = Some(edit.clone());
                self.edit_error = None;
                self.confirm = None;
                return Task::perform(self.server.clone().edit(edit), Edited);
            }
            Edited(result) => {
                let action = self.editing.take();
                match result {
                    Ok(()) => {
                        if matches!(action, Some(client::Edit::Add(_))) {
                            self.channel.clear()
                        }
                        return self.update(Library);
                    }
                    Err(Error::Status(reqwest::StatusCode::CONFLICT)) => {
                        self.edit_error = Some("You already follow this channel.")
                    }
                    Err(e) => self.edit_error = Some(e.message()),
                }
            }
            Submit | Edit(_) => {}
            Open(id, target) => {
                if let Some(row) = self.recordings.iter().find(|r| r.broadcast_id == id) {
                    let progress = self.history.get(&self.server.key(&id));
                    self.watch = Some(Watch::new(row.clone(), progress));
                    return self.load(target);
                }
            }
            Opened(token, target, result) => {
                if token != self.generation || self.watch.is_none() {
                    if let Ok(session) = result {
                        return Task::future(self.server.clone().release(session.id.clone()))
                            .discard();
                    }
                    return Task::none();
                }
                let w = self.watch.as_mut().unwrap();
                w.loading = false;
                match result {
                    Ok(session) => {
                        if let Err(reason) = w.start(&self.server, session.clone(), target) {
                            w.failure = Some(reason);
                            return Task::future(self.server.clone().release(session.id.clone()))
                                .discard();
                        }
                    }
                    Err(e) => w.failure = Some(e.message()),
                }
            }
            Close | Back => {
                self.save();
                let release = self.release();
                let fullscreen = self.watch.take().is_some_and(|w| w.fullscreen);
                if matches!(message, Close) {
                    return release.chain(iced::exit());
                }
                let mode = if fullscreen {
                    window_mode(false)
                } else {
                    Task::none()
                };
                return Task::batch([release, mode, self.update(Library)]);
            }
            Key(event) => return self.key(event),
            other => return self.player(other),
        }
        Task::none()
    }

    fn key(&mut self, event: keyboard::Event) -> Task<Message> {
        use Message::*;
        use iced::keyboard::{Key, key::Named};
        let keyboard::Event::KeyPressed { key, modifiers, .. } = event else {
            return Task::none();
        };
        if modifiers.control() && key.as_ref() == Key::Character("q") {
            return self.update(Close);
        }
        let Some(w) = &self.watch else {
            return match key.as_ref() {
                Key::Named(Named::Escape) if self.confirm.is_some() => self.update(Confirm(None)),
                Key::Named(Named::Escape) if self.page == self::Page::Channels => {
                    self.update(Page(self::Page::Recordings))
                }
                Key::Named(Named::Escape) => self.update(Search(String::new())),
                Key::Named(Named::F5) => self.update(Library),
                _ => Task::none(),
            };
        };
        let command = match key.as_ref() {
            Key::Named(Named::Escape) if w.rate_menu => RateMenu,
            Key::Named(Named::Escape) if w.fullscreen => Fullscreen,
            Key::Named(Named::Escape) => Back,
            Key::Named(Named::Space) | Key::Character("k") => Toggle,
            Key::Named(Named::Home) => Beginning,
            Key::Named(Named::End) if w.row.growing => Live,
            Key::Named(Named::ArrowLeft) | Key::Character("j") => Jump(-10 * SECOND),
            Key::Named(Named::ArrowRight) | Key::Character("l") => Jump(10 * SECOND),
            Key::Named(Named::ArrowUp) => Volume((w.volume + 0.05).min(1.)),
            Key::Named(Named::ArrowDown) => Volume((w.volume - 0.05).max(0.)),
            Key::Character("m") => Mute,
            Key::Character("c") => ToggleChat,
            Key::Character("f") | Key::Named(Named::F11) => Fullscreen,
            Key::Character("1") => Rate(1.),
            Key::Character("2") => Rate(2.),
            Key::Character("]" | "=" | "+") => Rate(w.progress.preferred + 0.05),
            Key::Character("[" | "-") => Rate(w.progress.preferred - 0.05),
            _ => return Task::none(),
        };
        self.update(command)
    }

    fn player(&mut self, message: Message) -> Task<Message> {
        use Message::*;
        let Some(w) = &mut self.watch else {
            return Task::none();
        };
        if !matches!(
            message,
            Video(_) | Tick | Poll | Refreshed(..) | ChatReady(..)
        ) {
            w.moved = Instant::now();
        }
        match message {
            ChatReady(generation, ticket, start, result) if generation == self.generation => {
                w.chat.receive(ticket, start, result, &w.row);
            }
            ToggleChat if w.media.is_some() => {
                w.progress.chat.visible = Some(!w.chat_open());
                w.chat.reset();
                self.save();
            }
            HideDeleted(hide) => {
                w.progress.chat.hide_deleted = hide;
                self.save();
            }
            ChatDelay(ms) => {
                w.progress.chat.delay_ms = ms.clamp(-chat::MAX_DELAY_MS, chat::MAX_DELAY_MS);
                w.chat.reset();
                self.save();
            }
            Poll => {
                if let Some(m) = &w.media
                    && !w.refreshing
                    && w.failure.is_none()
                {
                    w.refreshing = true;
                    let token = self.generation;
                    let fetch = self
                        .server
                        .clone()
                        .session(w.row.broadcast_id.clone(), Some(m.session.id.clone()));
                    return Task::perform(fetch, move |result| Refreshed(token, result));
                }
            }
            Refreshed(token, result) if token == self.generation => {
                const OFFLINE: &str = "Live updates interrupted. Retrying…";
                w.refreshing = false;
                if let Some(m) = &mut w.media {
                    match result {
                        Ok(session) if m.position.window < session.windows.len() => {
                            if w.notice == Some(OFFLINE) {
                                w.notice = None;
                            }
                            let index = m.position.window;
                            let previous_end = m.session.windows[index].playback_us.end;
                            let extended = session.windows[index].playback_us.end > previous_end;
                            w.row = session.detail.recording.clone();
                            m.session = session;
                            if m.video.state() == State::Ended && extended {
                                // A dynamic MPD can run out of frames before
                                // its next refresh. Resume from the last frame
                                // once the same window actually grows.
                                let offset = w.progress.broadcast_us;
                                return self.load(Target::Broadcast(offset));
                            }
                            if m.video.state() == State::Ended && !w.row.growing {
                                self.save_finished()
                            }
                        }
                        Err(Error::Status(reqwest::StatusCode::GONE)) => {
                            w.failure = Some(Error::Status(reqwest::StatusCode::GONE).message());
                            self.save();
                            return self.release();
                        }
                        _ => w.notice = Some(OFFLINE),
                    }
                }
            }
            Video((token, event)) if token == self.generation => match event {
                Event::Error(_) => {
                    w.failure = Some(
                        "Playback stopped. Check the connection and GStreamer plugins, then retry.",
                    );
                    self.save();
                    return self.release();
                }
                Event::NotSeekable => {
                    w.notice = Some("The player could not seek or apply this speed.")
                }
                Event::State(State::Ended) => self.save_finished(),
                _ => {}
            },
            Tick => {
                w.sample();
                if w.paused_too_long() {
                    self.save();
                    return self.release();
                }
                let chat = w.poll_chat(&self.server, self.generation);
                if w.paused.is_none() && w.saved.elapsed() >= Duration::from_secs(5) {
                    self.save()
                }
                return chat;
            }
            Fullscreen => {
                w.fullscreen = !w.fullscreen;
                return window_mode(w.fullscreen);
            }
            Toggle if w.ended() => {
                let m = w.media.as_ref().unwrap();
                if let Some(next) = m.session.windows.get(m.position.window + 1) {
                    w.seek_preview = Some(next.playback_us.start);
                    return self.player(CommitSlider);
                }
                let target = if w.progress.finished {
                    Target::Beginning
                } else {
                    Target::Broadcast(w.progress.broadcast_us)
                };
                return self.load(target);
            }
            Toggle if w.media.is_some() => {
                w.rate_menu = false;
                w.rate_preview = None;
                let video = &w.media.as_ref().unwrap().video;
                if w.paused.take().is_some() {
                    video.play()
                } else {
                    video.pause();
                    w.paused = Some(Instant::now());
                    self.save();
                }
            }
            Retry | Toggle if !w.loading => {
                let target = Target::Broadcast(w.progress.broadcast_us);
                return self.load(target);
            }
            Beginning => return self.load(Target::Beginning),
            Live if w.row.growing => return self.load(Target::Live),
            Seek(us) => w.seek_preview = Some(us),
            Jump(delta) => {
                if let Some(m) = &w.media {
                    let to = m.position.playback_us.saturating_add(delta);
                    w.seek_preview = Some(to);
                    return self.player(CommitSlider);
                }
            }
            CommitSlider => {
                if let Some(rate) = w.rate_preview.take() {
                    return self.player(Rate(rate));
                }
                if let Some(pos) = w.seek_preview.take()
                    && let Some(m) = &w.media
                {
                    let window = m.position.window;
                    let session = m.session.clone();
                    if let Err(reason) = w.start(&self.server, session, Target::Playback(pos)) {
                        w.failure = Some(reason);
                        self.save();
                        return self.release();
                    }
                    if window != w.media.as_ref().unwrap().position.window {
                        self.generation += 1;
                        w.refreshing = false;
                    }
                    self.save()
                }
            }
            RateMenu => {
                w.rate_menu = !w.rate_menu;
                w.rate_preview = None
            }
            PreviewRate(rate) => w.rate_preview = Some(clock::speed(rate)),
            Rate(rate) => {
                w.progress.preferred = clock::speed(rate);
                w.rate_preview = None;
                w.apply_rate();
                self.save()
            }
            Mute | Volume(_) => {
                if let Volume(value) = message {
                    w.volume = value;
                    w.muted = false;
                } else {
                    w.muted = !w.muted
                }
                if let Some(m) = &w.media {
                    m.video.set_volume(w.volume);
                    m.video.set_muted(w.muted);
                }
            }
            _ => {}
        }
        Task::none()
    }

    fn save_finished(&mut self) {
        let Some(w) = &mut self.watch else { return };
        if let Some(m) = &mut w.media
            && m.video.state() == State::Ended
        {
            // EOS may refer to an older MPD. Never advance watch history
            // to unplayed media if the daemon has since published more.
            let end = m.video.position().max(m.position.local);
            m.position.sample(&m.session, end);
            w.progress.broadcast_us = m.position.broadcast_us;
            w.progress.finished = !m.session.detail.recording.growing
                && m.position.window + 1 == m.session.windows.len()
                && m.position.behind(&m.session) <= SECOND / 4;
            self.save()
        }
    }
}

fn window_mode(fullscreen: bool) -> Task<Message> {
    window::latest().and_then(move |id| {
        window::set_mode(
            id,
            if fullscreen {
                window::Mode::Fullscreen
            } else {
                window::Mode::Windowed
            },
        )
    })
}
