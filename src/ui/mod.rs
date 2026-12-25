//! The window: state, navigation and everything that reacts to backend events.

mod bar;
mod list;
mod pages;
mod statistics;
pub mod theme;

use crate::backend::{Backend, Cmd, Evt, Shown, Source, Tone};
use crate::config::{Look, Settings};
use crate::engine::{Control, Playback};
use crate::model::*;
use crate::soloist::Step;
use crate::stats::{Detail, Heard, Ranked, Span, Stats};
use crate::store::Backup;
use eframe::egui::{self, Align, Frame, Key, Layout, Margin, Modifiers, Panel, Rect, Sense, Stroke, Ui, pos2, vec2};
use list::{Ask, Dragged, SongList, Target};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use theme::{IconButton, icon};

#[derive(Clone, Debug, PartialEq)]
pub enum Page {
    Search,
    Songs(Source),
    Albums,
    Artists,
    Artist(String, String),
    Stats,
    Backups,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Songs,
    Artists,
    Albums,
    History,
}

impl Page {
    fn needs_spotify(&self) -> bool {
        !matches!(self, Page::Songs(Source::Files) | Page::Stats | Page::Settings)
    }
}

enum Dialog {
    NewPlaylist { name: String, tracks: Vec<std::sync::Arc<Track>> },
    Rename { id: String, name: String },
    Delete { id: String, name: String, own: bool },
    Sort { steps: usize, target: Vec<usize> },
    ClearHistory,
    TrustSoloist { why: String },
}

pub struct App {
    pub backend: Backend,
    runtime: tokio::runtime::Runtime,
    events: Receiver<Evt>,
    settings: Settings,

    me: Option<Named>,
    /// `None` until the backend has reported.
    web_ready: Option<bool>,
    player: Option<Step>,
    installing: bool,
    api_key: String,
    login_running: bool,
    login_problem: Option<String>,
    client_id: String,

    playlists: Vec<Playlist>,
    visiting: HashMap<String, Playlist>,
    albums: Vec<Album>,
    artists: Vec<Artist>,

    page: Page,
    past: Vec<Page>,
    loading: bool,
    problem: Option<String>,

    list: SongList,
    /// A changed list is collected here first, so that the visible one does not flicker.
    incoming: Option<Vec<std::sync::Arc<Track>>>,
    snapshot: String,
    album: Option<Album>,
    artist: Option<(Artist, Vec<Album>)>,
    library_filter: String,

    query: String,
    asked: String,
    focus_search: bool,
    found: Option<Box<SearchResult>>,

    play: Playback,
    volume: f32,
    volume_before: f32,
    scrub: Option<u32>,
    jumped_to: Option<(u32, Instant)>,
    queue_open: bool,
    liked: std::sync::Arc<HashSet<String>>,
    /// When the library was last read from Spotify.
    library_at: Option<i64>,
    scanning: Option<(usize, usize)>,

    stats: Option<Box<Stats>>,
    span: Span,
    tab: Tab,
    detail: Option<Box<Detail>>,
    history: Vec<Heard>,
    history_search: String,
    importing: bool,
    backups: Option<Vec<Backup>>,

    covers: HashMap<String, (Option<egui::TextureHandle>, f64)>,
    world_font: bool,
    edit: Option<(String, usize, usize)>,
    dialog: Option<Dialog>,
    notices: Vec<(Tone, String, Instant)>,
    title: String,
}

impl App {
    pub fn new(
        ctx: &egui::Context,
        runtime: tokio::runtime::Runtime,
        backend: Backend,
        events: Receiver<Evt>,
        settings: Settings,
    ) -> Self {
        theme::install(ctx);
        ctx.set_theme(preference(settings.look));
        App {
            backend,
            runtime,
            events,
            client_id: settings.client_id.clone(),
            volume: settings.volume,
            volume_before: settings.volume,
            settings,
            me: None,
            web_ready: None,
            player: None,
            installing: false,
            api_key: String::new(),
            login_running: false,
            login_problem: None,
            playlists: Vec::new(),
            visiting: HashMap::new(),
            albums: Vec::new(),
            artists: Vec::new(),
            page: Page::Songs(Source::Liked),
            past: Vec::new(),
            loading: true,
            problem: None,
            list: SongList::default(),
            incoming: None,
            snapshot: String::new(),
            album: None,
            artist: None,
            library_filter: String::new(),
            query: String::new(),
            asked: String::new(),
            focus_search: false,
            found: None,
            play: Playback::default(),
            scrub: None,
            jumped_to: None,
            queue_open: false,
            liked: Default::default(),
            library_at: None,
            scanning: None,
            stats: None,
            span: Span::Month,
            tab: Tab::Overview,
            detail: None,
            history: Vec::new(),
            history_search: String::new(),
            importing: false,
            backups: None,
            covers: HashMap::new(),
            world_font: false,
            edit: None,
            dialog: None,
            notices: Vec::new(),
            title: String::new(),
        }
    }

    fn control(&self, c: Control) {
        self.backend.send(Cmd::Control(c));
    }

    fn my_id(&self) -> &str {
        self.me.as_ref().map_or("", |m| &m.id)
    }

    fn playlist(&self, id: &str) -> Option<&Playlist> {
        self.playlists.iter().find(|p| p.id == id)
    }

    /// Also knows playlists that were only opened from the search.
    fn any_playlist(&self, id: &str) -> Option<&Playlist> {
        self.playlist(id).or_else(|| self.visiting.get(id))
    }

    fn targets(&self) -> Vec<Target> {
        self.playlists
            .iter()
            .filter(|p| p.editable_by(self.my_id()))
            .map(|p| Target { id: p.id.clone(), name: p.name.clone() })
            .collect()
    }

    // ---- navigation ---------------------------------------------------------------------------

    fn go(&mut self, page: Page) {
        if page == self.page {
            return;
        }
        let old = std::mem::replace(&mut self.page, page);
        self.past.push(old);
        if self.past.len() > 50 {
            self.past.remove(0);
        }
        self.enter();
    }

    fn back(&mut self) {
        if let Some(p) = self.past.pop() {
            self.page = p;
            self.enter();
        }
    }

    fn enter(&mut self) {
        self.list = SongList::default();
        self.incoming = None;
        self.album = None;
        self.artist = None;
        self.problem = None;
        self.library_filter.clear();
        self.loading = false;
        match self.page.clone() {
            Page::Songs(source) => self.open(source, false),
            Page::Artist(id, _) => {
                self.loading = true;
                self.backend.send(Cmd::Artist(id));
            }
            Page::Search => {
                self.focus_search = true;
                if let Some(f) = &self.found {
                    self.list.set(f.tracks.iter().cloned().map(Into::into).collect());
                } else {
                    self.backend.send(Cmd::Find(self.query.clone()));
                }
            }
            Page::Stats => {
                self.detail = None;
                self.load_stats();
            }
            Page::Backups => self.backend.send(Cmd::Backups),
            Page::Albums | Page::Artists | Page::Settings => {}
        }
    }

    fn open(&mut self, source: Source, fresh: bool) {
        self.loading = true;
        self.problem = None;
        self.list.movable = false;
        self.list.removable = false;
        self.backend.send(Cmd::Open { source, fresh });
    }

    /// Asks Spotify again, or looks through the music folders again.
    fn reload(&mut self) {
        match self.page.clone() {
            Page::Songs(Source::Files) => self.backend.send(Cmd::Scan),
            Page::Songs(source) => self.open(source, true),
            _ if self.web_ready == Some(true) => self.backend.send(Cmd::Library { fresh: true }),
            _ => {}
        }
    }

    /// Without a login only the own music, the statistics and the settings are left.
    fn leave_spotify(&mut self) {
        if self.page.needs_spotify() {
            let files = !self.settings.music.is_empty();
            self.page = if files { Page::Songs(Source::Files) } else { Page::Settings };
            self.enter();
        }
    }

    fn add_music(&mut self, folders: impl IntoIterator<Item = std::path::PathBuf>) {
        for f in folders.into_iter().filter(|f| f.is_dir()) {
            // A folder inside another one would add nothing.
            if !self.settings.music.iter().any(|m| f.starts_with(m)) {
                self.settings.music.retain(|m| !m.starts_with(&f));
                self.settings.music.push(f);
            }
        }
        self.backend.send(Cmd::Settings(self.settings.clone()));
    }

    fn load_stats(&mut self) {
        self.backend.send(Cmd::Stats(self.span));
        self.backend.send(Cmd::History(self.history_search.clone()));
    }

    fn pick_import(&mut self) {
        let dialog = rfd::FileDialog::new()
            .set_title("Export von Spotify oder your_spotify auswählen")
            .add_filter("Export von Spotify", &["zip", "json", "jsonl"]);
        if let Some(files) = dialog.pick_files() {
            self.backend.send(Cmd::Import(files));
        }
    }

    /// Songs from the statistics, for a new playlist.
    fn ranked_tracks(list: &[Ranked]) -> Vec<std::sync::Arc<Track>> {
        let track = |r: &Ranked| Track { uri: r.uri.clone(), name: r.name.clone(), ..Default::default() };
        list.iter().filter(|r| r.uri.starts_with("spotify:track:")).map(|r| track(r).into()).collect()
    }

    fn pick_music(&mut self) {
        let start = directories::UserDirs::new().and_then(|d| d.audio_dir().map(ToOwned::to_owned));
        let mut dialog = rfd::FileDialog::new().set_title("Ordner mit Musik auswählen");
        if let Some(s) = start {
            dialog = dialog.set_directory(s);
        }
        if let Some(folders) = dialog.pick_folders() {
            self.add_music(folders);
        }
    }

    fn open_album(&mut self, id: &str) {
        self.go(Page::Songs(Source::Album(id.to_owned())));
    }

    // ---- events ---------------------------------------------------------------------------------

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(e) = self.events.try_recv() {
            self.handle(ctx, e);
        }
    }

    fn look_for_scripts<'a>(&mut self, ctx: &egui::Context, mut texts: impl Iterator<Item = &'a str>) {
        if !self.world_font && texts.any(theme::needs_world_font) {
            self.world_font = true;
            theme::load_world_font(ctx);
        }
    }

    fn handle(&mut self, ctx: &egui::Context, e: Evt) {
        match e {
            Evt::WebLogin(me) => {
                let first = self.web_ready != Some(true);
                self.web_ready = Some(me.is_some());
                if me.is_some() {
                    self.me = me;
                    self.login_problem = None;
                    if first {
                        if self.page == Page::Settings {
                            self.page = Page::Songs(Source::Liked);
                        }
                        if self.page.needs_spotify() {
                            self.enter();
                        }
                    }
                } else {
                    self.past.clear();
                    self.leave_spotify();
                }
            }
            Evt::Player(step) => self.player = Some(step),
            Evt::Installing(on) => self.installing = on,
            Evt::Unsigned(why) => self.dialog = Some(Dialog::TrustSoloist { why }),
            Evt::LoginRunning(on) => {
                self.login_running = on;
                if on {
                    self.login_problem = None;
                } else {
                    // The browser is in front now.
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
            }
            Evt::LoginFailed(why) => {
                self.login_problem = Some(why);
                if self.web_ready != Some(true) {
                    self.web_ready = Some(false);
                    self.leave_spotify();
                }
            }
            Evt::Playlists(p) => {
                self.look_for_scripts(ctx, p.iter().map(|p| p.name.as_str()));
                self.playlists = p;
                // The rights on the open playlist may only be known now.
                self.set_rights();
            }
            Evt::Albums(a) => {
                self.look_for_scripts(ctx, a.iter().map(|a| a.name.as_str()));
                self.albums = a;
            }
            Evt::Artists(a) => {
                self.look_for_scripts(ctx, a.iter().map(|a| a.name.as_str()));
                self.artists = a;
            }
            Evt::Tracks { source, first, done, snapshot, tracks } => {
                if self.page != Page::Songs(source) {
                    return;
                }
                let texts: Vec<_> = tracks.iter().flat_map(|t| [t.name.clone(), t.artist_line()]).collect();
                self.look_for_scripts(ctx, texts.iter().map(String::as_str));
                if first {
                    self.incoming = (!self.list.tracks.is_empty()).then(Vec::new);
                    self.snapshot = snapshot;
                }
                match &mut self.incoming {
                    Some(i) => i.extend(tracks),
                    None => self.list.extend(tracks),
                }
                if done {
                    if let Some(i) = self.incoming.take() {
                        self.list.set(i);
                    }
                    self.loading = false;
                    self.set_rights();
                }
            }
            Evt::AlbumInfo(a) => self.album = Some(a),
            Evt::ArtistInfo(a, albums) => {
                self.look_for_scripts(ctx, albums.iter().map(|a| a.name.as_str()));
                self.artist = Some((a, albums));
                self.loading = false;
            }
            Evt::LoadFailed(e) => {
                self.loading = false;
                self.incoming = None;
                self.problem = Some(e);
            }
            // The search text may have changed since.
            Evt::Found(f) if f.query != self.asked => {}
            Evt::Found(f) => {
                self.look_for_scripts(ctx, f.tracks.iter().map(|t| t.name.as_str()));
                self.loading = false;
                if self.page == Page::Search {
                    self.list = SongList::default();
                    self.list.set(f.tracks.iter().cloned().map(Into::into).collect());
                }
                self.found = Some(f);
            }
            Evt::Changed(source) => {
                if self.page == Page::Songs(source.clone()) {
                    // Groove's own copy of the other lists is already up to date.
                    let fresh = matches!(source, Source::Playlist(_));
                    self.open(source, fresh);
                }
            }
            Evt::Edit(e) => self.edit = e,
            Evt::Liked(uris) => self.liked = uris,
            Evt::LibraryAt(at) => self.library_at = Some(at),
            Evt::Scanning(s) => self.scanning = s,
            Evt::Local { query, tracks } => {
                if self.page == Page::Search && self.found.is_none() && query == self.query {
                    let texts: Vec<_> = tracks.iter().map(|t| t.name.clone()).collect();
                    self.look_for_scripts(ctx, texts.iter().map(String::as_str));
                    self.list.set(tracks);
                }
            }
            Evt::Playback(p) => {
                let uri = |p: &Playback| p.track.as_ref().map(|t| t.uri.clone());
                if uri(&p) != uri(&self.play) {
                    self.jumped_to = None;
                }
                self.play = *p;
                let title = match &self.play.track {
                    Some(t) if self.play.playing => format!("{} – {}", t.name, t.artist_line()),
                    _ => "Groove".to_owned(),
                };
                if title != self.title {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
                    self.title = title;
                }
            }
            Evt::Stats(s) => {
                let names = s.top_songs.iter().chain(&s.top_albums).flat_map(|r| [r.name.as_str(), &r.detail]);
                self.look_for_scripts(ctx, names);
                self.stats = Some(s);
            }
            Evt::Detail(d) => self.detail = d,
            Evt::History { search, rows } => {
                if search == self.history_search {
                    self.look_for_scripts(ctx, rows.iter().map(|h| h.name.as_str()));
                    self.history = rows;
                }
            }
            Evt::Importing(on) => self.importing = on,
            Evt::HistoryChanged => {
                if self.page == Page::Stats {
                    self.load_stats();
                }
            }
            Evt::Backups(b) => self.backups = Some(b),
            Evt::Cover(url, image) => {
                let texture = image.map(|i| ctx.load_texture(&url, i, egui::TextureOptions::LINEAR));
                self.covers.insert(url, (texture, ctx.input(|i| i.time)));
            }
            Evt::Notice(tone, text) => {
                self.notices.retain(|n| n.1 != text);
                self.notices.push((tone, text, Instant::now()));
                if self.notices.len() > 4 {
                    self.notices.remove(0);
                }
            }
        }
    }

    fn set_rights(&mut self) {
        let ready = !self.loading;
        let (mut own, liked) = (false, self.page == Page::Songs(Source::Liked));
        if let Page::Songs(Source::Playlist(id)) = &self.page {
            own = self.playlist(id).is_some_and(|p| p.editable_by(self.my_id()));
        }
        self.list.movable = ready && own;
        self.list.removable = ready && (own || liked);
    }

    fn cover(&mut self, ctx: &egui::Context, url: &str) -> Option<egui::TextureHandle> {
        let now = ctx.input(|i| i.time);
        if let Some((texture, seen)) = self.covers.get_mut(url) {
            *seen = now;
            return texture.clone();
        }
        if self.covers.len() > 300 {
            self.covers.retain(|_, (_, seen)| now - *seen < 20.0);
        }
        self.covers.insert(url.to_owned(), (None, now));
        self.backend.send(Cmd::Cover(url.to_owned()));
        None
    }

    // ---- actions on songs -------------------------------------------------------------------------

    fn act(&mut self, asks: Vec<Ask>) {
        for a in asks {
            match a {
                Ask::Play(index) => {
                    let start = self.list.position(index);
                    self.control(Control::Play { tracks: self.list.shown(), start });
                }
                Ask::Enqueue => self.control(Control::Enqueue(self.list.picked())),
                Ask::Remove => self.remove_selected(),
                Ask::Move { before } => self.move_selected(before),
                Ask::AddTo { id, name } => self.add_selected(id, name),
                Ask::AddToNew => {
                    self.dialog = Some(Dialog::NewPlaylist { name: String::new(), tracks: self.list.picked() });
                }
                Ask::Like => {
                    self.backend.send(Cmd::Save { tracks: self.list.picked(), saved: true });
                }
                Ask::OpenAlbum(id) => self.open_album(&id),
                Ask::OpenArtist(id, name) => self.go(Page::Artist(id, name)),
            }
        }
    }

    fn shown_playlist(&self) -> Option<Shown> {
        let Page::Songs(Source::Playlist(id)) = &self.page else { return None };
        Some(Shown {
            id: id.clone(),
            name: self.playlist(id).map(|p| p.name.clone()).unwrap_or_default(),
            snapshot: self.snapshot.clone(),
            tracks: self.list.tracks.clone(),
        })
    }

    /// Until the reloaded list arrives, row numbers would refer to an outdated state.
    fn lock_list(&mut self) {
        self.list.movable = false;
        self.list.removable = false;
        self.loading = true;
    }

    fn remove_selected(&mut self) {
        if !self.list.removable || self.edit.is_some() {
            return;
        }
        if let Some(list) = self.shown_playlist() {
            let rows = self.list.selected.iter().copied().collect();
            self.backend.send(Cmd::Remove { list, rows });
            self.lock_list();
        } else if self.page == Page::Songs(Source::Liked) {
            self.backend.send(Cmd::Save { tracks: self.list.picked(), saved: false });
            self.lock_list();
        }
    }

    fn move_selected(&mut self, before: usize) {
        let rows: Vec<usize> = self.list.selected.iter().copied().collect();
        self.apply_order(crate::plan::drag_target(self.list.tracks.len(), &rows, before));
    }

    fn apply_order(&mut self, target: Vec<usize>) {
        if !self.list.movable || self.edit.is_some() || target.iter().enumerate().all(|(i, t)| i == *t) {
            return;
        }
        let Some(list) = self.shown_playlist() else { return };
        // Show the result right away; the reload afterwards confirms or corrects it.
        let tracks = target.iter().map(|&i| self.list.tracks[i].clone()).collect();
        self.list.sort = None;
        self.list.set(tracks);
        self.backend.send(Cmd::Reorder { list, target });
        self.lock_list();
    }

    fn add_selected(&mut self, id: String, name: String) {
        let tracks = self.list.picked();
        self.backend.send(Cmd::Add { id, name, tracks, skip_present: true });
    }

    // ---- frame --------------------------------------------------------------------------------------

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let ready = self.web_ready == Some(true);
        if self.dialog.is_some() {
            return;
        }
        if ready && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K)) {
            self.go(Page::Search);
            self.focus_search = true;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::R)) {
            self.reload();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::OpenBracket)) {
            self.back();
        }
        if ctx.text_edit_focused() {
            return;
        }
        // Space belongs to the player, even if a button still has the keyboard focus.
        let (space, prev, next) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::Space),
                i.consume_key(Modifiers::COMMAND, Key::ArrowLeft),
                i.consume_key(Modifiers::COMMAND, Key::ArrowRight),
            )
        });
        if space {
            self.control(Control::Toggle);
        }
        if prev {
            self.control(Control::Previous);
        }
        if next {
            self.control(Control::Next);
        }
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui.ctx());
        let ready = self.web_ready == Some(true);
        ui.horizontal(|ui| {
            let back = IconButton::new(icon::LEFT, "Zurück zur vorigen Ansicht").size(16.0);
            if ui.add_enabled(!self.past.is_empty(), back).clicked() {
                self.back();
            }
            ui.label(egui::RichText::new("Groove").font(theme::strong(19.0)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let here = self.page == Page::Settings;
                if ui.add(IconButton::new(icon::GEAR, "Einstellungen").active(here)).clicked() {
                    self.go(Page::Settings);
                }
            });
        });
        ui.add_space(8.0);
        ui.spacing_mut().item_spacing.y = 1.0;
        for (i, name, page) in [
            (icon::SEARCH, "Suche", Page::Search),
            (icon::HEART, "Lieblingssongs", Page::Songs(Source::Liked)),
            (icon::RECORD, "Alben", Page::Albums),
            (icon::ARTIST, "Künstler", Page::Artists),
            (icon::PLAYLIST, "Eigene Musik", Page::Songs(Source::Files)),
            (icon::CHART, "Hörstatistik", Page::Stats),
        ] {
            if !ready && page.needs_spotify() {
                continue;
            }
            if side_item(ui, Some(i), name, None, self.page == page, false).clicked() {
                self.go(page);
            }
        }
        if !ready {
            return;
        }
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.label(egui::RichText::new("Playlists").font(theme::strong(13.0)).color(p.weak));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(IconButton::new(icon::PLUS, "Neue Playlist").size(16.0)).clicked() {
                    self.dialog = Some(Dialog::NewPlaylist { name: String::new(), tracks: Vec::new() });
                }
                let here = self.page == Page::Backups;
                if ui.add(IconButton::new(icon::RESTORE, "Sicherungen").size(16.0).active(here)).clicked() {
                    self.go(Page::Backups);
                }
            });
        });
        let dragging = egui::DragAndDrop::has_payload_of_type::<Dragged>(ui.ctx());
        let mut open = None;
        let mut dropped = None;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, 32.0, self.playlists.len(), |ui, range| {
            for l in &self.playlists[range] {
                let here = matches!(&self.page, Page::Songs(Source::Playlist(id)) if *id == l.id);
                let takes = dragging && !here && l.editable_by(self.my_id());
                let r = side_item(ui, None, &l.name, Some(l.total), here, takes);
                if r.clicked() {
                    open = Some(l.id.clone());
                }
                if takes && r.contains_pointer() && ui.input(|i| i.pointer.any_released()) {
                    dropped = Some((l.id.clone(), l.name.clone()));
                }
            }
        });
        if let Some((id, name)) = dropped {
            egui::DragAndDrop::clear_payload(ui.ctx());
            self.add_selected(id, name);
        }
        if let Some(id) = open {
            self.go(Page::Songs(Source::Playlist(id)));
        }
    }

    fn drag_label(&self, ctx: &egui::Context) {
        if !egui::DragAndDrop::has_payload_of_type::<Dragged>(ctx) {
            return;
        }
        let Some(at) = ctx.pointer_latest_pos() else { return };
        let p = theme::palette(ctx);
        let picked = self.list.picked();
        let text = match picked.as_slice() {
            [one] => one.name.clone(),
            many => format!("{} Songs", many.len()),
        };
        egui::Area::new(egui::Id::unique("drag"))
            .order(egui::Order::Tooltip)
            .interactable(false)
            .fixed_pos(at + vec2(14.0, 10.0))
            .show(ctx, |ui| {
                Frame::new().fill(p.accent).corner_radius(6).inner_margin(Margin::symmetric(10, 5)).show(ui, |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(text).color(p.on_accent)).extend());
                });
            });
    }

    fn notices(&mut self, ctx: &egui::Context) {
        let life = |t: &Tone| Duration::from_secs(if *t == Tone::Bad { 9 } else { 4 });
        self.notices.retain(|(t, _, at)| at.elapsed() < life(t));
        let p = theme::palette(ctx);
        let mut close = None;
        egui::Area::new(egui::Id::unique("notices"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -100.0))
            .show(ctx, |ui| {
                if let Some((what, done, total)) = self.edit.clone() {
                    note(ui, p.line, |ui| {
                        ui.add(egui::Spinner::new().size(16.0));
                        ui.label(format!("{what}: {done} von {total}"));
                        if total > 5 && ui.button("Anhalten").clicked() {
                            self.backend.send(Cmd::StopEdit);
                        }
                    });
                }
                for (i, (tone, text, _)) in self.notices.iter().enumerate() {
                    note(ui, if *tone == Tone::Bad { p.bad } else { p.line }, |ui| {
                        ui.add(egui::Label::new(text).wrap());
                        if ui.add(IconButton::new(icon::CLOSE, "Schließen").size(13.0)).clicked() {
                            close = Some(i);
                        }
                    });
                }
            });
        if let Some(i) = close {
            self.notices.remove(i);
        }
        if !self.notices.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialog.take() else { return };
        let mut done = false;
        let r = egui::Modal::new(egui::Id::unique("dialog")).show(ctx, |ui| {
            ui.set_width(380.0);
            let title = match &d {
                Dialog::NewPlaylist { .. } => "Neue Playlist",
                Dialog::Rename { .. } => "Playlist umbenennen",
                Dialog::Delete { own: true, .. } => "Playlist löschen?",
                Dialog::Delete { .. } => "Playlist nicht mehr folgen?",
                Dialog::Sort { .. } => "Reihenfolge bei Spotify speichern?",
                Dialog::ClearHistory => "Hörverlauf löschen?",
                Dialog::TrustSoloist { .. } => "Soloist trotzdem installieren?",
            };
            ui.label(egui::RichText::new(title).font(theme::strong(18.0)));
            ui.add_space(4.0);
            let mut ok = true;
            let mut submit = false;
            let action = match &mut d {
                Dialog::NewPlaylist { name, .. } | Dialog::Rename { name, .. } => {
                    let r = ui.add(egui::TextEdit::singleline(name).hint_text("Name").desired_width(f32::INFINITY).char_limit(100));
                    if !r.has_focus() && !r.lost_focus() {
                        r.request_focus();
                    }
                    submit = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ok = !name.trim().is_empty();
                    if matches!(d, Dialog::Rename { .. }) { "Umbenennen" } else { "Anlegen" }
                }
                Dialog::Delete { name, own: true, .. } => {
                    ui.label(format!("„{name}“ verschwindet aus deiner Bibliothek. Eine Sicherung bleibt hier auf dem Rechner."));
                    "Löschen"
                }
                Dialog::Delete { name, .. } => {
                    ui.label(format!("„{name}“ verschwindet aus deiner Bibliothek, bleibt aber bestehen."));
                    "Nicht mehr folgen"
                }
                Dialog::Sort { steps, .. } => {
                    ui.label(format!(
                        "Dafür sind {steps} einzelne Verschiebungen nötig. „Hinzugefügt am“ und lokale Dateien bleiben erhalten."
                    ));
                    if *steps > 150 {
                        ui.label("Das dauert ein paar Minuten, und Spotify kann zwischendurch drosseln. Du kannst jederzeit anhalten.");
                    }
                    "Speichern"
                }
                Dialog::TrustSoloist { why } => {
                    ui.label("Das Paket kommt von Spotifys Server, aber macOS erkennt darin keine Unterschrift von Spotify. Das kann harmlos sein, lässt sich hier aber nicht klären.");
                    ui.add(egui::Label::new(egui::RichText::new(why.as_str()).small()).wrap());
                    "Trotzdem installieren"
                }
                Dialog::ClearHistory => {
                    ui.label("Alle hier aufgezeichneten Hörzeiten werden endgültig gelöscht.");
                    "Endgültig löschen"
                }
            };
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let b = theme::primary(ui, action);
                if ui.add_enabled(ok, b).clicked() || (submit && ok) {
                    self.confirm(&d);
                    done = true;
                }
                if ui.button("Abbrechen").clicked() {
                    done = true;
                }
            });
        });
        if !done && !r.should_close() {
            self.dialog = Some(d);
        }
    }

    fn confirm(&mut self, d: &Dialog) {
        match d {
            Dialog::NewPlaylist { name, tracks } => {
                self.backend.send(Cmd::Create { name: name.trim().to_owned(), tracks: tracks.clone() });
            }
            Dialog::Rename { id, name } => {
                self.backend.send(Cmd::Rename { id: id.clone(), name: name.trim().to_owned() });
            }
            Dialog::Delete { id, name, .. } => {
                self.backend.send(Cmd::DeletePlaylist { id: id.clone(), name: name.clone() });
                self.past.retain(|p| *p != Page::Songs(Source::Playlist(id.clone())));
                self.page = Page::Songs(Source::Liked);
                self.enter();
            }
            Dialog::Sort { target, .. } => self.apply_order(target.clone()),
            Dialog::ClearHistory => self.backend.send(Cmd::ClearStats),
            Dialog::TrustSoloist { .. } => self.backend.send(Cmd::InstallSoloist { trust: true }),
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.receive(ctx);
        if self.play.playing {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let p = theme::palette(&ctx);
        self.shortcuts(&ctx);
        let dropped: Vec<_> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_owned()).collect());
        if !dropped.is_empty() {
            // The export from Spotify, or a folder with music.
            let export = |p: &std::path::PathBuf| {
                self.page == Page::Stats || p.extension().is_some_and(|e| e == "zip" || e == "json" || e == "jsonl")
            };
            let (exports, folders): (Vec<_>, Vec<_>) = dropped.into_iter().partition(export);
            if !exports.is_empty() {
                self.backend.send(Cmd::Import(exports));
            }
            if !folders.is_empty() {
                self.add_music(folders);
            }
        }
        let pane = |fill, x: i8, y: i8| Frame::new().fill(fill).inner_margin(Margin::symmetric(x, y));
        Panel::bottom("player").exact_size(84.0).frame(pane(p.side, 16, 8)).show(ui, |ui| self.player_bar(ui));
        Panel::left("side")
            .exact_size(232.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(pane(p.side, 10, 10))
            .show(ui, |ui| self.sidebar(ui));
        if self.queue_open {
            Panel::right("queue").exact_size(280.0).resizable(false).frame(pane(p.page, 12, 10)).show(ui, |ui| {
                self.queue_panel(ui);
            });
        }
        egui::CentralPanel::default().frame(pane(p.page, 22, 16)).show(ui, |ui| self.page(ui));
        self.dialogs(&ctx);
        self.notices(&ctx);
        self.drag_label(&ctx);
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.runtime.block_on(self.backend.quit());
    }
}

fn preference(l: Look) -> egui::ThemePreference {
    match l {
        Look::System => egui::ThemePreference::System,
        Look::Hell => egui::ThemePreference::Light,
        Look::Dunkel => egui::ThemePreference::Dark,
    }
}

fn note(ui: &mut Ui, edge: egui::Color32, content: impl FnOnce(&mut Ui)) {
    let p = theme::palette(ui.ctx());
    Frame::new()
        .fill(p.raised)
        .stroke(Stroke::new(1.0, edge))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.set_max_width(520.0);
            ui.horizontal(content);
        });
}

fn side_item(ui: &mut Ui, i: Option<char>, name: &str, count: Option<u32>, here: bool, takes: bool) -> egui::Response {
    let p = theme::palette(ui.ctx());
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, here, name));
    let over = r.contains_pointer();
    if here || (takes && over) {
        ui.painter().rect_filled(rect, 6.0, p.selected);
    } else if r.hovered() || r.has_focus() {
        ui.painter().rect_filled(rect, 6.0, p.raised);
    }
    if takes {
        ui.painter().rect_stroke(
            rect,
            6.0,
            Stroke::new(1.0, if over { p.accent } else { p.line }),
            egui::StrokeKind::Inside,
        );
    }
    let mut x = rect.left() + 9.0;
    if let Some(i) = i {
        theme::paint_icon(ui, pos2(x + 9.0, rect.center().y), i, 17.0, false, if here { p.accent } else { p.weak });
        x += 28.0;
    }
    let mut right = rect.right() - 8.0;
    if let Some(n) = count {
        let c: Rect = ui.painter().text(
            pos2(right, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            n,
            theme::regular(12.0),
            p.weak,
        );
        right = c.left() - 8.0;
    }
    let g = theme::line(ui, name, theme::regular(14.0), p.text, right - x);
    ui.painter().galley(pos2(x, rect.center().y - g.size().y / 2.0), g, p.text);
    r
}
