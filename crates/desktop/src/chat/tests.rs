use super::*;
use crate::clock::{Position, Target, tests::session};
use ephemera_api::chat::{ChatCursor, ChatEntry, ChatGap};
use serde_json::json;

fn page() -> ChatPage {
    let mut entries = vec![];
    for (time, name) in [
        (31, "first"),
        (32, "second"),
        (34, "clear"),
        (34, "after"),
        (49, "last"),
        (50, "missing"),
        (55, "lost"),
        (57, "back"),
        (69, "pending"),
        (71, "new window"),
    ] {
        let event = if name == "clear" {
            ChatEvent::Clear
        } else {
            serde_json::from_value(json!({
                "event":"message", "id":name, "message_type":"message",
                "author":{"id":1, "username":name, "badges":[], "badges_v2":[]},
                "content":"test", "emotes":[]
            }))
            .unwrap()
        };
        entries.push(ChatEntry {
            sequence: entries.len() as i64 + 1,
            broadcast_us: time * SECOND,
            platform_utc_us: Some(time * SECOND),
            received_utc_us: (time + 1) * SECOND,
            event,
            deleted_at_us: (name == "first").then_some(33 * SECOND),
        });
    }
    ChatPage {
        broadcast_id: "fixture".into(),
        platform_start_utc_us: 0,
        revision: 1,
        entries,
        gaps: vec![ChatGap {
            start_us: 0,
            end_us: Some(31 * SECOND),
            reason: "late_start".into(),
        }],
        next: None,
    }
}

#[test]
fn replay_uses_presented_time_for_messages_deletions_clear_and_rewind() {
    let s = session();
    let row = &s.detail.recording;
    let mut replay = Replay::default();
    replay.receive(0, 30 * SECOND, Ok(Arc::new(page())), row);
    let mut position = Position::resolve(&s, Target::Beginning).unwrap();
    assert_eq!(
        replay.status(&position.chat(&s, 0), row),
        Some("Chat capture started later.")
    );
    let lines = |p: Position, hide| {
        replay
            .lines(&p.chat(&s, 0), hide)
            .into_iter()
            .map(|line| (line.message.id.as_str(), line.deleted))
            .collect::<Vec<_>>()
    };
    assert!(lines(position, false).is_empty());
    position.sample(&s, Duration::from_secs(2));
    assert_eq!(
        lines(position, false),
        [("first", false), ("second", false)]
    );
    assert!(replay.status(&position.chat(&s, 0), row).is_none());
    position.sample(&s, Duration::from_secs(3));
    assert_eq!(lines(position, false), [("first", true), ("second", false)]);
    assert_eq!(lines(position, true), [("second", false)]);
    // The clear and a new message have the same timestamp. Sequence matters.
    position.sample(&s, Duration::from_secs(4));
    assert_eq!(lines(position, true), [("after", false)]);
    assert_eq!(
        lines(position, false),
        [("first", true), ("second", true), ("after", false)]
    );
    position.sample(&s, Duration::from_secs(1));
    assert_eq!(lines(position, true), [("first", false)]);
}

#[test]
fn correction_cannot_move_gap_messages_onto_the_next_frame() {
    let s = session();
    let mut replay = Replay::default();
    replay.receive(0, 30 * SECOND, Ok(Arc::new(page())), &s.detail.recording);
    let mut p = Position::resolve(&s, Target::Playback(19 * SECOND)).unwrap();
    let names = |p: Position, delay| {
        replay
            .lines(&p.chat(&s, delay), true)
            .into_iter()
            .map(|line| line.message.id.as_str())
            .collect::<Vec<_>>()
    };
    // Advancing the chat must not look across the missing seven seconds.
    assert_eq!(names(p, -10 * SECOND), ["last"]);
    p.sample(&s, Duration::from_secs(20));
    assert_eq!(p.broadcast_us, 57 * SECOND);
    assert_eq!(names(p, 0), ["back"]);
    assert!(names(p, 2 * SECOND).is_empty());
    p.sample(&s, Duration::from_secs(22));
    assert_eq!(names(p, 2 * SECOND), ["back"]);
    let jump = Position::resolve(&s, Target::Playback(32 * SECOND)).unwrap();
    assert_eq!(names(jump, 0), ["new window"]);
    assert!(names(jump, 2 * SECOND).is_empty());
}

#[test]
fn contiguous_periods_share_context_across_a_timestamp_reset() {
    let mut s = session();
    let first = &mut s.detail.ranges[0];
    let mut next = first.clone();
    first.broadcast_us.end = 32 * SECOND;
    first.playback_us.end = 2 * SECOND;
    next.broadcast_us.start = first.broadcast_us.end;
    next.playback_us.start = first.playback_us.end;
    s.detail.ranges.insert(1, next);
    let mut replay = Replay::default();
    replay.receive(0, 30 * SECOND, Ok(Arc::new(page())), &s.detail.recording);
    let mut p = Position::resolve(&s, Target::Playback(SECOND)).unwrap();
    // The correction can look into the next period when no video was lost.
    let before = replay.lines(&p.chat(&s, -SECOND), false);
    assert_eq!(before.len(), 2);
    p.sample(&s, Duration::from_secs(2));
    let after = replay.lines(&p.chat(&s, 0), false);
    assert_eq!(after.len(), 2);
    assert_eq!(after[0].message.id, "first");
    assert_eq!(after[1].message.id, "second");
}

#[test]
fn stale_replies_cannot_repopulate_a_seek_and_busy_pages_refresh_early() {
    let mut row = session().detail.recording;
    let mut replay = Replay::default();
    replay.reset();
    replay.receive(0, 40 * SECOND, Ok(Arc::new(page())), &row);
    assert!(replay.loaded.is_none());
    let mut fresh = page();
    fresh.revision = 2;
    fresh.next = Some(ChatCursor {
        after_us: 32 * SECOND,
        after_sequence: 2,
        through_sequence: 10,
    });
    let fresh = Arc::new(fresh);
    replay.receive(1, 30 * SECOND, Ok(fresh.clone()), &row);
    assert!(replay.loaded.is_none());
    assert!(!replay.due(30 * SECOND, &row, true));
    row.revision = 2;
    assert!(replay.due(30 * SECOND, &row, true));
    replay.receive(1, 30 * SECOND, Ok(fresh), &row);
    assert!(!replay.due(30 * SECOND, &row, true));
    assert!(!replay.due(31 * SECOND, &row, false));
    assert!(replay.due(31 * SECOND, &row, true));
    assert!(replay.due(32 * SECOND, &row, false));
    row.growing = false;
    assert!(replay.due(30 * SECOND, &row, false));
}
