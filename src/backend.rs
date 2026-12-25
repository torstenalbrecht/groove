//! Connects the user interface with Spotify, the player and the database.
//! The interface sends [`Cmd`]s and receives [`Evt`]s; it never waits for anything.

use crate::api::{Api, LoginNeeded};
use crate::auth::{self, OAuth, Token};
use crate::config::{self, Paths, Settings};
use crate::engine::{Control, Engine, Playback};
use crate::files;
use crate::import;
use crate::model::*;
use crate::plan;
use crate::soloist::{self, InstallError, Step};
use crate::stats::{Detail, Focus, Heard, Span, Stats};
use crate::store::{Backup, Origin, Store, csv_line};
use anyhow::{Context, Result, anyhow, bail};
use eframe::egui::ColorImage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;

/// The library is read from Spotify at most this often by itself, in seconds.
const LIBRARY_AGE: i64 = 24 * 3600;
const ONLY_SPOTIFY: &str = "Eigene Dateien lassen sich nicht in Spotify-Playlists aufnehmen";

/// Stored copy of a playlist; valid as long as Spotify reports the same snapshot.
#[derive(Serialize, Deserialize)]
struct Copied {
    snapshot: String,
    tracks: Vec<Track>,
}

pub type Emit = Arc<dyn Fn(Evt) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Good,
    Bad,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Liked,
    Playlist(String),
    Album(String),
    /// Music files on this computer.
    Files,
}

/// A playlist as the interface currently shows it; edits are checked against it.
#[derive(Clone)]
pub struct Shown {
    pub id: String,
    pub name: String,
    pub snapshot: String,
    pub tracks: Vec<Arc<Track>>,
}

pub enum Cmd {
    LoginWeb {
        client_id: String,
        /// Also ask for the songs played on other devices.
        recent: bool,
    },
    /// Downloads the current Soloist; `trust` accepts one without Spotify's signature.
    InstallSoloist {
        trust: bool,
    },
    Logout,
    /// `fresh` asks Spotify even if today's copy is still there.
    Library {
        fresh: bool,
    },
    Open {
        source: Source,
        fresh: bool,
    },
    /// Looks for new and changed music files.
    Scan,
    /// Searches everything that is stored on this computer.
    Find(String),
    Artist(String),
    Search(String),
    Control(Control),
    Remove {
        list: Shown,
        rows: Vec<usize>,
    },
    Reorder {
        list: Shown,
        target: Vec<usize>,
    },
    Add {
        id: String,
        name: String,
        tracks: Vec<Arc<Track>>,
        skip_present: bool,
    },
    Create {
        name: String,
        tracks: Vec<Arc<Track>>,
    },
    Rename {
        id: String,
        name: String,
    },
    DeletePlaylist {
        id: String,
        name: String,
    },
    StopEdit,
    Save {
        tracks: Vec<Arc<Track>>,
        saved: bool,
    },
    Follow {
        artist: Artist,
        on: bool,
    },
    Stats(Span),
    Detail(Focus),
    History(String),
    /// Files, folders or the ZIP from Spotify's "Download your data".
    Import(Vec<PathBuf>),
    ClearStats,
    ExportStats,
    ExportList {
        name: String,
        tracks: Vec<Arc<Track>>,
    },
    Backups,
    Restore(i64),
    Cover(String),
    Settings(Settings),
}

pub enum Evt {
    /// `Some` when the library is reachable.
    WebLogin(Option<Named>),
    Player(Step),
    Installing(bool),
    /// The downloaded Soloist is not signed by Spotify; the reason is for the user.
    Unsigned(String),
    LoginRunning(bool),
    /// Stays visible next to the login until the next attempt.
    LoginFailed(String),
    Playlists(Vec<Playlist>),
    Albums(Vec<Album>),
    Artists(Vec<Artist>),
    /// One page; `first` starts the list anew.
    Tracks {
        source: Source,
        first: bool,
        done: bool,
        snapshot: String,
        tracks: Vec<Arc<Track>>,
    },
    AlbumInfo(Album),
    ArtistInfo(Artist, Vec<Album>),
    LoadFailed(String),
    Found(Box<SearchResult>),
    /// A playlist or the liked songs were changed (or turned out to be stale).
    Changed(Source),
    Edit(Option<(String, usize, usize)>),
    /// URIs of all liked songs.
    Liked(Arc<HashSet<String>>),
    /// When the library was last read from Spotify (Unix seconds).
    LibraryAt(i64),
    /// Hits from this computer.
    Local {
        query: String,
        tracks: Vec<Arc<Track>>,
    },
    /// Progress of reading music files: done, total.
    Scanning(Option<(usize, usize)>),
    Playback(Box<Playback>),
    Stats(Box<Stats>),
    Detail(Option<Box<Detail>>),
    History {
        search: String,
        rows: Vec<Heard>,
    },
    Importing(bool),
    /// The listening history grew by itself.
    HistoryChanged,
    Backups(Vec<Backup>),
    Cover(String, Option<ColorImage>),
    Notice(Tone, String),
}

/// Where Spotify lives; the demo and the tests point this at a local stand-in.
#[derive(Clone)]
pub struct Endpoints {
    pub api: String,
    pub accounts: String,
    /// Download address of Soloist for this computer.
    pub soloist: Option<String>,
    pub silent: bool,
    /// Shows a login page to the user.
    pub browser: fn(&str) -> Result<()>,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            api: "https://api.spotify.com/v1".into(),
            accounts: "https://accounts.spotify.com".into(),
            soloist: soloist::download_url().map(str::to_owned),
            silent: false,
            browser: open_browser,
        }
    }
}

pub struct Backend {
    tx: mpsc::UnboundedSender<Cmd>,
    engine: mpsc::UnboundedSender<Control>,
}

struct Shared {
    paths: Paths,
    settings: RwLock<Settings>,
    http: reqwest::Client,
    ends: Endpoints,
    api: RwLock<Option<Arc<Api>>>,
    store: Arc<Store>,
    emit: Emit,
    engine: mpsc::UnboundedSender<Control>,
    /// Playlist edits run strictly one after the other.
    editing: Mutex<()>,
    stop_edit: AtomicBool,
    /// Only the newest page request may still deliver.
    page: AtomicU64,
    covers: Semaphore,
    scanning: Mutex<()>,
    /// Guards the stored copy of the liked songs.
    liking: Mutex<()>,
    /// Every song known on this computer, for the local search. Rebuilt after changes.
    index: RwLock<Option<Arc<Vec<Arc<Track>>>>>,
}

impl Backend {
    /// Must be called inside a Tokio runtime.
    pub fn start(paths: Paths, settings: Settings, ends: Endpoints, emit: Emit) -> Result<Self> {
        let store = Arc::new(Store::open(&paths.database())?);
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("Groove/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let engine = Engine::start(paths.clone(), settings.clone(), store.clone(), emit.clone(), ends.silent);
        let shared = Arc::new(Shared {
            paths,
            settings: RwLock::new(settings),
            http,
            ends,
            api: RwLock::new(None),
            store,
            emit,
            engine: engine.clone(),
            editing: Mutex::new(()),
            stop_edit: AtomicBool::new(false),
            page: AtomicU64::new(0),
            covers: Semaphore::new(6),
            scanning: Mutex::new(()),
            liking: Mutex::new(()),
            index: RwLock::new(None),
        });
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(shared.run(rx));
        Ok(Backend { tx, engine })
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    /// Stores the running song in the history before the program ends.
    pub async fn quit(&self) {
        let (tx, rx) = oneshot::channel();
        if self.engine.send(Control::Quit(tx)).is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(7), rx).await;
        }
    }
}

impl Shared {
    async fn run(self: Arc<Self>, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || prune_covers(&paths));
        if !self.settings.read().unwrap().music.is_empty() {
            self.clone().spawn(|s| async move { s.scan().await });
        }
        match config::read_json::<Token>(&self.paths.token()) {
            Some(token) if !self.client_id().is_empty() => {
                self.use_token(token);
                self.clone().spawn(|s| async move { s.library(false).await });
            }
            _ => (self.emit)(Evt::WebLogin(None)),
        }
        let s = self.clone();
        tokio::spawn(async move {
            // The saved login needs a moment first.
            let start = tokio::time::Instant::now() + Duration::from_secs(20);
            let mut hourly = tokio::time::interval_at(start, Duration::from_secs(3600));
            loop {
                hourly.tick().await;
                if s.settings.read().unwrap().elsewhere
                    && let Err(e) = s.recent().await
                {
                    // Not worth a message every hour; the settings show the last success.
                    log::warn!("other devices: {e:#}");
                }
            }
        });
        let mut login: Option<JoinHandle<()>> = None;
        while let Some(cmd) = rx.recv().await {
            match cmd {
                Cmd::Control(c) => drop(self.engine.send(c)),
                Cmd::StopEdit => self.stop_edit.store(true, Ordering::Relaxed),
                Cmd::LoginWeb { client_id, recent } => {
                    // A second click starts over and frees the port of the first attempt.
                    if let Some(old) = login.take() {
                        old.abort();
                        let _ = old.await;
                    }
                    let s = self.clone();
                    login = Some(tokio::spawn(async move {
                        (s.emit)(Evt::LoginRunning(true));
                        let r = s.clone().login_web(client_id, recent).await;
                        (s.emit)(Evt::LoginRunning(false));
                        if let Err(e) = &r {
                            log::error!("login: {e:#}");
                            (s.emit)(Evt::LoginFailed(format!("{e:#}")));
                        }
                    }));
                }
                cmd => self.clone().spawn(|s| s.handle(cmd)),
            }
        }
    }

    fn spawn<F>(self: Arc<Self>, f: impl FnOnce(Arc<Self>) -> F)
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        let s = self.clone();
        let work = f(self);
        tokio::spawn(async move {
            let r = work.await;
            s.report(r);
        });
    }

    fn report(&self, r: Result<()>) {
        let Err(e) = r else { return };
        log::error!("{e:#}");
        if e.downcast_ref::<LoginNeeded>().is_some() {
            (self.emit)(Evt::WebLogin(None));
        }
        self.notice(Tone::Bad, format!("{e:#}"));
    }

    fn notice(&self, tone: Tone, text: impl Into<String>) {
        (self.emit)(Evt::Notice(tone, text.into()));
    }

    fn client_id(&self) -> String {
        self.settings.read().unwrap().client_id.clone()
    }

    fn api(&self) -> Result<Arc<Api>> {
        self.api.read().unwrap().clone().ok_or_else(|| anyhow!(LoginNeeded))
    }

    // ---- login ------------------------------------------------------------------------------

    fn oauth(&self, client_id: String, recent: bool) -> OAuth {
        OAuth {
            http: self.http.clone(),
            accounts: self.ends.accounts.clone(),
            client_id,
            redirect: auth::WEB_API_REDIRECT,
            scopes: if recent { auth::WEB_API_SCOPES_AND_RECENT } else { auth::WEB_API_SCOPES },
        }
    }

    fn use_token(&self, token: Token) {
        let api = Api::new(self.ends.api.clone(), self.oauth(self.client_id(), false), token, self.paths.token());
        *self.api.write().unwrap() = Some(Arc::new(api));
    }

    async fn login_web(self: Arc<Self>, id: String, recent: bool) -> Result<()> {
        let id = id.trim().to_owned();
        if id.len() != 32 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("Die Client-ID besteht aus 32 Zeichen (0–9, a–f)");
        }
        let token = self.oauth(id.clone(), recent).login(self.ends.browser).await?;
        config::write_json(&self.paths.token(), &token)?;
        self.settings.write().unwrap().client_id = id;
        self.use_token(token);
        log::info!("token received, loading the library");
        self.library(true).await?;
        if recent { self.recent().await } else { Ok(()) }
    }

    // ---- Soloist ------------------------------------------------------------------------------

    async fn install_soloist(&self, trust: bool) -> Result<()> {
        let Some(url) = self.ends.soloist.as_deref() else {
            bail!("Für diesen Rechner bietet Spotify kein Soloist an, das Groove einrichten kann");
        };
        (self.emit)(Evt::Installing(true));
        let r = soloist::install(&self.http, url, &self.paths.soloist_programs(), trust).await;
        (self.emit)(Evt::Installing(false));
        match r {
            Ok(setup) => drop(self.engine.send(Control::Installed(setup))),
            Err(InstallError::Unsigned(why)) => (self.emit)(Evt::Unsigned(why)),
            Err(InstallError::Other(e)) => return Err(e),
        }
        Ok(())
    }

    // ---- reading ----------------------------------------------------------------------------

    /// Shows the stored copy at once and asks Spotify only once a day or when `fresh`.
    async fn library(&self, fresh: bool) -> Result<()> {
        let api = self.api()?;
        let me: Option<Named> = self.store.cached("me").map(|c| c.0);
        let complete = me.is_some() && self.show_library();
        if complete {
            (self.emit)(Evt::WebLogin(me.clone()));
            let at = self.store.cached::<()>("stamp").map_or(0, |c| c.1);
            (self.emit)(Evt::LibraryAt(at));
            if !fresh && chrono::Utc::now().timestamp() - at < LIBRARY_AGE {
                return Ok(());
            }
        }
        let now = api.me().await.inspect_err(|e| {
            if !complete {
                (self.emit)(Evt::LoginFailed(format!("{e:#}")));
            }
        })?;
        if me.is_some_and(|old| old.id != now.id) {
            self.store.clear_cache()?;
        }
        self.store.remember("me", &now)?;
        (self.emit)(Evt::WebLogin(Some(now)));
        self.refresh_playlists().await?;
        let (albums, artists) = tokio::try_join!(api.saved_albums(), api.followed_artists())?;
        self.store.remember("albums", &albums)?;
        self.store.remember("artists", &artists)?;
        (self.emit)(Evt::Albums(albums));
        (self.emit)(Evt::Artists(artists));
        self.sync_liked(&api).await?;
        self.store.remember("stamp", &())?;
        (self.emit)(Evt::LibraryAt(chrono::Utc::now().timestamp()));
        Ok(())
    }

    /// False if a part is missing.
    fn show_library(&self) -> bool {
        let (Some((playlists, _)), Some((albums, _)), Some((artists, _))) = (
            self.store.cached::<Vec<Playlist>>("playlists"),
            self.store.cached::<Vec<Album>>("albums"),
            self.store.cached::<Vec<Artist>>("artists"),
        ) else {
            return false;
        };
        (self.emit)(Evt::Playlists(playlists));
        (self.emit)(Evt::Albums(albums));
        (self.emit)(Evt::Artists(artists));
        if let Some((liked, _)) = self.store.cached::<Vec<Track>>("liked") {
            self.tell_liked(&liked);
        }
        true
    }

    fn tell_liked(&self, liked: &[Track]) {
        (self.emit)(Evt::Liked(Arc::new(liked.iter().map(|t| t.uri.clone()).collect())));
    }

    fn keep(&self, key: &str, tracks: &impl Serialize) -> Result<()> {
        *self.index.write().unwrap() = None;
        self.store.remember(key, tracks)
    }

    /// One request if nothing changed, all pages otherwise.
    async fn sync_liked(&self, api: &Api) -> Result<()> {
        let _guard = self.liking.lock().await;
        let old = self.store.cached::<Vec<Track>>("liked").map(|c| c.0);
        let (total, head) = api.liked_head().await?;
        let same =
            old.as_ref().is_some_and(|old| old.len() == total && head.iter().zip(old).all(|(a, b)| a.uri == b.uri));
        if !same {
            let mut all = Vec::new();
            api.liked(|p| all.extend(p)).await?;
            self.keep("liked", &all)?;
            self.tell_liked(&all);
            (self.emit)(Evt::Changed(Source::Liked));
        }
        Ok(())
    }

    async fn like(&self, tracks: Vec<Arc<Track>>, saved: bool) -> Result<()> {
        let tracks: Vec<_> = tracks.into_iter().filter(|t| t.kind == Kind::Track).collect();
        if tracks.is_empty() {
            bail!("Die Lieblingssongs liegen bei Spotify und können keine eigenen Dateien aufnehmen");
        }
        let _guard = self.liking.lock().await;
        let uris: Vec<String> = tracks.iter().map(|t| t.uri.clone()).collect();
        self.api()?.set_saved(&uris, saved).await?;
        // Repeat the change in the stored copy instead of reading everything again.
        if let Some((mut liked, _)) = self.store.cached::<Vec<Track>>("liked") {
            liked.retain(|t| !uris.contains(&t.uri));
            if saved {
                let at = Some(chrono::Utc::now().to_rfc3339());
                let new = tracks.iter().map(|t| Track { added_at: at.clone(), ..(**t).clone() });
                liked.splice(0..0, new);
            }
            self.keep("liked", &liked)?;
            self.tell_liked(&liked);
        }
        (self.emit)(Evt::Changed(Source::Liked));
        Ok(())
    }

    /// All known songs that contain every word, without asking Spotify.
    fn find(&self, query: &str) -> Result<Vec<Arc<Track>>> {
        let words: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_owned).collect();
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let ready = self.index.read().unwrap().clone();
        let index = match ready {
            Some(i) => i,
            None => {
                let mut all = self.store.files()?;
                all.extend(self.store.cached::<Vec<Track>>("liked").map(|c| c.0).unwrap_or_default());
                for key in self.store.cache_keys("items:")? {
                    all.extend(self.store.cached::<Copied>(&key).map(|c| c.0.tracks).unwrap_or_default());
                }
                let mut seen = HashSet::new();
                all.retain(|t| t.playable() && seen.insert(t.uri.clone()));
                let all = Arc::new(all.into_iter().map(Arc::new).collect::<Vec<_>>());
                *self.index.write().unwrap() = Some(all.clone());
                all
            }
        };
        let hit = |t: &&Arc<Track>| {
            let hay = format!("{} {} {}", t.name, t.artist_line(), t.album.name).to_lowercase();
            words.iter().all(|w| hay.contains(w))
        };
        Ok(index.iter().filter(hit).take(300).cloned().collect())
    }

    async fn scan(&self) -> Result<()> {
        let _guard = self.scanning.lock().await;
        let folders = self.settings.read().unwrap().music.clone();
        let known = self.store.file_stamps()?;
        let emit = self.emit.clone();
        let mut told = std::time::Instant::now();
        let scan = tokio::task::spawn_blocking(move || {
            files::scan(&folders, &known, |done, total| {
                if told.elapsed() > Duration::from_millis(150) {
                    told = std::time::Instant::now();
                    emit(Evt::Scanning(Some((done, total))));
                }
            })
        })
        .await?;
        let changed = !scan.changed.is_empty() || !scan.gone.is_empty();
        self.store.apply_scan(&scan)?;
        *self.index.write().unwrap() = None;
        (self.emit)(Evt::Scanning(None));
        if changed {
            (self.emit)(Evt::Changed(Source::Files));
        }
        Ok(())
    }

    async fn handle(self: Arc<Self>, cmd: Cmd) -> Result<()> {
        match cmd {
            Cmd::Library { fresh } => self.library(fresh).await,
            Cmd::Scan => self.scan().await,
            Cmd::Find(query) => {
                let tracks = self.find(&query)?;
                (self.emit)(Evt::Local { query, tracks });
                Ok(())
            }
            Cmd::InstallSoloist { trust } => self.install_soloist(trust).await,
            Cmd::Open { source, fresh } => {
                let ticket = self.page.fetch_add(1, Ordering::Relaxed) + 1;
                self.page_result(ticket, self.open(source, fresh, ticket).await)
            }
            Cmd::Artist(id) => {
                let ticket = self.page.fetch_add(1, Ordering::Relaxed) + 1;
                let r = async {
                    let (artist, albums) = self.api()?.artist(&id).await?;
                    self.deliver(ticket, Evt::ArtistInfo(artist, albums));
                    Ok(())
                };
                self.page_result(ticket, r.await)
            }
            Cmd::Search(q) => {
                let ticket = self.page.fetch_add(1, Ordering::Relaxed) + 1;
                let r = async {
                    let found = self.api()?.search(&q).await?;
                    self.deliver(ticket, Evt::Found(Box::new(found)));
                    Ok(())
                };
                self.page_result(ticket, r.await)
            }
            Cmd::Remove { list, rows } => self.edit(&list.id.clone(), self.remove(list, rows)).await,
            Cmd::Reorder { list, target } => self.edit(&list.id.clone(), self.reorder(list, target)).await,
            Cmd::Add { id, name, tracks, skip_present } => {
                self.edit(&id.clone(), self.add(id, name, tracks, skip_present)).await
            }
            Cmd::Create { name, tracks } => {
                let uris = addable(&tracks);
                if uris.is_empty() && !tracks.is_empty() {
                    bail!(ONLY_SPOTIFY);
                }
                self.create(&name, &uris).await?;
                self.notice(Tone::Good, format!("„{name}“ angelegt"));
                Ok(())
            }
            Cmd::Rename { id, name } => {
                self.api()?.rename_playlist(&id, &name).await?;
                self.refresh_playlists().await
            }
            Cmd::DeletePlaylist { id, name } => {
                let mut tracks = Vec::new();
                let api = self.api()?;
                // Followed playlists may not be readable; those are not lost by leaving them.
                if api.playlist_items(&id, |p| tracks.extend(p)).await.is_ok() {
                    let uris: Vec<String> = tracks.into_iter().map(|t| t.uri).collect();
                    self.store.add_backup(&id, &name, "Gelöscht", &uris)?;
                }
                api.set_saved(&[format!("spotify:playlist:{id}")], false).await?;
                self.notice(Tone::Good, format!("„{name}“ aus der Bibliothek entfernt"));
                self.refresh_playlists().await
            }
            Cmd::Save { tracks, saved } => self.like(tracks, saved).await,
            Cmd::Follow { artist, on } => {
                self.api()?.set_saved(&[format!("spotify:artist:{}", artist.id)], on).await?;
                let mut all = self.store.cached::<Vec<Artist>>("artists").map(|c| c.0).unwrap_or_default();
                all.retain(|a| a.id != artist.id);
                if on {
                    all.push(artist);
                    all.sort_by_key(|a| a.name.to_lowercase());
                }
                self.store.remember("artists", &all)?;
                (self.emit)(Evt::Artists(all));
                Ok(())
            }
            Cmd::Stats(span) => {
                (self.emit)(Evt::Stats(Box::new(self.store.stats(span)?)));
                Ok(())
            }
            Cmd::Detail(focus) => {
                (self.emit)(Evt::Detail(self.store.detail(focus)?.map(Box::new)));
                Ok(())
            }
            Cmd::History(search) => {
                let rows = self.store.history(&search, 5000)?;
                (self.emit)(Evt::History { search, rows });
                Ok(())
            }
            Cmd::Import(paths) => {
                (self.emit)(Evt::Importing(true));
                let s = self.clone();
                let r = tokio::task::spawn_blocking(move || s.import(&paths)).await;
                (self.emit)(Evt::Importing(false));
                r?
            }
            Cmd::ClearStats => {
                self.store.clear_plays()?;
                (self.emit)(Evt::HistoryChanged);
                self.notice(Tone::Good, "Hörverlauf gelöscht");
                Ok(())
            }
            Cmd::ExportStats => self.export("Hörverlauf", &self.store.plays_csv()?),
            Cmd::ExportList { name, tracks } => {
                let mut csv = String::from("titel,kuenstler,album,laenge_s,hinzugefuegt,isrc,uri\n");
                for t in tracks {
                    let line = [
                        t.name.clone(),
                        t.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join("; "),
                        t.album.name.clone(),
                        (t.duration_ms / 1000).to_string(),
                        t.added_at.clone().unwrap_or_default(),
                        t.isrc.clone().unwrap_or_default(),
                        t.uri.clone(),
                    ];
                    csv_line(&mut csv, &line);
                }
                self.export(&name, &csv)
            }
            Cmd::Backups => {
                (self.emit)(Evt::Backups(self.store.backups()?));
                Ok(())
            }
            Cmd::Restore(id) => {
                let (name, at, all) = self.store.backup_uris(id)?;
                let uris: Vec<String> = all.iter().filter(|u| can_add(u)).cloned().collect();
                let day = chrono::DateTime::from_timestamp(at, 0)
                    .map(|d| d.with_timezone(&chrono::Local).format("%d.%m.%Y").to_string())
                    .unwrap_or_default();
                let name = format!("{name} (Stand {day})");
                self.create(&name, &uris).await?;
                let lost = all.len() - uris.len();
                let extra = if lost > 0 { format!(", {lost} lokale Dateien fehlen") } else { String::new() };
                self.notice(Tone::Good, format!("„{name}“ angelegt{extra}"));
                Ok(())
            }
            Cmd::Cover(url) => {
                let image = self.cover(&url).await.map_err(|e| log::warn!("cover {url}: {e:#}")).ok();
                (self.emit)(Evt::Cover(url, image));
                Ok(())
            }
            Cmd::Settings(new) => {
                config::write_json(&self.paths.settings(), &new)?;
                let old = std::mem::replace(&mut *self.settings.write().unwrap(), new.clone());
                let folders = old.music != new.music;
                let _ = self.engine.send(Control::Settings(new));
                if folders { self.scan().await } else { Ok(()) }
            }
            Cmd::Logout => {
                *self.api.write().unwrap() = None;
                let _ = std::fs::remove_file(self.paths.token());
                self.store.clear_cache()?;
                *self.index.write().unwrap() = None;
                let _ = self.engine.send(Control::Logout);
                (self.emit)(Evt::WebLogin(None));
                Ok(())
            }
            Cmd::Control(_) | Cmd::StopEdit | Cmd::LoginWeb { .. } => {
                unreachable!("handled by run")
            }
        }
    }

    fn deliver(&self, ticket: u64, evt: Evt) {
        if self.page.load(Ordering::Relaxed) == ticket {
            (self.emit)(evt);
        }
    }

    fn page_result(&self, ticket: u64, r: Result<()>) -> Result<()> {
        if let Err(e) = &r {
            if self.page.load(Ordering::Relaxed) != ticket {
                return Ok(()); // The user has moved on, so has the error.
            }
            (self.emit)(Evt::LoadFailed(format!("{e:#}")));
        }
        r
    }

    async fn open(&self, source: Source, fresh: bool, ticket: u64) -> Result<()> {
        let mut first = true;
        let mut page = |tracks: Vec<Track>, snapshot: &str, done| {
            let tracks = tracks.into_iter().map(Arc::new).collect();
            let evt = Evt::Tracks { source: source.clone(), first, done, snapshot: snapshot.to_owned(), tracks };
            first = false;
            self.deliver(ticket, evt);
        };
        match &source {
            Source::Files => page(self.store.files()?, "", true),
            Source::Liked => {
                let stored = || self.store.cached::<Vec<Track>>("liked").filter(|_| !fresh);
                if let Some((liked, _)) = stored() {
                    page(liked, "", true);
                    return Ok(());
                }
                let _guard = self.liking.lock().await;
                // The first synchronisation may have finished while this waited.
                if let Some((liked, _)) = stored() {
                    page(liked, "", true);
                    return Ok(());
                }
                let mut all = Vec::new();
                self.api()?
                    .liked(|t| {
                        all.extend(t.iter().cloned());
                        page(t, "", false);
                    })
                    .await?;
                self.keep("liked", &all)?;
                self.tell_liked(&all);
                page(Vec::new(), "", true);
            }
            Source::Playlist(id) => {
                let key = format!("items:{id}");
                let listed = self.store.cached::<Vec<Playlist>>("playlists").map(|c| c.0).unwrap_or_default();
                let listed = listed.into_iter().find(|p| p.id == *id);
                if let (false, Some(l), Some((copy, _))) = (fresh, &listed, self.store.cached::<Copied>(&key))
                    && !l.snapshot.is_empty()
                    && l.snapshot == copy.snapshot
                {
                    page(copy.tracks, &copy.snapshot, true);
                    return Ok(());
                }
                let api = self.api()?;
                let snapshot = api.snapshot(id).await?;
                let mut tracks = Vec::new();
                api.playlist_items(id, |t| {
                    tracks.extend(t.iter().cloned());
                    page(t, &snapshot, false);
                })
                .await?;
                page(Vec::new(), &snapshot, true);
                if listed.is_some() {
                    self.keep(&key, &Copied { snapshot, tracks })?;
                }
            }
            Source::Album(id) => {
                // Albums do not change, so one request is enough for good.
                let key = format!("album:{id}");
                let (album, tracks) = match self.store.cached::<(Album, Vec<Track>)>(&key).filter(|_| !fresh) {
                    Some((copy, _)) => copy,
                    None => {
                        let new = self.api()?.album(id).await?;
                        self.store.remember(&key, &new)?;
                        new
                    }
                };
                self.deliver(ticket, Evt::AlbumInfo(album));
                page(tracks, "", true);
            }
        }
        Ok(())
    }

    async fn refresh_playlists(&self) -> Result<()> {
        let all = self.api()?.playlists().await?;
        self.store.remember("playlists", &all)?;
        for key in self.store.cache_keys("items:")? {
            if !all.iter().any(|p| key.strip_prefix("items:") == Some(&p.id)) {
                self.store.forget(&key)?;
                *self.index.write().unwrap() = None;
            }
        }
        (self.emit)(Evt::Playlists(all));
        Ok(())
    }

    // ---- playlist edits -----------------------------------------------------------------------

    /// Serialises edits and reloads the list afterwards, whether or not the edit worked.
    async fn edit(&self, id: &str, work: impl Future<Output = Result<()>>) -> Result<()> {
        let _guard = self.editing.lock().await;
        self.stop_edit.store(false, Ordering::Relaxed);
        let r = work.await;
        (self.emit)(Evt::Edit(None));
        (self.emit)(Evt::Changed(Source::Playlist(id.to_owned())));
        r.and(self.refresh_playlists().await)
    }

    fn progress(&self, what: &str, done: usize, total: usize) {
        (self.emit)(Evt::Edit(Some((what.to_owned(), done, total))));
    }

    /// Row numbers are only valid if nobody changed the playlist since it was loaded.
    async fn check_and_back_up(&self, api: &Api, list: &Shown, reason: &str) -> Result<()> {
        if api.snapshot(&list.id).await? != list.snapshot {
            bail!(
                "„{}“ wurde inzwischen woanders geändert und wird neu geladen. Bitte noch einmal versuchen",
                list.name
            );
        }
        let uris: Vec<String> = list.tracks.iter().map(|t| t.uri.clone()).collect();
        self.store.add_backup(&list.id, &list.name, reason, &uris)
    }

    async fn remove(&self, list: Shown, rows: Vec<usize>) -> Result<()> {
        let api = self.api()?;
        let plan = plan::removal(&list.tracks, &rows);
        if plan.delete.is_empty() {
            bail!("Diese Einträge lassen sich nicht einzeln entfernen");
        }
        self.check_and_back_up(&api, &list, "Songs entfernt").await?;
        self.progress("Entferne Songs", 0, plan.readd.len() + 1);
        api.delete_items(&list.id, &plan.delete).await?;
        for (n, (pos, uris)) in plan.readd.iter().enumerate() {
            self.progress("Setze verbleibende Exemplare zurück", n + 1, plan.readd.len() + 1);
            api.add_items(&list.id, uris, Some(*pos))
                .await
                .context("Ein Exemplar konnte nicht zurückgesetzt werden. Der alte Stand liegt unter „Sicherungen“")?;
        }
        let n = rows.len() - plan.blocked;
        let mut text = if n == 1 { "1 Song entfernt".to_owned() } else { format!("{n} Songs entfernt") };
        if plan.blocked > 0 {
            text += &format!(", {} nicht entfernbar", plan.blocked);
        }
        self.notice(Tone::Good, text);
        Ok(())
    }

    async fn reorder(&self, list: Shown, target: Vec<usize>) -> Result<()> {
        let api = self.api()?;
        let moves = plan::reorder(&target);
        self.check_and_back_up(&api, &list, "Umsortiert").await?;
        for (n, m) in moves.iter().enumerate() {
            if self.stop_edit.load(Ordering::Relaxed) {
                bail!("Sortieren nach {n} von {} Schritten angehalten", moves.len());
            }
            self.progress("Sortiere", n, moves.len());
            api.move_items(&list.id, m).await?;
        }
        Ok(())
    }

    async fn add(&self, id: String, name: String, tracks: Vec<Arc<Track>>, skip_present: bool) -> Result<()> {
        let api = self.api()?;
        let mut uris = addable(&tracks);
        if uris.is_empty() {
            bail!(ONLY_SPOTIFY);
        }
        let wanted = uris.len();
        if skip_present {
            let mut present = std::collections::HashSet::new();
            api.playlist_items(&id, |p| present.extend(p.into_iter().map(|t| t.uri))).await?;
            uris.retain(|u| present.insert(u.clone()));
        }
        api.add_items(&id, &uris, None).await?;
        let (n, skipped) = (uris.len(), wanted - uris.len());
        let there = if skipped > 0 { format!(", {skipped} schon vorhanden") } else { String::new() };
        let songs = if n == 1 { "Song" } else { "Songs" };
        self.notice(Tone::Good, format!("{n} {songs} zu „{name}“ hinzugefügt{there}"));
        Ok(())
    }

    async fn create(&self, name: &str, uris: &[String]) -> Result<()> {
        let _guard = self.editing.lock().await;
        let api = self.api()?;
        let new = api.create_playlist(name).await?;
        let r = api.add_items(&new.id, uris, None).await;
        self.refresh_playlists().await?;
        r
    }

    // ---- files --------------------------------------------------------------------------------

    fn import(&self, paths: &[PathBuf]) -> Result<()> {
        let found = import::read(paths).context("Import nicht möglich")?;
        let podcasts = found.skipped;
        let (mut read, mut added) = (0, 0);
        // The precise export first, so that the other one only fills the gaps.
        for (origin, rows) in found.parts() {
            read += rows.len();
            added += self.store.add_foreign(origin, &rows)?;
        }
        let mut text = format!("{added} Einträge übernommen");
        if read > added {
            text += &format!(", {} waren schon bekannt", read - added);
        }
        if podcasts > 0 {
            text += &format!(", {podcasts} Podcasts, Videos oder Songs ohne Titel ausgelassen");
        }
        self.notice(Tone::Good, text);
        (self.emit)(Evt::HistoryChanged);
        Ok(())
    }

    /// Adds what was heard on other devices.
    async fn recent(&self) -> Result<()> {
        let Ok(api) = self.api() else { return Ok(()) };
        let rows = api.recent().await?;
        if self.store.add_foreign(Origin::Recent, &rows)? > 0 {
            (self.emit)(Evt::HistoryChanged);
        }
        Ok(())
    }

    fn export(&self, name: &str, csv: &str) -> Result<()> {
        let dir = directories::UserDirs::new()
            .and_then(|d| d.download_dir().map(ToOwned::to_owned))
            .unwrap_or_else(|| self.paths.data.clone());
        std::fs::create_dir_all(&dir)?;
        let safe: String =
            name.chars().map(|c| if c.is_alphanumeric() || " -_".contains(c) { c } else { '_' }).take(80).collect();
        let day = chrono::Local::now().format("%Y-%m-%d");
        for n in 1.. {
            let suffix = if n == 1 { String::new() } else { format!(" {n}") };
            let path = dir.join(format!("{} {day}{suffix}.csv", safe.trim()));
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    use std::io::Write;
                    // The byte order mark makes Excel recognise UTF-8.
                    f.write_all(b"\xEF\xBB\xBF")?;
                    f.write_all(csv.as_bytes())?;
                    self.notice(Tone::Good, format!("Gespeichert: {}", path.display()));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).context("Export nicht möglich"),
            }
        }
        Ok(())
    }

    async fn cover(&self, url: &str) -> Result<ColorImage> {
        let _slot = self.covers.acquire().await?;
        if let Some(path) = files::path_of(url) {
            return tokio::task::spawn_blocking(move || thumbnail(&files::cover(&path)?)).await?;
        }
        let name: String = Sha256::digest(url).iter().take(16).map(|b| format!("{b:02x}")).collect();
        let file = self.paths.covers().join(name);
        let raw = match tokio::fs::read(&file).await {
            Ok(raw) => raw,
            Err(_) => {
                let raw = self.http.get(url).send().await?.error_for_status()?.bytes().await?.to_vec();
                tokio::fs::create_dir_all(self.paths.covers()).await?;
                tokio::fs::write(&file, &raw).await?;
                raw
            }
        };
        tokio::task::spawn_blocking(move || thumbnail(&raw)).await?
    }
}

fn thumbnail(raw: &[u8]) -> Result<ColorImage> {
    let img = image::load_from_memory(raw)?.thumbnail(320, 320).into_rgba8();
    Ok(ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], &img))
}

fn open_browser(url: &str) -> Result<()> {
    open::that_detached(url).context("Der Browser ließ sich nicht öffnen")
}

fn can_add(uri: &str) -> bool {
    uri.starts_with("spotify:track:") || uri.starts_with("spotify:episode:")
}

fn addable(tracks: &[Arc<Track>]) -> Vec<String> {
    tracks.iter().map(|t| &t.uri).filter(|u| can_add(u)).cloned().collect()
}

fn prune_covers(paths: &Paths) {
    // Left over from versions before 0.2, which played through librespot.
    let _ = std::fs::remove_dir_all(paths.config.join("playback"));
    let _ = std::fs::remove_dir_all(paths.cache.join("audio"));
    let Ok(dir) = std::fs::read_dir(paths.covers()) else { return };
    for f in dir.flatten() {
        let age = f.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a > Duration::from_secs(60 * 86_400)) {
            let _ = std::fs::remove_file(f.path());
        }
    }
}
