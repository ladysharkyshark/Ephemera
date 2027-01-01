//! Adapted from Curiosa's player controls. Keep the surface in place when
//! showing a menu or hiding controls in fullscreen.

use curiosa_video::{State, video};
use iced::{
    Center, Color, Fill, border, mouse,
    widget::{
        button, column, container, mouse_area, opaque, responsive, row, slider, space, stack, text,
    },
};

use crate::{Message, clock, look::*, watch::Watch};

const CHAT_WIDTH: f32 = 320.;

impl Watch {
    pub fn view(&self, history_error: bool) -> Element<'_> {
        responsive(move |size| {
            let controls_width = if self.fullscreen && self.chat_open() {
                size.width - CHAT_WIDTH
            } else {
                size.width
            };
            self.player_view(history_error, controls_width)
        })
        .into()
    }

    fn player_view(&self, history_error: bool, controls_width: f32) -> Element<'_> {
        let title = self.row.channel.as_ref().unwrap_or(&self.row.broadcast_id);
        let top = row![
            action("Back", Icon::Back, SOFT)
                .style(quiet)
                .on_press(Message::Back),
            text(title).size(21).font(BOLD),
            space::horizontal(),
            (controls_width >= 620.).then(|| text(crate::view::date(
                self.row.platform_start_utc_us
            ))
            .size(14)
            .color(SOFT)),
            self.media.is_some().then(|| action(
                "Chat",
                Icon::Chat,
                if self.chat_open() { ACCENT } else { INK }
            )
            .style(if self.chat_open() {
                selected
            } else {
                secondary
            })
            .on_press(Message::ToggleChat))
        ]
        .align_y(Center)
        .spacing(14);
        let top = container(top)
            .padding([11, 18])
            .width(Fill)
            .style(|_| container::background(PANEL));
        let Some(m) = self.media.as_ref() else {
            let (heading, desc) = if let Some(reason) = self.failure {
                ("Could not play this recording", reason.to_owned())
            } else if self.loading {
                ("Opening recording…", String::new())
            } else {
                ("Paused", "Resume to open a fresh playback session.".into())
            };
            let pane = column![
                icon(
                    if self.failure.is_some() {
                        Icon::Refresh
                    } else {
                        Icon::Play
                    },
                    48.,
                    ACCENT
                ),
                text(heading).font(BOLD).size(24),
                text(desc).color(SOFT)
            ]
            .push((!self.loading).then(|| {
                action(
                    if self.failure.is_some() {
                        "Retry"
                    } else {
                        "Resume"
                    },
                    Icon::Play,
                    BASE,
                )
                .style(primary)
                .on_press(Message::Retry)
            }))
            .spacing(14)
            .align_x(Center);
            return container(column![top, container(pane).center(Fill)])
                .style(|_| container::background(BASE).color(INK))
                .into();
        };
        let show = self.show_controls();
        let on_picture = mouse_area(space().width(Fill).height(Fill))
            .on_press(if self.rate_menu {
                Message::RateMenu
            } else {
                Message::Toggle
            })
            .on_double_click(Message::Fullscreen)
            .interaction(if show {
                mouse::Interaction::Pointer
            } else {
                mouse::Interaction::Hidden
            });
        let state = m.video.state();
        let status = match state {
            State::Loading => Some("Loading video…"),
            State::Buffering => Some("Buffering…"),
            State::Ended if m.position.window + 1 < m.session.windows.len() => {
                Some("Gap in recording · Play to continue")
            }
            State::Ended if self.row.growing => Some("Waiting for more video…"),
            State::Ended if !self.progress.finished => {
                Some("Playback ended early · Play to resume")
            }
            State::Ended => Some("End of recording"),
            State::Failed => Some("Playback stopped"),
            _ => None,
        };
        let waiting = status.map(|line| {
            container(
                container(text(line).size(17).color(INK))
                    .style(|_| {
                        container::background(BASE.scale_alpha(0.9)).border(border::rounded(10))
                    })
                    .padding([12, 18]),
            )
            .center(Fill)
        });
        let mut layers = stack![video(&m.video), on_picture].push(waiting);
        let notice = if history_error {
            Some("Your watch history could not be saved.")
        } else {
            self.notice
        };
        let above = row![
            notice.map(|s| container(text(s).color(WARN).size(15))
                .padding(10)
                .style(|_| container::background(BASE))),
            space::horizontal(),
            self.rate_menu.then(|| opaque(self.speed_menu()))
        ]
        .padding(18)
        .align_y(iced::Bottom);
        let controls = self.controls(controls_width);
        let chat = self
            .chat_open()
            .then(|| self.chat_panel(CHAT_WIDTH, state == State::Loading));
        if self.fullscreen {
            if show {
                layers = layers.push(column![
                    opaque(top),
                    space::vertical(),
                    above,
                    opaque(controls)
                ]);
            }
            let stage = mouse_area(
                container(layers)
                    .center(Fill)
                    .style(|_| container::background(Color::BLACK)),
            )
            .on_move(|_| Message::Moved);
            return row![stage, chat].height(Fill).into();
        }
        let stage = container(layers)
            .center(Fill)
            .style(|_| container::background(Color::BLACK));
        let middle = stack![
            row![stage, chat].height(Fill),
            column![space::vertical(), above]
        ];
        container(column![top, middle, controls])
            .width(Fill)
            .height(Fill)
            .style(|_| container::background(BASE).color(INK))
            .into()
    }

    fn controls(&self, width: f32) -> Element<'_> {
        let compact = width < 965.;
        let m = self.media.as_ref().unwrap();
        let total = m.session.windows.last().unwrap().playback_us.end;
        let now = self.seek_preview.unwrap_or(m.position.playback_us);
        let seek = slider(0.0..=total as f64, now as f64, |v| Message::Seek(v as i64))
            .step(100_000.)
            .height(20)
            .style(scrub)
            .on_release(Message::CommitSlider);
        let time = text(format!("{} / {}", clock::time(now), clock::time(total))).size(15);
        let toggle = if self.paused.is_some() || self.ended() {
            Icon::Play
        } else {
            Icon::Pause
        };
        let start = if compact {
            tool(Icon::Beginning, Message::Beginning)
        } else {
            action("From start", Icon::Beginning, INK)
                .style(quiet)
                .on_press(Message::Beginning)
        };
        let playing = button(icon(toggle, 20., BASE))
            .padding(10)
            .style(primary)
            .on_press(Message::Toggle);
        let mut buttons = row![playing, start, (width >= 540.).then_some(time)]
            .spacing(if compact { 5 } else { 12 })
            .align_y(Center);
        if self.row.growing {
            let label = if m.at_edge { "LIVE" } else { "Go live" };
            buttons = buttons.push(
                action(label, Icon::Live, if m.at_edge { LIVE } else { INK })
                    .style(secondary)
                    .on_press(Message::Live),
            );
            if !compact && !m.at_edge {
                buttons = buttons.push(
                    text(format!(
                        "{} behind",
                        clock::time(m.position.behind(&m.session))
                    ))
                    .size(14)
                    .color(SOFT),
                )
            }
        }
        buttons = buttons.push(space::horizontal());
        if !compact && let Some((_, height)) = m.video.size() {
            buttons = buttons.push(text(format!("{height}p")).size(14).color(SOFT));
        }
        let mute = tool(
            if self.muted || self.volume == 0. {
                Icon::Mute
            } else {
                Icon::Volume
            },
            Message::Mute,
        );
        let rate = button(text(speed_label(m.video.speed())).font(BOLD).size(15))
            .padding([9, 13])
            .style(if self.rate_menu { selected } else { secondary })
            .on_press(Message::RateMenu);
        let full = tool(
            if self.fullscreen {
                Icon::Shrink
            } else {
                Icon::Expand
            },
            Message::Fullscreen,
        );
        let volume = slider(
            0.0..=1.0,
            if self.muted { 0. } else { self.volume },
            Message::Volume,
        )
        .step(0.01)
        .style(scrub)
        .width(if compact { 66 } else { 92 });
        let buttons = buttons
            .push(mute)
            .push((width >= 540.).then_some(volume))
            .push(rate)
            .push(full);
        let mut bar = column![seek, buttons].spacing(8);
        if let Some(next) = m.session.windows.get(m.position.window + 1) {
            let start = next.playback_us.start;
            let previous = m.session.windows[m.position.window].playback_us.end;
            bar = bar.push(
                text(format!(
                    "Gap from {} to {}. Seek past it to continue.",
                    clock::time(previous),
                    clock::time(start)
                ))
                .size(14)
                .color(WARN),
            );
        }
        container(bar)
            .width(Fill)
            .padding([14, 20])
            .style(|_| container::background(PANEL).color(INK))
            .into()
    }

    fn speed_menu(&self) -> Element<'_> {
        let rate = self.rate_preview.unwrap_or(self.progress.preferred);
        let mut preset = row![].spacing(4);
        for value in [1., 1.25, 1.5, 1.75, 2.] {
            preset = preset.push(
                button(text(speed_label(value)).width(Fill).center().size(14))
                    .width(Fill)
                    .padding([8, 4])
                    .style(if rate == value { selected } else { quiet })
                    .on_press(Message::Rate(value)),
            );
        }
        let bar = row![
            text("Playback speed").font(BOLD),
            space::horizontal(),
            text(speed_label(rate)).color(ACCENT).font(BOLD)
        ]
        .align_y(Center);
        let slider = slider(1.0..=2.0, rate, Message::PreviewRate)
            .step(0.01)
            .height(22)
            .style(scrub)
            .on_release(Message::CommitSlider);
        let hint = if self.media.as_ref().is_some_and(|m| m.at_edge) {
            "Live plays at 1×. Rewind to use this speed."
        } else {
            "Use [ and ] to adjust by 0.05×."
        };
        container(column![bar, slider, preset, text(hint).size(14).color(SOFT)].spacing(12))
            .width(344)
            .style(panel)
            .padding(18)
            .into()
    }
}

fn speed_label(rate: f64) -> String {
    let digits = format!("{rate:.2}");
    format!("{}×", digits.trim_end_matches('0').trim_end_matches('.'))
}
