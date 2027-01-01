//! Retain display fields only. Platform envelopes can include private
//! references and temporary URLs that are unnecessary for replay.

use ephemera_api::chat::{Author, Badge, ChatEvent, ChatMessage, Emote, Reply, User};
use ephemerad::recording::ObservedEvent;
use serde_json::Value;

use crate::kick::start_time;

fn time(value: &Value) -> Option<i64> {
    if let Some(text) = value.as_str() {
        return start_time(text);
    }
    let epoch = value.as_i64()?;
    // Reply metadata can use integer Unix seconds or milliseconds.
    epoch.checked_mul(if epoch >= 100_000_000_000 {
        1_000
    } else {
        1_000_000
    })
}

fn user(data: &Value) -> Option<User> {
    Some(User {
        id: data["id"].as_u64()?,
        username: data["username"].as_str()?.to_owned(),
    })
}

fn badges(list: &Value) -> Vec<Badge> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|badge| {
            Some(Badge {
                kind: badge["badge_type"]
                    .as_str()
                    .or_else(|| badge["type"].as_str())?
                    .into(),
                label: badge["name"]
                    .as_str()
                    .or_else(|| badge["text"].as_str())
                    .map(str::to_owned),
                count: badge["count"].as_u64(),
                level: badge["metadata"]["level"].as_u64(),
                selected: badge["selected"].as_bool(),
                sort_order: badge["sort_order"].as_i64(),
            })
        })
        .collect()
}

fn emotes(content: &str) -> Vec<Emote> {
    let mut result = Vec::new();
    let mut end_byte = 0;
    for part in content.split_inclusive(']') {
        end_byte += part.len();
        if let Some((_, marker)) = part
            .strip_suffix(']')
            .and_then(|s| s.rsplit_once("[emote:"))
            && let Some((id, name)) = marker.split_once(':')
            && !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && !name.is_empty()
            && !name.contains('[')
        {
            result.push(Emote {
                id: id.into(),
                name: name.into(),
                start_byte: end_byte - marker.len() - "[emote:]".len(),
                end_byte,
            });
        }
    }
    result
}

fn reply(metadata: &Value) -> Option<Reply> {
    let decoded;
    let meta = if let Some(text) = metadata.as_str() {
        decoded = serde_json::from_str::<Value>(text).ok()?;
        &decoded
    } else {
        metadata
    };
    let original = &meta["original_message"];
    let content = original["content"].as_str();
    Some(Reply {
        message_id: original["id"].as_str()?.to_owned(),
        sender: user(&meta["original_sender"]),
        content: content.map(str::to_owned),
        emotes: content.map(emotes).unwrap_or_default(),
        created_utc_us: time(&original["created_at"]),
    })
}

fn message(data: &Value) -> Option<ObservedEvent> {
    let sender = &data["sender"];
    let identity = &sender["identity"];
    let content = data["content"].as_str()?;
    Some(ObservedEvent {
        platform_utc_us: Some(time(&data["created_at"])?),
        event: ChatEvent::Message(Box::new(ChatMessage {
            id: data["id"].as_str().filter(|id| !id.is_empty())?.to_owned(),
            message_type: data["type"].as_str().unwrap_or("message").into(),
            author: Author {
                user: user(sender)?,
                slug: sender["slug"].as_str().map(str::to_owned),
                color: identity["color"].as_str().map(str::to_owned),
                badges: badges(&identity["badges"]),
                badges_v2: badges(&identity["badges_v2"]),
            },
            content: content.into(),
            emotes: emotes(content),
            reply_to: reply(&data["metadata"]),
            thread_parent_id: data["thread_parent_id"].as_str().map(str::to_owned),
        })),
    })
}

pub(super) fn history(data: &Value, channel_id: u64) -> Vec<ObservedEvent> {
    // The newest message comes first. Keep platform order within a
    // one-second timestamp when assigning the local sequence.
    data["data"]["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .filter(|row| row["chat_id"] == channel_id)
        .filter_map(message)
        .collect()
}

pub(super) fn publication(envelope: &Value, room: u64) -> Option<ObservedEvent> {
    let decoded;
    let data = if let Some(text) = envelope["data"].as_str() {
        decoded = serde_json::from_str::<Value>(text).ok()?;
        &decoded
    } else {
        &envelope["data"]
    };
    if data.get("chatroom_id").is_some_and(|id| id != room) {
        return None;
    }
    let event = match envelope["event"].as_str()? {
        r"App\Events\ChatMessageEvent" => return message(data),
        r"App\Events\MessageDeletedEvent" => ChatEvent::Delete {
            message_id: data["message"]["id"]
                .as_str()
                .filter(|id| !id.is_empty())?
                .to_owned(),
            moderator: user(&data["moderator"]).or_else(|| user(&data["deleted_by"])),
            ai_moderated: data["aiModerated"].as_bool(),
        },
        r"App\Events\ChatroomClearEvent" => ChatEvent::Clear,
        r"App\Events\UserBannedEvent" => ChatEvent::Ban {
            user: user(&data["user"])?,
            moderator: user(&data["banned_by"]),
            duration_minutes: data["duration"].as_u64(),
            permanent: data["permanent"].as_bool(),
        },
        r"App\Events\UserUnbannedEvent" => ChatEvent::Unban {
            user: user(&data["user"])?,
            moderator: user(&data["unbanned_by"]),
        },
        _ => return None,
    };
    // A nested message timestamp identifies the original, never its deletion.
    Some(ObservedEvent {
        platform_utc_us: time(&data["deleted_at"]).or_else(|| time(&data["created_at"])),
        event,
    })
}
