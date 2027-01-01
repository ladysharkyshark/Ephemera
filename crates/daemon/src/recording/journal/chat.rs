use std::path::Path;

use ephemera_api::chat::{ChatCursor, ChatEntry, ChatEvent, ChatGap, ChatPage, ChatQuery};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::{BroadcastId, Journal, Result, VERSION, connect, journal_version, reader};

pub struct ObservedEvent {
    pub platform_utc_us: Option<i64>,
    pub event: ChatEvent,
}

pub enum ChatUpdate {
    Connected(i64),
    Batch {
        received_utc_us: i64,
        from_history: bool,
        events: Vec<ObservedEvent>,
    },
    Disconnected,
    Stopped(i64),
}

/// A separate connection lets chat progress while the media worker is
/// downloading or reconciling files. Only hold a write lock during a batch.
pub struct ChatWriter {
    db: Connection,
    origin: i64,
}

fn begin_gap(db: &Connection, reason: &str) -> Result<()> {
    db.execute(
        "INSERT INTO chat_gaps (start_us, reason)
         SELECT coalesce(chat_contact_us, 0),
                CASE WHEN chat_contact_us IS NULL THEN 'late_start' ELSE ?1 END
         FROM recording WHERE NOT EXISTS (SELECT 1 FROM chat_gaps WHERE end_us IS NULL)",
        [reason],
    )?;
    Ok(())
}

impl ChatWriter {
    pub fn open(directory: &Path, expected: &BroadcastId) -> Result<Self> {
        let db = connect(directory, false)?;
        if db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))? != VERSION {
            return Err("chat requires the current recording journal version".into());
        }
        let origin = Journal::read_recording(&db, expected)?.platform_start_utc_us;
        begin_gap(&db, "restart")?;
        Ok(Self { db, origin })
    }

    pub fn apply(&mut self, batch: Vec<ChatUpdate>) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut insert = tx.prepare(
            "INSERT INTO chat_events
                (broadcast_us, platform_utc_us, received_utc_us, payload)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(message_id) DO NOTHING
             ON CONFLICT(deleted_id) DO NOTHING",
        )?;
        let mut contact = tx.prepare(
            "UPDATE recording SET chat_contact_us = max(coalesce(chat_contact_us, 0), ?1)",
        )?;
        let mut earliest = None;
        for update in batch {
            let received = match update {
                ChatUpdate::Disconnected => {
                    begin_gap(&tx, "disconnect")?;
                    continue;
                }
                ChatUpdate::Connected(time) | ChatUpdate::Stopped(time) => {
                    let end = time.saturating_sub(self.origin).max(0);
                    tx.execute(
                        "DELETE FROM chat_gaps WHERE end_us IS NULL AND start_us >= ?1",
                        [end],
                    )?;
                    tx.execute(
                        "UPDATE chat_gaps SET end_us = ?1 WHERE end_us IS NULL",
                        [end],
                    )?;
                    time
                }
                ChatUpdate::Batch {
                    received_utc_us,
                    from_history,
                    events,
                } => {
                    for ObservedEvent {
                        platform_utc_us,
                        event,
                    } in events
                    {
                        let utc = platform_utc_us.unwrap_or(received_utc_us);
                        // Channel history can span several different broadcasts.
                        if utc < self.origin {
                            continue;
                        }
                        let offset = utc.checked_sub(self.origin).ok_or("invalid chat offset")?;
                        let added = insert.execute(params![
                            offset,
                            platform_utc_us,
                            received_utc_us,
                            serde_json::to_string(&event)?
                        ])?;
                        if added > 0 && matches!(event, ChatEvent::Message(_)) {
                            earliest = Some(earliest.unwrap_or(utc).min(utc));
                        }
                    }
                    // The history server can respond after the live socket died.
                    if from_history {
                        continue;
                    }
                    received_utc_us
                }
            };
            contact.execute([received.saturating_sub(self.origin)])?;
        }
        drop(contact);
        drop(insert);
        if let Some(utc) = earliest {
            Journal::observe_chat_on(&tx, utc)?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Time and insertion order give a total order even for one-second platform
/// timestamps. Freeze the maximum sequence across pages so late backfill or
/// deletions cannot change the result half way through a seek.
const HISTORY: &str = "SELECT e.sequence, e.broadcast_us, e.platform_utc_us, e.received_utc_us,
            e.payload, d.broadcast_us
     FROM chat_events e
     LEFT JOIN chat_events d ON d.deleted_id = e.message_id AND d.sequence <= ?4
     WHERE (e.broadcast_us, e.sequence) > (?1, ?2)
       AND e.broadcast_us < ?3 AND e.sequence <= ?4
     ORDER BY e.broadcast_us, e.sequence LIMIT ?5";

// Find the exclusive lower key with a bounded backwards walk on chat_time.
// Use both columns so tied platform timestamps keep their original order.
const BEFORE: &str = "SELECT broadcast_us, sequence FROM chat_events
     WHERE broadcast_us < ?1 ORDER BY broadcast_us DESC, sequence DESC LIMIT 1 OFFSET ?2";

#[test]
fn range_query_uses_time_and_deletion_indexes_without_sorting() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(include_str!("../schema.sql"))?;
    db.execute_batch(include_str!("../chat.sql"))?;
    let mut explain = db.prepare(&format!("EXPLAIN QUERY PLAN {HISTORY}"))?;
    let steps = explain
        .query_map([100, 1, 200, 500, 11], |row| row.get::<_, String>(3))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .join("\n");
    assert!(steps.contains("SEARCH e USING INDEX chat_time"), "{steps}");
    assert!(steps.contains("SEARCH d USING INDEX"), "{steps}");
    assert!(!steps.contains("TEMP B-TREE"), "{steps}");
    let step: String = db.query_row(&format!("EXPLAIN QUERY PLAN {BEFORE}"), [100, 5], |row| {
        row.get(3)
    })?;
    assert!(step.contains("USING COVERING INDEX chat_time"), "{step}");
    Ok(())
}

pub fn chat_history(
    directory: &Path,
    expected: &BroadcastId,
    query: &ChatQuery,
) -> Result<ChatPage> {
    if !query.valid() {
        return Err("invalid chat query".into());
    }
    let mut db = reader(directory)?;
    let tx = db.transaction()?;
    let version = journal_version(&tx)?;
    let recording = Journal::read_recording(&tx, expected)?;
    let mut page = ChatPage {
        broadcast_id: recording.broadcast.id,
        platform_start_utc_us: recording.platform_start_utc_us,
        revision: tx
            .query_row("SELECT revision FROM recording", [], |row| {
                row.get::<_, i64>(0)
            })?
            .try_into()?,
        entries: Vec::new(),
        gaps: Vec::new(),
        next: None,
    };
    // Never upgrade an old journal or trigger source reconciliation on a GET.
    // A missing room ID also means there has never been a chat worker.
    if version < 3
        || tx.query_row(
            "SELECT chat_contact_us IS NULL AND NOT EXISTS(SELECT 1 FROM chat_gaps) FROM recording",
            [],
            |row| row.get::<_, bool>(0),
        )?
    {
        page.gaps.push(ChatGap {
            start_us: 0,
            end_us: None,
            reason: "unrecorded".into(),
        });
        return Ok(page);
    }
    let latest: i64 = tx.query_row(
        "SELECT coalesce(max(sequence), 0) FROM chat_events",
        [],
        |row| row.get(0),
    )?;
    let through = query.through_sequence.unwrap_or(latest).min(latest);
    let limit = query.limit.unwrap_or(100);
    let from = match (query.after_us, query.after_sequence, query.before) {
        (Some(time), Some(sequence), _) => (time, sequence),
        (_, _, Some(count)) if count > 0 => tx
            .query_row(BEFORE, params![query.start_us, count], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?
            .unwrap_or((0, 0)),
        _ => (query.start_us, 0),
    };
    let mut statement = tx.prepare(HISTORY)?;
    let mut rows = statement.query(params![from.0, from.1, query.end_us, through, limit + 1])?;
    while let Some(row) = rows.next()? {
        if page.entries.len() == usize::from(limit) {
            let last = page.entries.last().unwrap();
            page.next = Some(ChatCursor {
                after_us: last.broadcast_us,
                after_sequence: last.sequence,
                through_sequence: through,
            });
            break;
        }
        page.entries.push(ChatEntry {
            sequence: row.get(0)?,
            broadcast_us: row.get(1)?,
            platform_utc_us: row.get(2)?,
            received_utc_us: row.get(3)?,
            event: serde_json::from_str(row.get_ref(4)?.as_str()?)?,
            deleted_at_us: row.get(5)?,
        });
    }
    let mut statement = tx.prepare(
        "SELECT start_us, end_us, reason FROM chat_gaps
         WHERE start_us < ?2 AND (end_us IS NULL OR end_us > ?1)
         ORDER BY start_us",
    )?;
    page.gaps = statement
        .query_map([query.start_us, query.end_us], |row| {
            Ok(ChatGap {
                start_us: row.get(0)?,
                end_us: row.get(1)?,
                reason: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(page)
}
