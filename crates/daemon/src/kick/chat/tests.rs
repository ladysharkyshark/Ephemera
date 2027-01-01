use std::time::Duration;

use ephemera_api::chat::{ChatEvent, ChatStatus};
use ephemerad::recording::ChatUpdate;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::{Result, Service};
use crate::kick;

#[tokio::test]
#[ignore = "public Kick network test, requires an active chat"]
async fn public_chat() -> Result<()> {
    let channel = std::env::var("EPHEMERA_KICK_CHANNEL")?;
    assert!(kick::valid_slug(&channel));
    let client = kick::client()?;
    let live = kick::discover(&client, &channel, None)
        .await?
        .ok_or("offline")?;
    let room = live.chatroom_id.ok_or("no public room")?;
    let service = Service::new(client);
    let (send, mut recv) = mpsc::channel(64);
    let session = service.session(live.channel_id, room, &send, &|status| {
        assert_eq!(status, ChatStatus::Live)
    });
    let inspect = async {
        let mut messages = 0;
        let mut batches = 0;
        while let Some(update) = recv.recv().await {
            if let ChatUpdate::Batch { events, .. } = update {
                let count = events
                    .iter()
                    .filter(|row| matches!(row.event, ChatEvent::Message(_)))
                    .count();
                messages += count;
                if count > 0 {
                    batches += 1;
                }
                if batches >= 3 {
                    println!("Received {messages} public messages in {batches} batches");
                    return Ok(());
                }
            }
        }
        Err("capture stopped".into())
    };
    tokio::select! {
        result = session => result,
        result = timeout(Duration::from_secs(60), inspect) => result?,
    }
}

#[test]
fn live_and_history_preserve_replies_badges_and_utf8_emotes_only() {
    use serde_json::json;
    let meta = json!({
        "message_ref":"sensitive",
        "original_sender":{"id": 6, "username": "Previous"},
        "original_message":{
            "id":"prior", "content":"😺[emote:42:Cat]", "created_at": 1735689600
        }
    });
    let mut data = json!({
        "id":"reply", "chatroom_id":33, "created_at":"2025-01-01T01:00:01.234567+01:00",
        "content":"🌍[emote:42:Cat] hello [emote:42:Cat][emote:invalid:No] [emote:1:partial",
        "sender": {"id":7, "username":"Example", "slug":"example", "identity":{
            "color":"#ABCDEF",
            "badges":[{"type":"subscriber","text":"Subscriber", "count":3,"sort_order":5}],
            "badges_v2":[{"badge_type":"level","name":"Level 5","metadata":{"level":5},
                         "selected":true,"sort_order":2,"image_url":"sensitive"}]
        }},
        "metadata":meta,"thread_parent_id":"thread","type":"reply"
    });
    let envelope = json!({"event":r"App\Events\ChatMessageEvent","data":data.to_string()});
    assert!(super::events::publication(&envelope, 22).is_none());
    let live = super::events::publication(&envelope, 33).unwrap();
    assert_eq!(live.platform_utc_us, Some(1_735_689_601_234_567));
    assert!(
        !serde_json::to_string(&live.event)
            .unwrap()
            .contains("sensitive")
    );
    data["chat_id"] = json!(22);
    data["metadata"] = json!(meta.to_string());
    let history = json!({"data":{"messages":[data]}});
    assert!(super::events::history(&history, 33).is_empty());
    let archived = super::events::history(&history, 22);
    assert_eq!(archived[0].event, live.event);
    let ChatEvent::Message(m) = live.event else {
        panic!()
    };
    assert_eq!(m.author.user.username, "Example");
    assert_eq!(m.author.color.as_deref(), Some("#ABCDEF"));
    assert_eq!(m.author.badges[0].count, Some(3));
    assert_eq!(m.author.badges_v2[0].level, Some(5));
    assert_eq!(m.author.badges_v2[0].selected, Some(true));
    assert_eq!(m.thread_parent_id.as_deref(), Some("thread"));
    let parent = m.reply_to.unwrap();
    assert_eq!(parent.message_id, "prior");
    assert_eq!(parent.sender.unwrap().username, "Previous");
    assert_eq!(parent.emotes[0].start_byte, 4);
    assert_eq!(parent.created_utc_us, Some(1_735_689_600_000_000));
    assert_eq!(m.emotes.len(), 2);
    for emote in m.emotes {
        assert_eq!(
            &m.content[emote.start_byte..emote.end_byte],
            "[emote:42:Cat]"
        );
        assert_eq!(emote.id, "42");
        assert_eq!(emote.name, "Cat");
    }
}

#[test]
fn moderation_is_separate_from_original_creation_time() {
    use serde_json::json;
    let data = json!({
        "message":{"id":"target","created_at":"2025-01-01T00:00:00Z"},
        "aiModerated":true,
        "user":{"id":7,"username":"Example"},"duration":10,"permanent":false,
        "banned_by":{"id":9,"username":"Mod"}
    });
    let event = |name: &str| {
        super::events::publication(
            &json!({
                "event":format!(r"App\Events\{name}Event"),"data":data
            }),
            33,
        )
    };
    let deletion = event("MessageDeleted").unwrap();
    assert!(deletion.platform_utc_us.is_none());
    assert!(matches!(deletion.event, ChatEvent::Delete {
        message_id,ai_moderated:Some(true),.. } if message_id=="target"));
    assert!(matches!(
        event("ChatroomClear").unwrap().event,
        ChatEvent::Clear
    ));
    assert!(matches!(event("UserBanned").unwrap().event,ChatEvent::Ban {
        user, moderator:Some(actor), duration_minutes:Some(10), permanent:Some(false)
    } if user.id==7 && actor.id==9));
    assert!(
        matches!(event("UserUnbanned").unwrap().event,ChatEvent::Unban {user,..} if user.id==7)
    );
    assert!(event("Other").is_none());
}
