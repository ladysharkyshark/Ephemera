//! Recording-relative chat queries. Offsets refer to the original broadcast
//! clock, including gaps, even if the playable timeline subsequently changes.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatStatus {
    Connecting,
    Live,
    Retrying,
    Unavailable,
    StorageError,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: u64,
    pub username: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Badge {
    pub kind: String,
    pub label: Option<String>,
    pub count: Option<u64>,
    pub level: Option<u64>,
    pub selected: Option<bool>,
    pub sort_order: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    #[serde(flatten)]
    pub user: User,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub badges: Vec<Badge>,
    pub badges_v2: Vec<Badge>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Emote {
    pub id: String,
    pub name: String,
    /// Half-open UTF-8 byte range of the original marker in the message.
    pub start_byte: usize,
    pub end_byte: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub message_id: String,
    pub sender: Option<User>,
    pub content: Option<String>,
    pub emotes: Vec<Emote>,
    pub created_utc_us: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub message_type: String,
    pub author: Author,
    pub content: String,
    pub emotes: Vec<Emote>,
    pub reply_to: Option<Reply>,
    pub thread_parent_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ChatEvent {
    Message(Box<ChatMessage>),
    Delete {
        message_id: String,
        moderator: Option<User>,
        ai_moderated: Option<bool>,
    },
    Clear,
    Ban {
        user: User,
        moderator: Option<User>,
        duration_minutes: Option<u64>,
        permanent: Option<bool>,
    },
    Unban {
        user: User,
        moderator: Option<User>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEntry {
    pub sequence: i64,
    pub broadcast_us: i64,
    pub platform_utc_us: Option<i64>,
    pub received_utc_us: i64,
    /// Original broadcast offset of an explicit deletion, even outside this page.
    pub deleted_at_us: Option<i64>,
    #[serde(flatten)]
    pub event: ChatEvent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatGap {
    pub start_us: i64,
    pub end_us: Option<i64>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCursor {
    pub after_us: i64,
    pub after_sequence: i64,
    pub through_sequence: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatQuery {
    pub start_us: i64,
    pub end_us: i64,
    pub limit: Option<u16>,
    /// Include up to this many preceding events in the first page's limit.
    pub before: Option<u16>,
    pub after_us: Option<i64>,
    pub after_sequence: Option<i64>,
    pub through_sequence: Option<i64>,
}

impl ChatQuery {
    pub fn valid(&self) -> bool {
        self.start_us >= 0
            && self.start_us < self.end_us
            && (1..=500).contains(&self.limit.unwrap_or(100))
            && self.before.unwrap_or(0) < self.limit.unwrap_or(100)
            && match (self.after_us, self.after_sequence, self.through_sequence) {
                (None, None, None) => true,
                (Some(time), Some(sequence), Some(through)) => {
                    (self.start_us..self.end_us).contains(&time)
                        && (1..=through).contains(&sequence)
                }
                _ => false,
            }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ChatPage {
    pub broadcast_id: String,
    pub platform_start_utc_us: i64,
    pub revision: u64,
    pub entries: Vec<ChatEntry>,
    pub gaps: Vec<ChatGap>,
    pub next: Option<ChatCursor>,
}
