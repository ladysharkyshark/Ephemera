use crate::{
    App, Filter, Message, Page,
    client::Edit,
    clock::{self, Target},
    look::*,
};
use ephemera_api::{
    Subscription as Channel, SubscriptionError, SubscriptionStatus,
    playback::RecordingSummary,
    storage::{Protection, Retention, StorageStatus},
};
use iced::{
    Center, Color, Fill, border,
    widget::{
        button, column, container, progress_bar, responsive, row, scrollable, space, text,
        text_input,
    },
};

fn bytes(value: impl Into<i128>) -> String {
    let value = value.into();
    if value >= 1_000_000_000 {
        format!("{:.2} GB", value as f64 / 1e9)
    } else {
        format!("{:.1} MB", value as f64 / 1e6)
    }
}

pub fn date(us: i64) -> String {
    jiff::Timestamp::from_microsecond(us)
        .map(|t| t.strftime("%b %-d, %Y   %H:%M UTC").to_string())
        .unwrap_or_else(|_| "Unknown start".into())
}

fn badge(label: &str, ink: Color) -> Element<'_> {
    container(text(label).size(12).font(BOLD).color(ink))
        .padding([5, 9])
        .style(move |_| container::background(ink.scale_alpha(0.12)).border(border::rounded(6)))
        .into()
}

fn heading(label: &str, subtitle: String) -> Element<'_> {
    column![
        text(label).size(32).font(BOLD),
        text(subtitle).color(SOFT).size(15)
    ]
    .spacing(5)
    .into()
}

fn storage_panel(status: &StorageStatus) -> Element<'_> {
    let rule = match status.retention {
        Retention::Notify => "Notify only",
        Retention::DeleteExpired => "Delete expired recordings",
        Retention::DeleteOldest => "Delete oldest eligible recordings",
    };
    let rule = match status.expire_after_days {
        Some(days) => format!("{rule}   ·   {days} day expiry"),
        None => rule.to_owned(),
    };
    let mut panel_rows = column![
        row![
            text("Storage").font(BOLD).size(19),
            space::horizontal(),
            text(rule).color(SOFT)
        ]
        .align_y(Center),
        text(format!(
            "{} of {} in completed recordings",
            bytes(status.completed_bytes),
            bytes(status.completed_target_bytes)
        )),
        text(format!(
            "{} active   ·   {} unfinished   ·   {} in use",
            bytes(status.active_bytes),
            bytes(status.backlog_bytes),
            bytes(status.in_use_bytes)
        ))
        .color(SOFT),
    ]
    .spacing(8);
    for (index, volume) in status.filesystems.iter().enumerate() {
        let name = if index == 0 { "Recordings" } else { "Settings" };
        let ink = if volume.shortfall() > 0 { WARN } else { INK };
        panel_rows = panel_rows.push(
            text(format!(
                "{name}   ·   {} free   ·   {} minimum   ·   {} forecast ({} min)",
                bytes(volume.available_bytes),
                bytes(volume.minimum_free_bytes),
                bytes(volume.forecast_bytes),
                status.forecast_minutes,
            ))
            .color(ink),
        );
    }
    if status.waiting_bytes > 0 {
        panel_rows = panel_rows.push(
            text(format!(
                "Waiting broadcasts need {} of additional reserve.",
                bytes(status.waiting_bytes)
            ))
            .color(WARN),
        );
    }
    let mut protected = vec![];
    for (reason, label) in [
        (Protection::Active, "active"),
        (Protection::Unfinished, "unfinished"),
        (Protection::InUse, "in use"),
        (Protection::Pinned, "pinned"),
        (Protection::Unrecognized, "unrecognized"),
        (Protection::CleanupFailed, "cleanup failed"),
    ] {
        let count = status
            .recordings
            .iter()
            .filter(|r| r.protection == Some(reason))
            .count();
        if count > 0 {
            protected.push(format!("{count} {label}"));
        }
    }
    if !protected.is_empty() {
        panel_rows = panel_rows
            .push(text(format!("Protected   ·   {}", protected.join("   ·   "))).color(SOFT));
    }
    for missed in status.interruptions.iter().rev().take(3) {
        let duration = missed.end_utc_us.map_or_else(
            || "ongoing".into(),
            |end| clock::time(end.saturating_sub(missed.start_utc_us)),
        );
        panel_rows = panel_rows.push(
            text(format!(
                "Capture interrupted   ·   {}   ·   {}   ·   {duration}",
                missed.channel,
                date(missed.start_utc_us)
            ))
            .color(WARN),
        );
    }
    container(panel_rows)
        .style(panel)
        .padding([16, 20])
        .width(Fill)
        .into()
}

fn problem(channel: &Channel) -> Option<String> {
    if let Some(error) = channel.error {
        let description = match error {
            SubscriptionError::Media => "Media unavailable",
            SubscriptionError::Platform => "Kick did not respond",
            SubscriptionError::Storage => "Cannot write the recording",
            SubscriptionError::Space => "Recording interrupted by low disk space",
        };
        return Some(match channel.retry_after_seconds {
            Some(seconds) => format!("{description} · retry in {seconds}s"),
            None => description.into(),
        });
    }
    let status = channel.capture.as_ref()?;
    let mut warnings = vec![];
    if status.video_gap_us > 0 {
        warnings.push(format!(
            "{} missing video",
            clock::time(status.video_gap_us)
        ))
    }
    if status.degraded_fragments > 0 {
        warnings.push("Source quality changed".into())
    }
    if status.audio_gap_us > 0 || status.unavailable_audio > 0 {
        warnings.push("Incomplete audio".into())
    }
    (!warnings.is_empty()).then(|| warnings.join(" · "))
}

impl App {
    pub fn view(&self) -> Element<'_> {
        if let Some(w) = &self.watch {
            return w.view(self.history.unavailable());
        }
        responsive(move |size| self.browse(size.width)).into()
    }

    fn browse(&self, width: f32) -> Element<'_> {
        let compact = width < 920.;
        let nav = |page, label: &'static str, symbol| {
            let active = self.page == page;
            action(label, symbol, if active { ACCENT } else { SOFT })
                .style(if active { selected } else { quiet })
                .on_press(Message::Page(page))
        };
        let online = self.connected && self.library_error.is_none();
        let status = if online { LIVE } else { WARN };
        let mark = row![
            icon(Icon::Mark, 31., ACCENT),
            text("Ephemera").size(24).font(BOLD)
        ]
        .spacing(9)
        .align_y(Center);
        let header = row![
            mark,
            space::horizontal().width(if compact { 12 } else { 28 }),
            nav(Page::Recordings, "Recordings", Icon::Recordings),
            nav(Page::Channels, "Channels", Icon::Channels),
            space::horizontal(),
            badge(
                if online {
                    "Connected"
                } else if self.fetching {
                    "Connecting"
                } else {
                    "Offline"
                },
                status
            ),
            tool(Icon::Refresh, Message::Library)
        ]
        .align_y(Center)
        .spacing(8);
        let header = container(container(header).max_width(1160))
            .padding([15, 26])
            .center_x(Fill)
            .style(|_| container::background(PANEL));
        let mut body = column![].spacing(16);
        if self.history.unavailable() {
            body = body.push(
                text("Watch history could not be saved. Check your local state directory.")
                    .color(WARN),
            )
        }
        if let Some(e) = self.library_error {
            body = body.push(text(e.message()).color(WARN))
        }
        if let Some(warning) = self.storage.as_ref().and_then(|s| s.warning.as_ref()) {
            body = body.push(text(warning).color(WARN));
        }
        let content = match self.page {
            Page::Recordings => self.library_view(compact),
            Page::Channels => self.channel_view(compact),
        };
        let main = container(body.push(content)).max_width(1100).width(Fill);
        container(column![
            header,
            scrollable(container(main).padding([30, 28]).center_x(Fill))
        ])
        .style(|_| container::background(BASE).color(INK))
        .width(Fill)
        .height(Fill)
        .into()
    }

    fn library_view(&self, compact: bool) -> Element<'_> {
        let live = self.recordings.iter().filter(|r| r.growing).count();
        let total = self.recordings.iter().map(|r| r.stored_bytes).sum::<i64>();
        let count = self.recordings.len();
        let subtitle = format!(
            "{live} live   ·   {} finished   ·   {} stored",
            count - live,
            bytes(total)
        );
        let add = action("Add channel", Icon::Add, BASE)
            .style(primary)
            .on_press(Message::Page(Page::Channels));
        let title = row![
            heading("Recordings", subtitle),
            space::horizontal(),
            button(
                text(if self.storage_open {
                    "Hide storage".to_owned()
                } else if !compact
                    && let Some(volume) = self.storage.as_ref().and_then(|s| s.filesystems.first())
                {
                    format!("Storage   ·   {} free", bytes(volume.available_bytes))
                } else {
                    "Storage".to_owned()
                })
                .size(15)
            )
            .padding([9, 12])
            .style(secondary)
            .on_press(Message::ToggleStorage),
            add
        ]
        .spacing(12)
        .align_y(Center);
        let option = |filter, label: &'static str| {
            button(text(label).size(15))
                .padding([8, 15])
                .style(if self.filter == filter {
                    secondary
                } else {
                    quiet
                })
                .on_press(Message::Filter(filter))
        };
        let tools = row![
            option(Filter::All, "All"),
            option(Filter::Live, "Live"),
            option(Filter::Finished, "Finished"),
            space::horizontal(),
            text_input("Search recordings", &self.search)
                .on_input(Message::Search)
                .size(15)
                .width(240)
                .padding(10)
                .style(input)
        ]
        .align_y(Center)
        .spacing(5);
        let mut body = column![title].spacing(24);
        if self.storage_open {
            body = body.push(match &self.storage {
                Some(status) => storage_panel(status),
                None => text("Storage details are unavailable.").color(WARN).into(),
            });
        }
        if count == 0 {
            let loading = self.fetching && self.library_error.is_none();
            let (title, hint) = if loading {
                ("Loading recordings…", "")
            } else if self.library_error.is_some() {
                (
                    "Library unavailable",
                    "We'll retry the connection automatically.",
                )
            } else if self.channels.is_empty() {
                (
                    "Your library is empty",
                    "Add a Kick channel to record its next broadcast.",
                )
            } else {
                (
                    "Waiting for a broadcast",
                    "Recordings will appear here when a channel goes live.",
                )
            };
            let empty = column![
                icon(Icon::Recordings, 48., ACCENT),
                text(title).size(24).font(BOLD),
                text(hint).size(16).color(SOFT),
            ]
            .align_x(Center)
            .spacing(14);
            return body
                .push(
                    container(empty)
                        .center_x(Fill)
                        .padding([82, 24])
                        .style(panel),
                )
                .into();
        }
        body = body.push(tools);
        let mut items = column![].spacing(12);
        let needle = self.search.trim().to_lowercase();
        let mut matches = 0;
        for row in &self.recordings {
            if (self.filter == Filter::Live && !row.growing)
                || (self.filter == Filter::Finished && row.growing)
                || !(row
                    .channel
                    .as_deref()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&needle)
                    || row.broadcast_id.to_lowercase().contains(&needle))
            {
                continue;
            }
            matches += 1;
            items = items.push(self.recording(row, compact));
        }
        if matches == 0 {
            items = items.push(
                container(text("No matching recordings").color(SOFT))
                    .center_x(Fill)
                    .padding(40),
            )
        }
        body.push(items).into()
    }

    fn recording<'a>(&'a self, rec: &'a RecordingSummary, compact: bool) -> Element<'a> {
        let name = rec.channel.as_deref().unwrap_or(&rec.broadcast_id);
        let saved = self.history.get(&self.server.key(&rec.broadcast_id));
        let start = rec
            .earliest_video_utc_us
            .unwrap_or(rec.platform_start_utc_us)
            .saturating_sub(rec.platform_start_utc_us);
        let duration = rec.end_us.unwrap_or(start).saturating_sub(start);
        let resume = !saved.finished
            && saved.broadcast_us > start
            && saved.broadcast_us < rec.end_us.unwrap_or(0);
        let title = row![
            text(name).size(21).font(BOLD),
            if rec.growing {
                badge("LIVE", LIVE)
            } else if saved.finished {
                badge("Watched", SOFT)
            } else {
                badge("Finished", SOFT)
            }
        ]
        .align_y(Center)
        .spacing(12);
        let details = row![
            text(date(rec.platform_start_utc_us)),
            icon(Icon::Clock, 15., SOFT),
            text(clock::time(duration)),
            text("·"),
            text(bytes(rec.stored_bytes))
        ]
        .spacing(10)
        .align_y(Center);
        let mut info = column![
            title,
            container(details).style(|_| container::Style {
                text_color: Some(SOFT),
                ..Default::default()
            })
        ]
        .spacing(8)
        .width(Fill);
        if let Some(warning) = self
            .channels
            .iter()
            .find(|ch| ch.broadcast_id.as_ref() == Some(&rec.broadcast_id))
            .and_then(problem)
        {
            info = info.push(text(warning).color(WARN).size(14));
        }
        if resume {
            let part = (saved.broadcast_us - start) as f32 / duration as f32;
            info = info.push(progress_bar(0.0..=1., part).length(200).girth(4))
        }
        let open = |target| Message::Open(rec.broadcast_id.clone(), target);
        let mut buttons = row![].align_y(Center).spacing(8);
        if duration <= 0 {
            buttons = buttons.push(
                text(if rec.growing {
                    "Capturing…"
                } else {
                    "No video"
                })
                .color(SOFT),
            )
        } else {
            if resume || rec.growing {
                let beginning = if compact {
                    tool(Icon::Beginning, open(Target::Beginning))
                } else {
                    action("From start", Icon::Beginning, SOFT)
                        .style(quiet)
                        .on_press(open(Target::Beginning))
                };
                buttons = buttons.push(beginning);
            }
            if resume && rec.growing {
                buttons = buttons.push(
                    action("Go live", Icon::Live, LIVE)
                        .style(quiet)
                        .on_press(open(Target::Live)),
                );
            }
            let (label, target) = if resume {
                (
                    format!("Resume {}", clock::time(saved.broadcast_us - start)),
                    Target::Broadcast(saved.broadcast_us),
                )
            } else if rec.growing {
                ("Watch live".into(), Target::Live)
            } else if saved.finished {
                ("Replay".into(), Target::Beginning)
            } else {
                ("Play".into(), Target::Beginning)
            };
            buttons = buttons.push(
                button(
                    row![icon(Icon::Play, 16., BASE), text(label).font(BOLD).size(15)]
                        .spacing(7)
                        .align_y(Center),
                )
                .padding([10, 14])
                .style(primary)
                .on_press(open(target)),
            )
        }
        let avatar = (!compact).then(|| {
            let first = name.chars().next().unwrap_or('?').to_ascii_uppercase();
            container(
                text(first.to_string())
                    .font(BOLD)
                    .size(26)
                    .color(if rec.growing { LIVE } else { ACCENT }),
            )
            .center(56)
            .style(|_| container::background(RAISED).border(border::rounded(16)))
        });
        container(row![avatar, info, buttons].spacing(17).align_y(Center))
            .width(Fill)
            .style(panel)
            .padding([19, 20])
            .into()
    }

    fn channel_view(&self, compact: bool) -> Element<'_> {
        let active = self.channels.iter().filter(|c| c.enabled).count();
        let title = heading(
            "Channels",
            format!("{active} enabled   ·   {} total", self.channels.len()),
        );
        let mut field = text_input("Kick channel name or URL", &self.channel)
            .style(input)
            .padding(12);
        if self.editing.is_none() {
            field = field.on_input(Message::Channel).on_submit(Message::Submit)
        }
        let submit = action("Subscribe", Icon::Add, BASE)
            .style(primary)
            .on_press_maybe(
                (self.editing.is_none() && !self.channel.trim().is_empty())
                    .then_some(Message::Submit),
            );
        let mut form = column![
            row![field, submit].spacing(12).align_y(Center),
            text("Enabled channels record automatically, even when this window is closed.")
                .size(14)
                .color(SOFT)
        ]
        .spacing(10);
        if let Some(err) = self.edit_error {
            form = form.push(text(err).color(WARN))
        }
        let mut list = column![title, container(form).padding(18).style(panel)].spacing(16);
        for ch in &self.channels {
            let (status, ink) = match ch.status {
                SubscriptionStatus::Live => ("Live", LIVE),
                SubscriptionStatus::Offline => ("Offline", SOFT),
                SubscriptionStatus::Checking => ("Checking", ACCENT),
                SubscriptionStatus::Disabled => ("Disabled", SOFT),
                SubscriptionStatus::Retrying => ("Retrying", WARN),
            };
            let mut info = column![
                row![text(&ch.channel).size(20).font(BOLD), badge(status, ink)]
                    .spacing(10)
                    .align_y(Center)
            ]
            .spacing(6)
            .width(Fill);
            if let Some(why) = problem(ch) {
                info = info.push(text(why).color(WARN).size(14))
            }
            if let Some(c) = &ch.capture {
                info = info.push(
                    text(format!("{} recorded", bytes(c.stored_bytes)))
                        .size(14)
                        .color(SOFT),
                )
            }
            let mut buttons = row![].align_y(Center).spacing(7);
            if self.confirm.as_ref() == Some(&ch.channel) {
                info = info.push(
                    text("Remove this subscription? Recordings will stay.")
                        .size(14)
                        .color(WARN),
                );
                buttons = buttons
                    .push(
                        button("Cancel")
                            .padding(10)
                            .style(quiet)
                            .on_press(Message::Confirm(None)),
                    )
                    .push(
                        button("Remove")
                            .padding(10)
                            .style(primary)
                            .on_press(Message::Edit(Edit::Remove(ch.channel.clone()))),
                    )
            } else {
                let enabled = self.editing.is_none();
                if let Some(id) = &ch.broadcast_id
                    && self
                        .recordings
                        .iter()
                        .any(|r| r.broadcast_id == *id && r.end_us.is_some())
                {
                    buttons = buttons.push(
                        action(
                            if compact { "Live" } else { "Watch live" },
                            Icon::Play,
                            BASE,
                        )
                        .style(primary)
                        .on_press(Message::Open(id.clone(), Target::Live)),
                    );
                }
                buttons = buttons
                    .push(
                        button(if ch.enabled { "Disable" } else { "Enable" })
                            .padding([9, 13])
                            .style(secondary)
                            .on_press_maybe(enabled.then(|| {
                                Message::Edit(Edit::Enable(ch.channel.clone(), !ch.enabled))
                            })),
                    )
                    .push(button("Remove").padding(10).style(quiet).on_press_maybe(
                        enabled.then(|| Message::Confirm(Some(ch.channel.clone()))),
                    ));
            }
            list = list.push(
                container(
                    row![icon(Icon::Channels, 24., ink), info, buttons]
                        .spacing(16)
                        .align_y(Center),
                )
                .width(Fill)
                .style(panel)
                .padding([16, 20]),
            )
        }
        list.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ephemera_api::{CaptureStatus, SubscriptionStatus};

    #[test]
    fn channel_cards_report_failures_and_partial_capture() {
        let mut channel = Channel {
            channel: "example".into(),
            enabled: true,
            status: SubscriptionStatus::Retrying,
            broadcast_id: None,
            error: Some(SubscriptionError::Storage),
            retry_after_seconds: Some(12),
            capture: None,
            chat: None,
        };
        assert_eq!(
            problem(&channel).as_deref(),
            Some("Cannot write the recording · retry in 12s")
        );
        channel.status = SubscriptionStatus::Live;
        channel.error = None;
        channel.retry_after_seconds = None;
        channel.capture = Some(CaptureStatus::default());
        assert!(problem(&channel).is_none());
        channel.capture = Some(CaptureStatus {
            video_gap_us: 6 * clock::SECOND,
            degraded_fragments: 2,
            unavailable_audio: 1,
            ..Default::default()
        });
        assert_eq!(
            problem(&channel).as_deref(),
            Some("0:06 missing video · Source quality changed · Incomplete audio")
        );
    }
}
