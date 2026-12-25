//! End to end: the real backend against the local stand-in for Spotify.

use crate::auth::Token;
use crate::backend::*;
use crate::config::{Paths, Settings, write_json};
use crate::engine::{Control, Playback};
use crate::fake::{self, Shared, World};
use crate::model::Track;
use crate::stats::Span;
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
    rig_in(tempfile::tempdir().unwrap(), token_age, Vec::new()).await
}

async fn rig_in(dir: tempfile::TempDir, token_age: i64, music: Vec<std::path::PathBuf>) -> Rig {
    let paths = Paths::under(dir.path());
    paths.create().unwrap();
    let (base, world) = fake::serve(World::demo()).await;
    let expires_at = chrono::Utc::now().timestamp() + 3600 - token_age;
    write_json(&paths.token(), &Token { access: "demo".into(), refresh: "r".into(), expires_at }).unwrap();
    let settings = Settings { client_id: "0".repeat(32), music, ..Default::default() };
    let (tx, rx) = mpsc::unbounded_channel();
    let ends =
        Endpoints { api: format!("{base}/v1"), accounts: base, soloist: None, silent: true, browser: fake::browser };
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
        self.backend.send(Cmd::Open { source, fresh: false });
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
        self.until(|e| matches!(e, Evt::Changed(Source::Playlist(_))).then_some(())).await
    }

    async fn playback(&mut self, f: impl Fn(&Playback) -> bool) -> Playback {
        self.until(|e| if let Evt::Playback(p) = e { f(&p).then_some(*p) } else { None }).await
    }

    async fn library(&mut self) {
        self.until(|e| matches!(e, Evt::LibraryAt(_)).then_some(())).await
    }

    /// Requests since the last call.
    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.world.lock().unwrap().calls)
    }

    async fn find(&mut self, q: &str) -> Vec<String> {
        self.backend.send(Cmd::Find(q.into()));
        let hits = self.until(|e| if let Evt::Local { tracks, .. } = e { Some(tracks) } else { None }).await;
        hits.iter().map(|t| t.name.clone()).collect()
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
    r.until(|e| matches!(e, Evt::LibraryAt(_)).then_some(())).await;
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
    r.until(|e| matches!(e, Evt::LibraryAt(_)).then_some(())).await;
    r.world.lock().unwrap().faults.push_back((429, Some(40_000)));
    r.backend.send(Cmd::Search("x".into()));
    let e = r.until(|e| if let Evt::LoadFailed(e) = e { Some(e) } else { None }).await;
    assert!(e.contains("12 Stunden"), "{e}");
}

#[tokio::test]
async fn searches_music_only() {
    let mut r = rig(0).await;
    r.until(|e| matches!(e, Evt::LibraryAt(_)).then_some(())).await;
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
    r.until(|e| matches!(e, Evt::LibraryAt(_)).then_some(())).await;
    r.backend.send(Cmd::Logout);
    r.until(|e| matches!(e, Evt::WebLogin(None)).then_some(())).await;
    r.backend.send(Cmd::LoginWeb { client_id: "0123456789abcdef0123456789abcdef".into(), recent: false });
    let me = r.until(|e| if let Evt::WebLogin(Some(n)) = e { Some(n) } else { None }).await;
    assert_eq!(me.id, "toni");

    // Logged in, but Spotify refuses the account: the reason must reach the user.
    r.until(|e| matches!(e, Evt::LibraryAt(_)).then_some(())).await;
    r.world.lock().unwrap().faults.push_back((403, None));
    r.backend.send(Cmd::LoginWeb { client_id: "0123456789abcdef0123456789abcdef".into(), recent: false });
    let why = r.until(|e| if let Evt::LoginFailed(w) = e { Some(w) } else { None }).await;
    assert!(why.contains("User Management") && why.contains("may not be registered"), "{why}");
}

#[tokio::test]
async fn a_second_start_asks_spotify_nothing() {
    let mut r = rig(0).await;
    r.library().await;
    r.list(Source::Playlist("p1".into())).await;
    r.list(Source::Album("al01".into())).await;
    assert!(!r.calls().is_empty());

    let mut r = rig_in(r._dir, 0, Vec::new()).await;
    let lists = r.until(|e| if let Evt::Playlists(p) = e { Some(p) } else { None }).await;
    assert_eq!(lists.len(), 5);
    r.library().await;
    assert_eq!(r.list(Source::Liked).await.1.len(), 24);
    assert_eq!(r.list(Source::Playlist("p1".into())).await.1.len(), 20);
    assert_eq!(r.list(Source::Album("al01".into())).await.1.len(), 5);
    assert_eq!(r.calls(), Vec::<String>::new());

    // Somebody changes the playlist elsewhere; asking again brings the news.
    {
        let mut w = r.world.lock().unwrap();
        w.playlists[0].items.remove(0);
        w.playlists[0].version += 1;
    }
    r.backend.send(Cmd::Library { fresh: true });
    r.library().await; // the stored copy
    r.library().await; // the new one
    assert_eq!(r.list(Source::Playlist("p1".into())).await.1.len(), 19);
    let calls = r.calls();
    // Unchanged liked songs cost a single request.
    assert_eq!(calls.iter().filter(|c| c.contains("/me/tracks")).count(), 1, "{calls:?}");
}

#[tokio::test]
async fn typing_and_hearts_stay_on_this_computer() {
    let mut r = rig(0).await;
    r.library().await;
    r.shown("p2").await;
    r.calls();
    // Titles and albums count.
    assert_eq!(r.find("KALTES").await, ["Kaltes Licht", "Treibeis", "Seenebel"]);
    assert_eq!(r.find("nebelkrähe treib").await, ["Treibeis"]);
    assert!(r.find("   ").await.is_empty());
    let (_, liked) = r.list(Source::Liked).await;
    r.backend.send(Cmd::Control(Control::Play { tracks: liked.clone(), start: Some(0) }));
    r.playback(|p| p.playing).await;
    assert_eq!(r.calls(), Vec::<String>::new());

    // Taking a heart away is one request; the list follows without reading it again.
    r.backend.send(Cmd::Save { tracks: vec![liked[0].clone()], saved: false });
    let left = r.until(|e| if let Evt::Liked(l) = e { Some(l) } else { None }).await;
    assert!(left.len() == 23 && !left.contains(&liked[0].uri));
    r.backend.send(Cmd::Save { tracks: vec![liked[0].clone()], saved: true });
    r.until(|e| if let Evt::Liked(l) = e { Some(l) } else { None }).await;
    assert_eq!(r.list(Source::Liked).await.1[0].uri, liked[0].uri);
    assert_eq!(r.calls(), ["DELETE /me/library", "PUT /me/library"]);
}

fn some_music(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let music = dir.join("music");
    fake::make_song(&music, 2, "Zwei", "Wir", "Probe", 1.2).unwrap();
    fake::make_song(&music, 1, "Eins", "Wir", "Probe", 1.2).unwrap();
    vec![music]
}

#[tokio::test]
async fn own_files_and_spotify_share_the_queue() {
    let dir = tempfile::tempdir().unwrap();
    let music = some_music(dir.path());
    let mut r = rig_in(dir, 0, music).await;
    r.until(|e| matches!(e, Evt::Changed(Source::Files)).then_some(())).await;
    r.library().await;
    let (_, files) = r.list(Source::Files).await;
    assert_eq!(files.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["Eins", "Zwei"]);
    assert_eq!(r.find("probe eins").await, ["Eins"]);
    r.calls();

    let stream =
        Arc::new(Track { uri: "spotify:track:x".into(), name: "x".into(), duration_ms: 1200, ..Default::default() });
    let tracks = vec![files[0].clone(), stream.clone(), files[1].clone()];
    r.backend.send(Cmd::Control(Control::Play { tracks, start: Some(0) }));
    for name in ["Eins", "x", "Zwei"] {
        r.playback(|p| p.playing && p.track.as_ref().unwrap().name == name).await;
    }
    r.playback(|p| !p.playing && !p.loading).await;
    assert_eq!(r.calls(), Vec::<String>::new());

    r.backend.send(Cmd::Stats(Span::Week));
    let s = r.until(|e| if let Evt::Stats(s) = e { Some(s) } else { None }).await;
    assert_eq!((s.plays, s.songs), (3, 3));

    // Files stay out of Spotify's lists.
    r.backend.send(Cmd::Add { id: "p5".into(), name: "N".into(), tracks: files.clone(), skip_present: false });
    assert!(r.notice().await.1.contains("Eigene Dateien"));
    r.backend.send(Cmd::Save { tracks: files, saved: true });
    assert!(r.notice().await.1.contains("keine eigenen Dateien"));
    assert!(!r.calls().iter().any(|c| c.starts_with("POST") || c.starts_with("PUT")));
}

#[tokio::test]
async fn counts_other_devices_only_when_asked() {
    let mut r = rig(0).await;
    r.library().await;
    assert!(!r.calls().iter().any(|c| c.contains("recently")));
    r.backend.send(Cmd::LoginWeb { client_id: "0123456789abcdef0123456789abcdef".into(), recent: true });
    r.until(|e| matches!(e, Evt::HistoryChanged).then_some(())).await;
    r.backend.send(Cmd::History(String::new()));
    let h = r.until(|e| if let Evt::History { rows, .. } = e { Some(rows) } else { None }).await;
    assert!(h.len() == 3 && h.iter().all(|h| h.foreign));
}

#[tokio::test]
async fn imports_a_history_file() {
    let mut r = rig(0).await;
    let file = r._dir.path().join("StreamingHistory_music_0.json");
    let entry = r#"{"endTime":"2025-05-01 12:00","artistName":"X","trackName":"T","msPlayed":61000}"#;
    std::fs::write(&file, format!("[{entry}]")).unwrap();
    for text in ["1 Einträge übernommen", "0 Einträge übernommen, 1 waren schon bekannt"] {
        r.backend.send(Cmd::Import(vec![file.clone()]));
        assert_eq!(r.notice().await.1, text);
    }
    r.backend.send(Cmd::Stats(Span::In(2025)));
    let s = r.until(|e| if let Evt::Stats(s) = e { Some(s) } else { None }).await;
    assert_eq!((s.plays, s.top_songs[0].name.as_str()), (1, "T"));
}

// ---- with a process and a WebSocket in place of the clock ----------------------------------------

mod player {
    use super::*;
    use crate::fake_soloist::{self, archive};
    use crate::soloist::Step;

    async fn bare(built: &str, exit: Option<i32>) -> (Rig, fake_soloist::Shared) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        paths.create().unwrap();
        let (base, world) = fake::serve(World::demo()).await;
        let (url, _, deck) = fake_soloist::serve(|port| archive(port, built, exit)).await;
        for (n, ms) in [("a", 1500), ("b", 60_000), ("c", 60_000)] {
            deck.lock().unwrap().songs.insert(format!("spotify:track:{n}"), ms);
        }
        let ends = Endpoints {
            api: format!("{base}/v1"),
            accounts: base,
            soloist: Some(url),
            silent: false,
            browser: fake::browser,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let emit: Emit = Arc::new(move |e| drop(tx.send(e)));
        let backend = Backend::start(paths, Settings::default(), ends, emit).unwrap();
        (Rig { backend, rx, world, _dir: dir }, deck)
    }

    fn days_ago(n: i64) -> String {
        (chrono::Local::now().date_naive() - chrono::Duration::days(n)).to_string()
    }

    impl Rig {
        async fn step(&mut self, f: impl Fn(&Step) -> bool) -> Step {
            self.until(|e| if let Evt::Player(s) = e { f(&s).then_some(s) } else { None }).await
        }
        fn control(&self, c: Control) {
            self.backend.send(Cmd::Control(c));
        }
        async fn plays(&mut self, name: &str) -> Playback {
            self.playback(|p| p.playing && p.track.as_ref().is_some_and(|t| t.name == name)).await
        }
    }

    async fn ready() -> (Rig, fake_soloist::Shared) {
        let (mut r, deck) = bare(&days_ago(5), None).await;
        deck.lock().unwrap().logged_in = true;
        r.step(|s| *s == Step::Missing).await;
        r.backend.send(Cmd::InstallSoloist { trust: false });
        r.step(|s| *s == Step::NeedsKey).await;
        r.control(Control::Key(" secret-key \n".into()));
        assert_eq!(r.step(|s| matches!(s, Step::Ready { .. })).await, Step::Ready { days_left: Some(85) });
        (r, deck)
    }

    fn song(n: &str, ms: u32) -> Arc<Track> {
        Arc::new(Track { uri: format!("spotify:track:{n}"), name: n.into(), duration_ms: ms, ..Default::default() })
    }

    fn abc() -> Vec<Arc<Track>> {
        vec![song("a", 1500), song("b", 60_000), song("c", 60_000)]
    }

    #[tokio::test]
    async fn setup_leads_from_nothing_to_a_paired_player() {
        let (mut r, deck) = bare(&days_ago(85), None).await;
        r.step(|s| *s == Step::Missing).await;
        r.backend.send(Cmd::InstallSoloist { trust: false });
        r.step(|s| *s == Step::NeedsKey).await;
        r.control(Control::Key("secret-key".into()));
        r.step(|s| *s == Step::Pairing).await;
        // The key reached Soloist, but none of Groove's own files.
        let data = r._dir.path().join("data/soloist-data/api_key");
        assert_eq!(std::fs::read_to_string(data).unwrap().trim(), "secret-key");
        let own = std::fs::read_to_string(r._dir.path().join("config/player.json")).unwrap();
        assert!(!own.contains("secret"), "{own}");

        deck.lock().unwrap().logged_in = true;
        assert_eq!(r.step(|s| matches!(s, Step::Ready { .. })).await, Step::Ready { days_left: Some(5) });
        r.backend.quit().await;
        assert!(!r._dir.path().join("data/soloist-data/ws.port").exists(), "Soloist still runs");
    }

    #[tokio::test]
    async fn songs_follow_each_other_without_recommendations() {
        let (mut r, deck) = ready().await;
        r.control(Control::Play { tracks: abc(), start: Some(0) });
        r.plays("a").await;
        r.plays("b").await;
        // The same song twice in a row, and starting in the middle.
        r.control(Control::Play { tracks: vec![song("a", 1500), song("a", 1500)], start: Some(0) });
        r.plays("a").await;
        r.playback(|p| p.upcoming.is_empty() && p.playing).await;
        r.playback(|p| !p.playing && !p.loading).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let heard = deck.lock().unwrap().heard.concat().replace("spotify:track:", "");
        assert_eq!(heard, "abaa");
    }

    #[tokio::test]
    async fn pause_seek_and_history() {
        let (mut r, deck) = ready().await;
        r.control(Control::Play { tracks: abc(), start: Some(1) });
        r.plays("b").await;
        r.control(Control::Seek(40_000));
        r.playback(|p| p.playing && p.position() >= 40_000).await;
        r.control(Control::Toggle);
        let p = r.playback(|p| !p.playing && !p.loading).await;
        assert!((40_000..42_000).contains(&p.position()));
        r.control(Control::Toggle);
        r.plays("b").await;
        r.control(Control::Volume(0.33));
        r.control(Control::Next);
        r.plays("c").await;
        assert!(deck.lock().unwrap().commands.iter().filter(|c| *c == "set_volume").count() >= 2);
    }

    #[tokio::test]
    async fn lets_go_when_another_app_takes_over() {
        let (mut r, deck) = ready().await;
        r.control(Control::Play { tracks: abc(), start: Some(1) });
        r.plays("b").await;
        let other = serde_json::json!({"type": "track_changed", "item": {"uri": "spotify:track:other"}});
        deck.lock().unwrap().inject.push(other);
        r.playback(|p| !p.playing).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(deck.lock().unwrap().heard.len(), 1, "Groove must not fight for the player");
        r.control(Control::Toggle);
        r.plays("b").await;
    }

    #[tokio::test]
    async fn skips_what_soloist_refuses() {
        let (mut r, _deck) = ready().await;
        r.control(Control::Play { tracks: vec![song("unknown", 9000), song("b", 60_000)], start: Some(0) });
        assert!(r.until(|e| if let Evt::Notice(Tone::Bad, t) = e { Some(t) } else { None }).await.contains("unknown"));
        r.plays("b").await;
    }

    #[tokio::test]
    async fn restarts_after_a_crash() {
        let (mut r, deck) = ready().await;
        r.control(Control::Play { tracks: abc(), start: Some(1) });
        r.plays("b").await;
        deck.lock().unwrap().hang_up = true;
        r.step(|s| matches!(s, Step::Failed(_))).await;
        r.step(|s| matches!(s, Step::Ready { .. })).await;
        r.control(Control::Toggle);
        r.plays("b").await;
    }

    #[tokio::test]
    async fn expired_and_broken_versions_are_told_apart() {
        for (code, expired) in [(10, true), (1, false)] {
            let (mut r, _deck) = bare(&days_ago(91), Some(code)).await;
            r.backend.send(Cmd::InstallSoloist { trust: false });
            r.step(|s| *s == Step::NeedsKey).await;
            r.control(Control::Key("k".into()));
            let s = r.step(|s| matches!(s, Step::Expired | Step::Failed(_))).await;
            assert_eq!(s == Step::Expired, expired, "{s:?}");
            if let Step::Failed(why) = s {
                assert!(why.contains("no way"), "{why}");
            }
        }
    }

    #[tokio::test]
    async fn an_update_replaces_the_old_version_and_keeps_playing() {
        let (mut r, _deck) = ready().await;
        r.control(Control::Play { tracks: abc(), start: Some(1) });
        r.plays("b").await;
        r.backend.send(Cmd::InstallSoloist { trust: false });
        r.step(|s| *s == Step::Starting).await;
        r.step(|s| matches!(s, Step::Ready { .. })).await;
        r.plays("b").await;
        let versions = std::fs::read_dir(r._dir.path().join("data/soloist-app")).unwrap().count();
        assert_eq!(versions, 1);
    }

    #[tokio::test]
    async fn own_files_need_neither_login_nor_soloist() {
        let (mut r, _deck) = bare(&days_ago(1), None).await;
        r.step(|s| *s == Step::Missing).await;
        let music = some_music(r._dir.path());
        r.backend.send(Cmd::Settings(Settings { music, ..Default::default() }));
        r.until(|e| matches!(e, Evt::Changed(Source::Files)).then_some(())).await;
        let (_, files) = r.list(Source::Files).await;
        assert_eq!(files.len(), 2);
        assert!(r.calls().is_empty());
        r.backend.quit().await;
    }

    /// The real file player needs a sound card, which the test machine may lack. Either way,
    /// Soloist has to fall silent when a file takes over, and has to be heard again afterwards.
    #[tokio::test]
    async fn files_take_over_from_soloist_and_give_back() {
        let (mut r, deck) = ready().await;
        let dir = r._dir.path().join("m");
        let path = fake::make_song(&dir, 1, "Datei", "Wir", "Probe", 30.0).unwrap();
        let uri = url::Url::from_file_path(path).unwrap().to_string();
        let file = Arc::new(Track {
            uri,
            name: "Datei".into(),
            duration_ms: 30_000,
            kind: crate::model::Kind::File,
            ..Default::default()
        });
        r.control(Control::Play { tracks: vec![song("b", 60_000), file, song("c", 60_000)], start: Some(0) });
        r.plays("b").await;
        r.control(Control::Next);
        r.playback(|p| p.track.as_ref().is_some_and(|t| t.name == "Datei")).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(deck.lock().unwrap().commands.iter().filter(|c| *c == "pause").count(), 1);
        r.control(Control::Play { tracks: abc(), start: Some(2) });
        r.plays("c").await;
    }
}
