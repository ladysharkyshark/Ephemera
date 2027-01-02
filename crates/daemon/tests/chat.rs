use ephemera_api::chat::{Author, ChatEvent, ChatMessage, ChatQuery, User};
use ephemerad::recording::{
    BroadcastId, ChatUpdate, ChatWriter, Journal, ObservedEvent, Recording, Result, chat_history,
};
use rusqlite::Connection;
use tempfile::tempdir;

fn recording() -> Recording {
    Recording {
        broadcast: BroadcastId {
            platform: "kick".into(),
            id: "stream".into(),
        },
        platform_start_utc_us: 1_000,
        capture_start_utc_us: 1_050,
    }
}

fn message(id: &str, time: i64, text: &str) -> ObservedEvent {
    ObservedEvent {
        platform_utc_us: Some(time),
        event: ChatEvent::Message(Box::new(ChatMessage {
            id: id.into(),
            message_type: "message".into(),
            author: Author {
                user: User {
                    id: 1,
                    username: "Example".into(),
                },
                slug: None,
                color: None,
                badges: vec![],
                badges_v2: vec![],
            },
            content: text.into(),
            emotes: vec![],
            reply_to: None,
            thread_parent_id: None,
        })),
    }
}

fn deletion(id: &str) -> ObservedEvent {
    ObservedEvent {
        platform_utc_us: None,
        event: ChatEvent::Delete {
            message_id: id.into(),
            moderator: None,
            ai_moderated: Some(false),
        },
    }
}

fn batch(received_utc_us: i64, events: Vec<ObservedEvent>) -> ChatUpdate {
    ChatUpdate::Batch {
        received_utc_us,
        from_history: false,
        events,
    }
}

fn range(start_us: i64, end_us: i64) -> ChatQuery {
    ChatQuery {
        start_us,
        end_us,
        limit: None,
        before: None,
        after_us: None,
        after_sequence: None,
        through_sequence: None,
    }
}

#[test]
fn preceding_events_are_bounded_and_only_on_the_first_page() -> Result<()> {
    let dir = tempdir()?;
    let id = recording().broadcast;
    let _journal = Journal::create(dir.path(), recording())?;
    let mut writer = ChatWriter::open(dir.path(), &id)?;
    writer.apply(vec![
        ChatUpdate::Connected(1_000),
        batch(
            1_050,
            vec![
                message("a", 1_010, "first"),
                message("b", 1_010, "second"),
                message("c", 1_010, "third"),
                message("d", 1_030, "at the seek"),
                message("e", 1_030, "same time"),
                deletion("b"),
            ],
        ),
    ])?;
    let mut query = range(30, 40);
    query.before = Some(2);
    query.limit = Some(3);
    let page = chat_history(dir.path(), &id, &query)?;
    let sequences = |rows: &[ephemera_api::chat::ChatEntry]| {
        rows.iter().map(|e| e.sequence).collect::<Vec<_>>()
    };
    assert_eq!(sequences(&page.entries), [2, 3, 4]);
    assert_eq!(page.entries[0].deleted_at_us, Some(50));
    let next = page.next.unwrap();
    query.after_us = Some(next.after_us);
    query.after_sequence = Some(next.after_sequence);
    query.through_sequence = Some(next.through_sequence);
    assert_eq!(
        sequences(&chat_history(dir.path(), &id, &query)?.entries),
        [5]
    );
    let mut quiet = range(1_000_000, 2_000_000);
    quiet.before = Some(10);
    assert_eq!(chat_history(dir.path(), &id, &quiet)?.entries.len(), 6);
    quiet.limit = Some(10);
    assert!(!quiet.valid());
    Ok(())
}

#[test]
fn seek_and_restart_preserve_ties_original_text_and_out_of_order_deletions() -> Result<()> {
    let dir = tempdir()?;
    let id = recording().broadcast;
    let mut journal = Journal::create(dir.path(), recording())?;
    let mut writer = ChatWriter::open(dir.path(), &id)?;
    writer.apply(vec![
        ChatUpdate::Connected(1_060),
        batch(
            1_070,
            vec![
                message("old", 999, "previous broadcast"),
                deletion("b"),
                message("a", 1_020, "original"),
                message("b", 1_020, "deleted before backfill"),
                message("c", 1_030, "end boundary"),
            ],
        ),
    ])?;
    let mut query = range(20, 30);
    query.limit = Some(1);
    let page = chat_history(dir.path(), &id, &query)?;
    assert_eq!(page.broadcast_id, "stream");
    assert_eq!(page.platform_start_utc_us, 1_000);
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].broadcast_us, 20);
    assert_eq!(page.entries[0].platform_utc_us, Some(1_020));
    assert_eq!(page.entries[0].received_utc_us, 1_070);
    assert_eq!(page.entries[0].deleted_at_us, None);
    let cursor = page.next.unwrap();
    query.after_us = Some(cursor.after_us);
    query.after_sequence = Some(cursor.after_sequence);
    query.through_sequence = Some(cursor.through_sequence);
    writer.apply(vec![batch(
        1_080,
        vec![
            message("a", 1_025, "overwritten"),
            message("new", 1_024, "late arrival"),
            deletion("b"),
            deletion("a"),
            message("early", 1_001, "earlier history"),
        ],
    )])?;
    let second = chat_history(dir.path(), &id, &query)?;
    assert!(second.next.is_none());
    assert_eq!(second.entries.len(), 1);
    assert_eq!(second.entries[0].deleted_at_us, Some(70));
    assert!(
        matches!(&second.entries[0].event, ChatEvent::Message(m) if m.content == "deleted before backfill")
    );
    let all = chat_history(dir.path(), &id, &range(0, 100))?;
    assert_eq!(
        all.entries
            .iter()
            .map(|row| row.broadcast_us)
            .collect::<Vec<_>>(),
        [1, 20, 20, 24, 30, 70, 80]
    );
    assert_eq!(all.entries[1].deleted_at_us, Some(80));
    assert!(matches!(&all.entries[1].event, ChatEvent::Message(m) if m.content == "original"));
    assert_eq!(all.entries[5].platform_utc_us, None);
    assert!(
        matches!(&all.entries[5].event, ChatEvent::Delete { message_id, .. } if message_id == "b")
    );
    let timeline = journal.timeline()?;
    assert_eq!(timeline.earliest_chat_utc_us, Some(1_001));
    assert_eq!(all.revision, timeline.revision);
    drop(writer);
    drop(journal);
    let mut journal = Journal::open(dir.path(), &id)?;
    let mut writer = ChatWriter::open(dir.path(), &id)?;
    writer.apply(vec![
        ChatUpdate::Connected(1_120),
        batch(1_121, vec![message("a", 1_020, "duplicate")]),
    ])?;
    assert_eq!(
        chat_history(dir.path(), &id, &range(0, 100))?.entries,
        all.entries
    );
    assert_eq!(
        chat_history(dir.path(), &id, &query)?.entries,
        second.entries
    );
    assert_eq!(journal.timeline()?.revision, timeline.revision);
    Ok(())
}

#[test]
fn conservative_gaps_survive_partial_backfill_quiet_rooms_and_abrupt_exit() -> Result<()> {
    let dir = tempdir()?;
    let id = recording().broadcast;
    let _video = Journal::create(dir.path(), recording())?;
    let mut writer = ChatWriter::open(dir.path(), &id)?;
    writer.apply(vec![
        ChatUpdate::Connected(1_060),
        batch(1_070, vec![]),
        ChatUpdate::Disconnected,
        ChatUpdate::Disconnected,
    ])?;
    let query = range(0, 500);
    let gaps = chat_history(dir.path(), &id, &query)?.gaps;
    assert_eq!(gaps.len(), 2);
    assert_eq!(
        (gaps[0].start_us, gaps[0].end_us, gaps[0].reason.as_str()),
        (0, Some(60), "late_start")
    );
    assert_eq!(
        (gaps[1].start_us, gaps[1].end_us, gaps[1].reason.as_str()),
        (70, None, "disconnect")
    );
    drop(writer);
    let mut writer = ChatWriter::open(dir.path(), &id)?;
    writer.apply(vec![
        ChatUpdate::Connected(1_090),
        ChatUpdate::Batch {
            received_utc_us: 1_100,
            from_history: true,
            events: vec![message("backfilled", 1_080, "partial")],
        },
    ])?;
    let recovered = chat_history(dir.path(), &id, &range(70, 90))?;
    assert_eq!(recovered.entries[0].received_utc_us, 1_100);
    drop(writer);
    let mut writer = ChatWriter::open(dir.path(), &id)?;
    writer.apply(vec![
        ChatUpdate::Connected(1_130),
        ChatUpdate::Disconnected,
        ChatUpdate::Stopped(1_160),
    ])?;
    let gaps = chat_history(dir.path(), &id, &range(60, 160))?.gaps;
    assert_eq!(gaps.len(), 3);
    assert_eq!((gaps[0].start_us, gaps[0].end_us), (70, Some(90)));
    assert_eq!(
        (gaps[1].start_us, gaps[1].end_us, gaps[1].reason.as_str()),
        (90, Some(130), "restart")
    );
    assert_eq!((gaps[2].start_us, gaps[2].end_us), (130, Some(160)));
    assert!(
        chat_history(dir.path(), &id, &range(60, 70))?
            .gaps
            .is_empty()
    );
    Ok(())
}

#[test]
fn old_recordings_are_read_only_until_reopened_for_capture() -> Result<()> {
    let dir = tempdir()?;
    let db = Connection::open(dir.path().join("journal.sqlite3"))?;
    db.execute_batch(include_str!("../src/recording/schema.sql"))?;
    db.execute_batch(include_str!("../src/recording/sources.sql"))?;
    db.execute(
        "INSERT INTO recording (singleton, platform, broadcast_id, platform_start_utc_us,
                capture_start_utc_us, revision) VALUES(1,'kick','stream',1000,1050,11)",
        [],
    )?;
    let mut id = recording().broadcast;
    let old = chat_history(dir.path(), &id, &range(0, 100))?;
    assert!(old.entries.is_empty());
    assert_eq!(old.gaps[0].reason, "unrecorded");
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        2
    );
    let mut journal = Journal::open(dir.path(), &id)?;
    assert_eq!(journal.timeline()?.revision, 11);
    let unavailable = chat_history(dir.path(), &id, &range(0, 100))?;
    assert_eq!(unavailable.gaps, old.gaps);
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        6
    );
    let _writer = ChatWriter::open(dir.path(), &id)?;
    id.id = "different".into();
    assert!(chat_history(dir.path(), &id, &range(0, 100)).is_err());
    assert!(ChatWriter::open(dir.path(), &id).is_err());
    Ok(())
}
