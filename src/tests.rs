//! End to end: the real backend against the local stand-in for Spotify.

use crate::auth::Token;
use crate::backend::*;
use crate::config::{Paths, Settings, write_json};
use crate::engine::{Control, Playback};
use crate::fake::{self, Shared, World};
use crate::model::Track;
use crate::store::Span;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

struct Rig {
    backend: Backend,
    rx: mpsc::UnboundedReceiver<Evt>,
    world: Shared,
    _dir: tempfile::TempDir,
}

async fn rig(token_age: i64) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path());
    paths.create().unwrap();
    let (base, world) = fake::serve(World::demo()).await;
    let expires_at = chrono::Utc::now().timestamp() + 3600 - token_age;
    write_json(&paths.token(), &Token { access: "demo".into(), refresh: "r".into(), expires_at }).unwrap();
    let settings = Settings { client_id: "0".repeat(32), ..Default::default() };
    let (tx, rx) = mpsc::unbounded_channel();
    let ends = Endpoints { api: format!("{base}/v1"), accounts: base, silent: true, browser: fake::browser };
    let emit: Emit = Arc::new(move |e| drop(tx.send(e)));
    let backend = Backend::start(paths, settings, ends, emit).unwrap();
    Rig { backend, rx, world, _dir: dir }
}

impl Rig {
    async fn until<T>(&mut self, mut f: impl FnMut(Evt) -> Option<T>) -> T {
        let wait = async {
            loop {
                if let Some(t) = f(self.rx.recv().await.expect("backend alive")) {
                    return t;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), wait).await.expect("event in time")
    }

    async fn list(&mut self, source: Source) -> (String, Vec<Arc<Track>>) {
        self.backend.send(Cmd::Open(source));
        let mut all = Vec::new();
        self.until(|e| match e {
            Evt::Tracks { first, done, snapshot, tracks, .. } => {
                if first {
                    all.clear();
                }
                all.extend(tracks);
                done.then(|| (snapshot, std::mem::take(&mut all)))
            }
            Evt::LoadFailed(e) => panic!("{e}"),
            _ => None,
        })
        .await
    }

    async fn shown(&mut self, id: &str) -> Shown {
        let (snapshot, tracks) = self.list(Source::Playlist(id.into())).await;
        Shown { id: id.into(), name: id.into(), snapshot, tracks }
    }

    async fn notice(&mut self) -> (Tone, String) {
        self.until(|e| if let Evt::Notice(t, s) = e { Some((t, s)) } else { None }).await
    }

    async fn changed(&mut self) {
        self.until(|e| matches!(e, Evt::Changed(_)).then_some(())).await
    }

    async fn playback(&mut self, f: impl Fn(&Playback) -> bool) -> Playback {
        self.until(|e| if let Evt::Playback(p) = e { f(&p).then_some(*p) } else { None }).await
    }

    fn items(&self, id: &str) -> Vec<(String, String)> {
        self.world.lock().unwrap().playlists.iter().find(|l| l.id == id).unwrap().items.clone()
    }
}

#[tokio::test]
async fn loads_the_library_and_renews_an_old_token() {
    let mut r = rig(7200).await;
    let me = r.until(|e| if let Evt::WebLogin(Some(n)) = e { Some(n) } else { None }).await;
    assert_eq!(me.name, "Toni");
    let lists = r.until(|e| if let Evt::Playlists(p) = e { Some(p) } else { None }).await;
    assert_eq!((lists.len(), lists[0].total), (5, 20));
    assert!(lists[0].editable_by("toni") && !lists[3].editable_by("toni"));
    assert_eq!(r.list(Source::Liked).await.1.len(), 24);
    let (_, album) = r.list(Source::Album("al01".into())).await;
    assert!(album.iter().all(|t| t.cover.is_some() && t.album.name == "Zwischen den Deichen"));
}

#[tokio::test]
async fn removes_single_occurrences_only() {
    let mut r = rig(0).await;
    let list = r.shown("p1").await;
    let before = r.items("p1");
    let rows = crate::plan::duplicates(&list.tracks);
    assert_eq!(rows, [12, 15, 18]); // repeated, remaster, repeated
    r.backend.send(Cmd::Remove { list, rows: rows.clone() });
    r.changed().await;
    let want: Vec<_> = (0..before.len()).filter(|i| !rows.contains(i)).map(|i| before[i].0.clone()).collect();
    let after: Vec<_> = r.items("p1").into_iter().map(|i| i.0).collect();
    assert_eq!(after, want);
}

#[tokio::test]
async fn sorting_keeps_dates_and_local_files() {
    let mut r = rig(0).await;
    let list = r.shown("p1").await;
    let before = r.items("p1");
    let mut target: Vec<usize> = (0..list.tracks.len()).collect();
    target.sort_by_key(|&i| list.tracks[i].name.to_lowercase());
    r.backend.send(Cmd::Reorder { list, target: target.clone() });
    r.changed().await;
    let want: Vec<_> = target.iter().map(|&i| before[i].clone()).collect();
    assert_eq!(r.items("p1"), want);
}

#[tokio::test]
async fn refuses_edits_on_a_stale_list() {
    let mut r = rig(0).await;
    let list = r.shown("p1").await;
    {
        let mut w = r.world.lock().unwrap();
        w.playlists[0].items.remove(0);
        w.playlists[0].version += 1;
    }
    let before = r.items("p1");
    r.backend.send(Cmd::Remove { list, rows: vec![0] });
    r.changed().await;
    assert!(r.notice().await.1.contains("woanders geändert"));
    assert_eq!(r.items("p1"), before);
}

#[tokio::test]
async fn adds_without_repeating_and_restores_backups() {
    let mut r = rig(0).await;
    let from = r.shown("p1").await;
    r.backend.send(Cmd::Add { id: "p2".into(), name: "K".into(), tracks: from.tracks.clone(), skip_present: true });
    // 20 rows: 1 local file cannot be added, 2 repeats are skipped.
    assert_eq!(r.notice().await.1, "17 Songs zu „K“ hinzugefügt, 2 schon vorhanden");
    r.changed().await;

    r.backend.send(Cmd::Remove { list: from, rows: vec![0, 1] });
    r.changed().await;
    r.backend.send(Cmd::Backups);
    let b = r.until(|e| if let Evt::Backups(b) = e { Some(b) } else { None }).await;
    assert_eq!((b.len(), b[0].count), (1, 20));
    r.backend.send(Cmd::Restore(b[0].id));
    let text = r
        .until(|e| match e {
            Evt::Notice(_, s) if s.contains("Stand") => Some(s),
            _ => None,
        })
        .await;
    assert!(text.ends_with("1 lokale Dateien fehlen"), "{text}");
    assert_eq!(r.world.lock().unwrap().playlists[0].items.len(), 19);
}

#[tokio::test]
async fn waits_out_throttling_but_never_adds_twice() {
    let mut r = rig(0).await;
    r.until(|e| matches!(e, Evt::Artists(_)).then_some(())).await;
    r.world.lock().unwrap().faults.push_back((429, Some(1)));
    assert_eq!(r.list(Source::Liked).await.1.len(), 24);

    let t = r.shown("p2").await.tracks[..1].to_vec();
    r.world.lock().unwrap().faults.push_back((502, None));
    r.backend.send(Cmd::Add { id: "p5".into(), name: "N".into(), tracks: t, skip_present: false });
    assert_eq!(r.notice().await.0, Tone::Bad);
    let posts = r.world.lock().unwrap().calls.iter().filter(|c| c.starts_with("POST")).count();
    assert_eq!(posts, 1);
}

#[tokio::test]
async fn long_throttling_is_reported_not_waited_for() {
    let mut r = rig(0).await;
    r.until(|e| matches!(e, Evt::Artists(_)).then_some(())).await;
    r.world.lock().unwrap().faults.push_back((429, Some(40_000)));
    r.backend.send(Cmd::Search("x".into()));
    let e = r.until(|e| if let Evt::LoadFailed(e) = e { Some(e) } else { None }).await;
    assert!(e.contains("12 Stunden"), "{e}");
}

#[tokio::test]
async fn searches_music_only() {
    let mut r = rig(0).await;
    r.until(|e| matches!(e, Evt::Artists(_)).then_some(())).await;
    r.backend.send(Cmd::Search("nebelkrähe".into()));
    let f = r.until(|e| if let Evt::Found(f) = e { Some(f) } else { None }).await;
    assert_eq!((f.tracks.len(), f.albums.len(), f.artists.len()), (10, 2, 1));
}

#[tokio::test]
async fn plays_through_the_queue_and_records_history() {
    let mut r = rig(0).await;
    let song = |n: &str, ms| {
        Arc::new(Track { uri: format!("spotify:track:{n}"), name: n.into(), duration_ms: ms, ..Default::default() })
    };
    let c = |c| Cmd::Control(c);
    r.backend
        .send(c(Control::Play { tracks: vec![song("a", 1300), song("b", 60_000), song("c", 60_000)], start: Some(0) }));
    r.playback(|p| p.playing && p.track.as_ref().unwrap().name == "a").await;
    // "a" ends by itself.
    r.playback(|p| p.playing && p.track.as_ref().unwrap().name == "b").await;
    r.backend.send(c(Control::Seek(30_000)));
    let p = r.playback(|p| p.position() >= 30_000).await;
    assert_eq!(p.upcoming.len(), 1);
    r.backend.send(c(Control::Toggle));
    r.playback(|p| !p.playing && !p.loading).await;
    r.backend.send(c(Control::Previous)); // more than 3 s in: back to the start
    r.playback(|p| p.position() == 0 && p.track.as_ref().unwrap().name == "b").await;
    r.backend.send(c(Control::Previous));
    r.playback(|p| p.playing && p.track.as_ref().unwrap().name == "a").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    r.backend.quit().await;
    r.backend.send(Cmd::Stats(Span::Week));
    let s = r.until(|e| if let Evt::Stats(s) = e { Some(s) } else { None }).await;
    assert_eq!((s.plays, s.top_songs[0].name.as_str()), (2, "a"));
}

#[tokio::test]
async fn logs_in_through_the_browser() {
    let mut r = rig(0).await;
    r.until(|e| matches!(e, Evt::Artists(_)).then_some(())).await;
    r.backend.send(Cmd::Logout);
    r.until(|e| matches!(e, Evt::WebLogin(None)).then_some(())).await;
    r.backend.send(Cmd::LoginWeb("0123456789abcdef0123456789abcdef".into()));
    let me = r.until(|e| if let Evt::WebLogin(Some(n)) = e { Some(n) } else { None }).await;
    assert_eq!(me.id, "toni");

    // Logged in, but Spotify refuses the account: the reason must reach the user.
    r.until(|e| matches!(e, Evt::Artists(_)).then_some(())).await;
    r.world.lock().unwrap().faults.push_back((403, None));
    r.backend.send(Cmd::LoginWeb("0123456789abcdef0123456789abcdef".into()));
    let why = r.until(|e| if let Evt::LoginFailed(w) = e { Some(w) } else { None }).await;
    assert!(why.contains("User Management") && why.contains("may not be registered"), "{why}");
}
