//! Opt-in measurements on the actual Iced player. Only the hardware build
//! with a selected broadcast accepts test commands. Never inject keyboard
//! or pointer events into the host Wayland session.

use std::{
    env,
    io::{self, BufRead, Write},
    sync::{Mutex, OnceLock},
    time::Instant,
};

use gstreamer::{self as gst, glib, prelude::*};
use iced::{Task, futures::channel::mpsc};
use serde_json::{Value, json};

use crate::{App, Message, Target, clock::SECOND};

static ELEMENTS: OnceLock<Mutex<Vec<glib::WeakRef<gst::Element>>>> = OnceLock::new();

pub fn commands() -> Task<Message> {
    let Ok(id) = env::var("EPHEMERA_HARDWARE") else {
        return Task::none();
    };
    let (send, receive) = mpsc::unbounded();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            let command = match line.as_str() {
                "live" => Message::Open(id.clone(), Target::Live),
                "start" => Message::Open(id.clone(), Target::Beginning),
                "rewind" => Message::Jump(-12 * SECOND),
                "fast" => Message::Rate(1.5),
                "normal" => Message::Rate(1.),
                "retry" => Message::Retry,
                "quit" => break,
                _ => continue,
            };
            if send.unbounded_send(command).is_err() {
                return;
            }
        }
        let _ = send.unbounded_send(Message::Close);
    });
    Task::run(receive, |command| command)
}

pub fn track(element: &gst::Element) {
    let Some(elements) = ELEMENTS.get() else {
        return;
    };
    let Some(factory) = element.factory() else {
        return;
    };
    if factory.klass().contains("Decoder/Video")
        || factory.name() == "scaletempo"
        || factory.name() == "waylandsink"
        || factory.klass().contains("Sink/Audio")
    {
        elements.lock().unwrap().push(element.downgrade());
    }
}

fn sample(element: gst::Element) -> Option<Value> {
    let pad = element.static_pad("sink")?;
    pad.current_caps()?;
    let name = element.factory()?.name().to_string();
    if !element.has_property("stats") {
        return Some(json!({"name": name}));
    }
    let stats = element.property::<gst::Structure>("stats");
    let position = element.query_position::<gst::ClockTime>();
    Some(json!({
        "name": name,
        "position_us": position.map(|t| t.useconds()),
        "rendered": stats.get::<u64>("rendered").ok(),
        "dropped": stats.get::<u64>("dropped").ok(),
    }))
}

pub fn observe(
    update: fn(&mut App, Message) -> Task<Message>,
) -> impl Fn(&mut App, Message) -> Task<Message> {
    let id = env::var("EPHEMERA_HARDWARE").ok();
    let start = Instant::now();
    if id.is_some() {
        ELEMENTS.get_or_init(Mutex::default);
    }
    move |app, message| {
        let Some(id) = &id else {
            return update(app, message);
        };
        let opening = matches!(message, Message::Open(..));
        let library = matches!(message, Message::Recordings(_));
        let tick = matches!(message, Message::Tick);
        let task = update(app, message);
        if library && app.recordings.iter().any(|r| r.broadcast_id == *id) {
            let _ = writeln!(io::stdout(), "{}", json!({"ready":true}));
        }
        if let Some(w) = &mut app.watch {
            if opening {
                w.volume = 0.35;
                w.muted = env::var_os("EPHEMERA_SOUND").is_none();
            }
            if tick && let Some(m) = &w.media {
                // Release the lock before asking GStreamer anything about
                // these objects. A streaming thread may be adding an element.
                let active = {
                    let mut elements = ELEMENTS.get().unwrap().lock().unwrap();
                    elements.retain(|e| e.upgrade().is_some());
                    elements
                        .iter()
                        .filter_map(|e| e.upgrade())
                        .collect::<Vec<_>>()
                };
                let row = json!({
                    "elapsed_us": start.elapsed().as_micros(),
                    "state": format!("{:?}", m.video.state()),
                    "rate": m.video.speed(),
                    "live": m.at_edge,
                    "growing": w.row.growing,
                    "behind_us": m.position.behind(&m.session),
                    "broadcast_us": m.position.broadcast_us,
                    "chat": w.visible_lines(),
                    "size": m.video.size(),
                    "elements": active.into_iter().filter_map(sample).collect::<Vec<_>>(),
                });
                let _ = writeln!(io::stdout(), "{row}");
            } else if w.failure.is_some() {
                let _ = writeln!(
                    io::stdout(),
                    "{}",
                    json!({"failed":true, "broadcast_us":w.progress.broadcast_us})
                );
            }
        }
        task
    }
}
