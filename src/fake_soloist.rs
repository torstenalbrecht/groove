//! Stand-in for Soloist as far as its documentation describes it, including its bad habits:
//! it keeps reporting the old song for a moment and plays recommendations at the end.
//! The "program" is a shell script that publishes the port of this server.

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::routing::get;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Deck {
    pub logged_in: bool,
    /// Song lengths in ms; anything else is refused.
    pub songs: HashMap<String, u64>,
    pub commands: Vec<String>,
    pub heard: Vec<String>,
    /// Pushes this event to the client.
    pub inject: Vec<Value>,
    pub hang_up: bool,
}

pub type Shared = Arc<Mutex<Deck>>;

pub async fn serve(archive_script: impl Fn(u16) -> Vec<u8>) -> (String, u16, Shared) {
    let deck = Shared::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let archive = archive_script(port);
    let app = axum::Router::new()
        .route("/", get(|ws: WebSocketUpgrade, State(d): State<Shared>| async move { ws.on_upgrade(|s| talk(s, d)) }))
        .route("/soloist.tar.gz", get(move || async move { archive }))
        .with_state(deck.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://127.0.0.1:{port}/soloist.tar.gz"), port, deck)
}

/// A packed "soloist" that behaves according to `exit`: `None` runs, otherwise it quits at once.
pub fn archive(port: u16, built: &str, exit: Option<i32>) -> Vec<u8> {
    let start = match exit {
        Some(code) => format!("echo 'no way' >&2; exit {code}"),
        None => format!(
            "echo {port} > \"$data/ws.port\"; trap 'rm -f \"$data/ws.port\"; exit 0' TERM; while :; do sleep 0.1; done"
        ),
    };
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = --version ]; then echo 'Soloist 2.0 (built {built}T08:00:00Z)'; exit 0; fi\n\
         key=no; [ \"$1\" = setup-api-key ] && key=yes\n\
         while [ $# -gt 0 ]; do [ \"$1\" = --data-dir ] && data=$2; shift; done\n\
         if [ $key = yes ]; then read -r k; echo \"$k\" > \"$data/api_key\"; exit 0; fi\n\
         [ -f \"$data/api_key\" ] || {{ echo 'no API key' >&2; exit 1; }}\n\
         {start}\n"
    );
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    let mut head = tar::Header::new_gnu();
    head.set_size(script.len() as u64);
    head.set_mode(0o755);
    tar.append_data(&mut head, "soloist_release/soloist", script.as_bytes()).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

struct Turntable {
    uri: String,
    len: u64,
    at: u64,
    since: Option<Instant>,
}

impl Turntable {
    fn now(&self) -> u64 {
        self.at + self.since.map_or(0, |s| s.elapsed().as_millis() as u64)
    }
    fn position(&self) -> Value {
        json!({"position_ms": self.now(), "timestamp_ms": chrono::Utc::now().timestamp_millis(),
               "speed": if self.since.is_some() { 1.0 } else { 0.0 }})
    }
    fn status(&self) -> &str {
        if self.uri.is_empty() {
            "idle"
        } else if self.since.is_some() {
            "playing"
        } else {
            "paused"
        }
    }
    fn state(&self) -> Value {
        json!({"type": "playback_state", "status": self.status(), "is_active": true, "volume": 40,
               "item": self.item(), "position": self.position(), "options": {"shuffle": false, "repeat": "off"}})
    }
    fn item(&self) -> Value {
        json!({"uri": self.uri, "entity_type": "track", "decorations": {"playback": {"duration_ms": self.len}}})
    }
}

async fn talk(mut ws: WebSocket, deck: Shared) {
    let mut t = Turntable { uri: String::new(), len: 0, at: 0, since: None };
    let mut coming: Option<(Instant, String)> = None;
    let mut logged_in = deck.lock().unwrap().logged_in;
    let auth = |on: bool| json!({"type": "auth_state", "logged_in": on, "is_active": false, "device_name": "Groove"});
    let mut out = vec![auth(logged_in)];
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    loop {
        for v in std::mem::take(&mut out) {
            if ws.send(Message::Text(v.to_string().into())).await.is_err() {
                return;
            }
        }
        tokio::select! {
            m = ws.recv() => {
                let Some(Ok(Message::Text(m))) = m else { return };
                let v: Value = serde_json::from_str(&m).unwrap();
                assert_eq!(v["type"], "command");
                let c = v["command"].as_str().unwrap().to_owned();
                let mut d = deck.lock().unwrap();
                d.commands.push(c.clone());
                if !d.logged_in {
                    out.push(json!({"type": "error", "message": "command requires authentication"}));
                    continue;
                }
                match c.as_str() {
                    "get_state" => { out.push(t.state()); continue; }
                    "play" => match v["uri"].as_str() {
                        // The new song takes a moment, during which the old one is still reported.
                        Some(u) if d.songs.contains_key(u) => coming = Some((Instant::now() + Duration::from_millis(60), u.into())),
                        Some(_) => { out.push(json!({"type": "error", "message": "cannot play"})); continue; }
                        None => {
                            t.since.get_or_insert_with(Instant::now);
                            out.push(json!({"type": "playback_changed", "status": "playing"}));
                        }
                    },
                    "pause" => {
                        t.at = t.now();
                        t.since = None;
                        out.push(json!({"type": "playback_changed", "status": "paused"}));
                    }
                    "seek" => {
                        t.at = v["position_ms"].as_u64().unwrap();
                        t.since = t.since.map(|_| Instant::now());
                        out.push(json!({"type": "position_sync", "position": t.position()}));
                    }
                    _ => {}
                }
                out.push(json!({"type": "command_result", "command": c}));
            }
            _ = tick.tick() => {
                let mut d = deck.lock().unwrap();
                if d.hang_up { d.hang_up = false; return; }
                if d.logged_in != logged_in {
                    logged_in = d.logged_in;
                    out.push(auth(logged_in));
                }
                out.append(&mut d.inject);
                if t.since.is_some() && t.now() >= t.len && coming.is_none() {
                    coming = Some((Instant::now(), "spotify:track:recommended".into()));
                }
                if coming.as_ref().is_some_and(|c| Instant::now() >= c.0) {
                    let uri = coming.take().unwrap().1;
                    d.heard.push(uri.clone());
                    t = Turntable { len: d.songs.get(&uri).copied().unwrap_or(200_000), uri, at: 0, since: Some(Instant::now()) };
                    out.push(json!({"type": "track_changed", "item": t.item()}));
                    out.push(json!({"type": "playback_changed", "status": "playing"}));
                }
            }
        }
    }
}
