//! The custom renderer must be used throughout the window, including overlays.

use crate::Message;
use iced::{
    Center, Color, Font, Theme, border, color, font,
    theme::Palette,
    widget::{button, container, row, slider, svg, text, text_input},
};

pub type Element<'a> = curiosa_video::Element<'a, Message>;
pub type Button<'a> = button::Button<'a, Message, Theme, curiosa_video::Renderer>;

pub const BASE: Color = color!(0x101d1e);
pub const PANEL: Color = color!(0x192c2d);
pub const RAISED: Color = color!(0x243c3c);
pub const LINE: Color = color!(0x304949);
pub const INK: Color = color!(0xf3f4ed);
pub const SOFT: Color = color!(0xa5bebb);
pub const ACCENT: Color = color!(0xffab96);
pub const LIVE: Color = color!(0x82e2be);
pub const WARN: Color = color!(0xffce85);
pub const BOLD: Font = Font {
    weight: font::Weight::Bold,
    ..Font::DEFAULT
};

pub fn theme() -> Theme {
    Theme::custom(
        "Ephemera",
        Palette {
            background: BASE,
            text: INK,
            primary: ACCENT,
            success: LIVE,
            warning: WARN,
            danger: WARN,
        },
    )
}

pub fn panel(_: &Theme) -> container::Style {
    container::background(PANEL).border(border::rounded(14).color(LINE).width(1))
}

fn styled(fill: Color, fg: Color, hover: Color, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered | button::Status::Pressed => hover,
        button::Status::Disabled => RAISED,
        _ => fill,
    };
    button::Style {
        background: Some(bg.into()),
        text_color: if status == button::Status::Disabled {
            SOFT
        } else {
            fg
        },
        border: border::rounded(9),
        ..Default::default()
    }
}

pub fn primary(_: &Theme, status: button::Status) -> button::Style {
    styled(ACCENT, BASE, color!(0xffc8b3), status)
}

pub fn quiet(_: &Theme, status: button::Status) -> button::Style {
    styled(Color::TRANSPARENT, SOFT, RAISED, status)
}

pub fn secondary(_: &Theme, status: button::Status) -> button::Style {
    styled(RAISED, INK, LINE, status)
}

pub fn selected(_: &Theme, status: button::Status) -> button::Style {
    styled(color!(0x423435), ACCENT, color!(0x584341), status)
}

pub fn input(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let mut style = text_input::default(theme, status);
    let focus = matches!(status, text_input::Status::Focused { .. });
    style.background = BASE.into();
    style.placeholder = SOFT;
    style.value = INK;
    style.border = border::rounded(9)
        .color(if focus { ACCENT } else { LINE })
        .width(1);
    style
}

pub fn scrub(theme: &Theme, status: slider::Status) -> slider::Style {
    let mut style = slider::default(theme, status);
    style.rail.backgrounds = (ACCENT.into(), LINE.into());
    style.rail.width = 5.;
    style.rail.border = border::rounded(3);
    style.handle.background = INK.into();
    style.with_circular_handle(if status == slider::Status::Active {
        6.
    } else {
        8.
    })
}

#[derive(Clone, Copy)]
pub enum Icon {
    Mark,
    Recordings,
    Channels,
    Chat,
    Add,
    Back,
    Play,
    Pause,
    Beginning,
    Live,
    Volume,
    Mute,
    Expand,
    Shrink,
    Refresh,
    Clock,
}

pub fn icon(symbol: Icon, size: f32, ink: Color) -> Element<'static> {
    use Icon::*;
    let d = match symbol {
        Mark => {
            "M4 3h16M4 21h16M6 3c0 6 5 8 6 9 1-1 6-3 6-9M6 21c0-6 5-8 6-9 1 1 6 3 6 9M9 7h6M9 17h6"
        }
        Recordings => "M3 6h18v15H3zM7 3h10M10 10l5 3-5 3z",
        Channels => {
            "M9 12a3 3 0 1 1 6 0 3 3 0 1 1-6 0M6.9 7a7 7 0 0 0 0 10M17.1 7a7 7 0 0 1 0 10M4 4a11.3 11.3 0 0 0 0 16M20 4a11.3 11.3 0 0 1 0 16"
        }
        Chat => "M4 4h16v13H9l-5 4zM8 9h8M8 13h5",
        Add => "M12 5v14M5 12h14",
        Back => "M20 12H4m7-7-7 7 7 7",
        Play => "M6 4v16l13-8z",
        Pause => "M7 5h3v14H7zM14 5h3v14h-3z",
        Beginning => "M5 5v14M19 5v14L8 12z",
        Live => "M4 5v14l10-7zM18 5v14",
        Volume => "M3 9h4l5-5v16l-5-5H3zM16 8a6 6 0 0 1 0 8M19 5a10 10 0 0 1 0 14",
        Mute => "M3 9h4l5-5v16l-5-5H3zM16 9l6 6M16 15l6-6",
        Expand => "M4 10V4h6M14 4h6v6M20 14v6h-6M10 20H4v-6",
        Shrink => "M4 10h6V4M14 4v6h6M20 14h-6v6M10 20v-6H4",
        Refresh => "M4 10a8.3 8.3 0 0 1 15-3l2 3m0-6v6h-6M20 14a8.3 8.3 0 0 1-15 3l-2-3m0 6v-6h6",
        Clock => "M3 12a9 9 0 1 1 18 0 9 9 0 1 1-18 0M12 7v5l4 2",
    };
    let fill = if matches!(symbol, Play | Pause) {
        "black"
    } else {
        "none"
    };
    let data = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path stroke="black" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" fill="{fill}" d="{d}"/></svg>"#
    );
    svg(svg::Handle::from_memory(data.into_bytes()))
        .width(size)
        .height(size)
        .style(move |_, _| svg::Style { color: Some(ink) })
        .into()
}

pub fn action(label: &str, symbol: Icon, ink: Color) -> Button<'_> {
    button(
        row![icon(symbol, 18., ink), text(label).size(15).font(BOLD)]
            .spacing(7)
            .align_y(Center),
    )
    .padding([10, 14])
    .style(secondary)
}

pub fn tool(symbol: Icon, msg: Message) -> Button<'static> {
    button(icon(symbol, 21., INK))
        .padding(9)
        .style(quiet)
        .on_press(msg)
}
