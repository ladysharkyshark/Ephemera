use std::borrow::Cow;

use ephemera_api::chat::ChatMessage;
use iced::{
    Center, Color, Fill,
    widget::{button, column, container, rich_text, row, scrollable, space, span, text},
};

use crate::{Message, look::*, watch::Watch};

use super::{Line, MAX_DELAY_MS};

impl Watch {
    pub(crate) fn chat_panel(&self, width: f32, loading: bool) -> Element<'_> {
        let settings = self.progress.chat;
        let range = self.chat_span();
        // The seek target is known before the first picture is presented.
        let (lines, status) = if loading {
            (Vec::new(), Some("Waiting for video…"))
        } else {
            (
                self.chat.lines(&range, settings.hide_deleted),
                self.chat.status(&range, &self.row),
            )
        };
        let header = row![
            icon(Icon::Chat, 19., ACCENT),
            text("Chat replay").size(17).font(BOLD),
        ]
        .spacing(9)
        .align_y(Center);
        let messages: Element<'_> = if lines.is_empty() {
            container(
                text(status.unwrap_or("No messages yet"))
                    .size(15)
                    .color(SOFT),
            )
            .center(Fill)
            .into()
        } else {
            let list = column(lines.into_iter().map(line))
                .width(Fill)
                .spacing(10)
                .padding([10, 8]);
            column![
                container(scrollable(list).anchor_bottom().width(Fill)).align_bottom(Fill),
                status.map(|s| text(s).size(14).color(WARN)),
            ]
            .spacing(6)
            .into()
        };
        let mut deleted = row![
            text("Deleted messages").size(14).color(SOFT),
            space::horizontal()
        ]
        .spacing(4)
        .align_y(Center);
        for (hide, label) in [(false, "Grey"), (true, "Hide")] {
            deleted = deleted.push(
                button(text(label).size(14))
                    .padding([6, 10])
                    .style(if settings.hide_deleted == hide {
                        selected
                    } else {
                        quiet
                    })
                    .on_press(Message::HideDeleted(hide)),
            );
        }
        let ms = settings.delay_ms;
        let label = if ms == 0 {
            "0.0 s".to_owned()
        } else {
            format!("{:+.1} s", f64::from(ms) / 1000.)
        };
        let timing = row![
            text("Chat delay").size(14).color(SOFT),
            space::horizontal(),
            button(text("−").size(17))
                .style(secondary)
                .padding([5, 10])
                .on_press_maybe((ms > -MAX_DELAY_MS).then_some(Message::ChatDelay(ms - 500))),
            button(text(label).size(14).font(BOLD).center().width(Fill))
                .width(80)
                .padding([6, 3])
                .style(quiet)
                .on_press(Message::ChatDelay(0)),
            button(text("+").size(17))
                .style(secondary)
                .padding([5, 10])
                .on_press_maybe((ms < MAX_DELAY_MS).then_some(Message::ChatDelay(ms + 500))),
        ]
        .align_y(Center)
        .spacing(4);
        let options = container(column![timing, deleted].spacing(8))
            .padding([12, 14])
            .style(|_| container::background(PANEL));
        container(column![
            container(header).padding([14, 18]),
            container(messages).padding([0, 10]).height(Fill),
            options
        ])
        .width(width)
        .height(Fill)
        .style(|_| container::background(BASE).color(INK))
        .into()
    }
}

fn line(entry: Line<'_>) -> Element<'_> {
    let author = &entry.message.author;
    let color = if entry.deleted {
        SOFT
    } else {
        author
            .color
            .as_deref()
            .filter(|s| s.is_ascii())
            .and_then(|s| s.parse::<Color>().ok())
            .filter(|c| c.a == 1. && c.relative_contrast(BASE) >= 4.5)
            .unwrap_or(LIVE)
    };
    rich_text([
        span(author.user.username.as_str()).color(color).font(BOLD),
        span(if entry.deleted { "  (deleted)  " } else { "  " })
            .size(13)
            .color(SOFT),
        span(content(entry.message)).color(if entry.deleted { SOFT } else { INK }),
    ])
    .on_link_click(iced::never)
    .width(Fill)
    .size(15)
    .into()
}

// The desktop never fetches provider assets. Use the archived emote name
// in place of the platform marker, preserving all surrounding UTF-8 text.
fn content(message: &ChatMessage) -> Cow<'_, str> {
    let text = &message.content;
    if message.emotes.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut rendered = String::new();
    let mut from = 0;
    for emote in &message.emotes {
        let Some(prefix) = text.get(from..emote.start_byte) else {
            continue;
        };
        if text.get(emote.start_byte..emote.end_byte).is_none() {
            continue;
        }
        rendered.push_str(prefix);
        rendered.push_str(&emote.name);
        from = emote.end_byte;
    }
    rendered.push_str(&text[from..]);
    Cow::Owned(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emote_labels_preserve_unicode_and_ignore_broken_byte_ranges() {
        let message: ChatMessage = serde_json::from_value(serde_json::json!({
            "id":"one","message_type":"message",
            "author":{"id":1,"username":"example","badges":[],"badges_v2":[]},
            "content":"★ [emote:1:wave] hello",
            "emotes":[
                {"id":"bad","name":"invalid","start_byte":1,"end_byte":2},
                {"id":"1","name":"wave","start_byte":4,"end_byte":18},
                {"id":"bad","name":"invalid","start_byte":22,"end_byte":100}
            ]
        }))
        .unwrap();
        assert_eq!(content(&message), "★ wave hello");
    }
}
