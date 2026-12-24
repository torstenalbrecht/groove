//! What the middle of the window shows.

use super::list::{Ask, Target, add_menu};
use super::theme::{self, IconButton, icon, line};
use super::{App, Dialog, Page, preference};
use crate::auth::WEB_API_REDIRECT;
use crate::backend::{Cmd, Source};
use crate::config::Look;
use crate::engine::Control;
use crate::model::*;
use crate::plan;
use crate::soloist::{KEY_PAGE, Step};
use crate::store::{Ranked, Span};
use eframe::egui::{self, Align, Key, Layout, Modifiers, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};
use std::time::Instant;

const CARD: f32 = 148.0;

impl App {
    pub(super) fn page(&mut self, ui: &mut Ui) {
        if self.web_ready.is_none() && self.page.needs_spotify() {
            ui.centered_and_justified(|ui| ui.spinner());
            return;
        }
        match self.page.clone() {
            Page::Songs(source) => self.songs_page(ui, &source),
            Page::Search => self.search_page(ui),
            Page::Albums => self.albums_page(ui),
            Page::Artists => self.artists_page(ui),
            Page::Artist(id, name) => self.artist_page(ui, &id, &name),
            Page::Stats => self.stats_page(ui),
            Page::Backups => self.backups_page(ui),
            Page::Settings => self.settings_page(ui),
        }
    }

    // ---- songs ------------------------------------------------------------------------------------

    fn songs_page(&mut self, ui: &mut Ui, source: &Source) {
        let playlist = if let Source::Playlist(id) = source { self.any_playlist(id).cloned() } else { None };
        let listed = matches!(source, Source::Playlist(id) if self.playlist(id).is_some());
        let own = playlist.as_ref().is_some_and(|p| p.editable_by(self.my_id()));
        let count = self.list.tracks.len();
        let time: u64 = self.list.tracks.iter().map(|t| u64::from(t.duration_ms)).sum();
        let songs = if count == 1 { "Song" } else { "Songs" };
        let mut facts = vec![format!("{count} {songs}"), long_time(time)];
        let (title, art) = match source {
            Source::Liked => ("Lieblingssongs".to_owned(), None),
            Source::Playlist(_) => {
                let l = playlist.clone().unwrap_or_default();
                if !own && !l.owner_name.is_empty() {
                    facts.insert(0, format!("von {}", l.owner_name));
                }
                (l.name, l.cover)
            }
            Source::Files => ("Eigene Musik".to_owned(), None),
            Source::Album(_) => {
                let a = self.album.clone().unwrap_or_default();
                let artists = a.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
                facts.splice(0..0, [artists, a.year].into_iter().filter(|s| !s.is_empty()));
                (a.name, a.cover)
            }
        };
        self.heading(ui, &title, &facts.join(" · "), art.as_deref());
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let any = self.list.tracks.iter().any(|t| t.playable());
            let b = theme::primary(ui, "Abspielen");
            if ui.add_enabled(any, b).clicked() {
                self.control(Control::Shuffle(false));
                self.control(Control::Play { tracks: self.list.shown(), start: Some(0) });
            }
            if ui.add_enabled(any, egui::Button::new("Zufällig")).clicked() {
                self.control(Control::Shuffle(true));
                self.control(Control::Play { tracks: self.list.shown(), start: None });
            }
            let files = *source == Source::Files;
            let text = if files { "Ordner neu durchsehen" } else { "Neu von Spotify laden" };
            if ui.add_enabled(!self.loading, IconButton::new(icon::RESTORE, text)).clicked() {
                self.reload();
            }
            self.more_menu(ui, source, &title, own, listed);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let find = ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F));
                let r =
                    ui.add(egui::TextEdit::singleline(&mut self.list.filter).hint_text("Filtern").desired_width(180.0));
                if find {
                    r.request_focus();
                }
                if r.changed() {
                    self.list.touch();
                }
                if self.loading {
                    ui.spinner();
                }
                if let (true, Some((done, total))) = (files, self.scanning) {
                    ui.weak(format!("Lese Dateien: {done} von {total}"));
                }
            });
        });
        let targets = self.targets();
        if *source == Source::Files && self.settings.music.is_empty() {
            ui.add_space(24.0);
            ui.label("Spiel Musik ab, die auf diesem Rechner liegt. Spotify erfährt davon nichts.");
            ui.weak("MP3, FLAC, M4A (AAC und ALAC), OGG Vorbis, WAV und AIFF. Du kannst einen Ordner auch einfach auf das Fenster ziehen.");
            ui.add_space(6.0);
            let b = theme::primary(ui, "Ordner auswählen …");
            if ui.add(b).clicked() {
                self.pick_music();
            }
            return;
        }
        self.selection_bar(ui, own, &targets);
        if self.empty_note(
            ui,
            count == 0,
            match source {
                Source::Liked => "Noch keine Lieblingssongs. Das Herz unten links merkt sich den laufenden Song.",
                Source::Playlist(_) if own => "Noch leer. Zieh Songs aus einer anderen Liste auf diese Playlist.",
                _ => "Hier ist nichts zu hören.",
            },
        ) {
            return;
        }
        self.song_table(ui, &targets);
    }

    fn song_table(&mut self, ui: &mut Ui, targets: &[Target]) {
        let playing = self.play.track.as_ref().map(|t| t.uri.clone());
        let blocked = self.dialog.is_some();
        let asks = ui.add_enabled_ui(!blocked, |ui| self.list.show(ui, playing.as_deref(), targets)).inner;
        self.act(asks);
    }

    /// True if there is nothing to list; explains why.
    fn empty_note(&mut self, ui: &mut Ui, empty: bool, hint: &str) -> bool {
        if let Some(p) = self.problem.clone() {
            let c = theme::palette(ui.ctx());
            ui.add_space(24.0);
            ui.label(RichText::new(p).color(c.bad));
            if ui.button("Noch einmal laden").clicked() {
                self.enter();
            }
            return true;
        }
        if !empty {
            return false;
        }
        ui.add_space(24.0);
        if self.loading {
            ui.spinner();
        } else {
            ui.weak(hint);
        }
        true
    }

    fn heading(&mut self, ui: &mut Ui, title: &str, facts: &str, art: Option<&str>) {
        let p = theme::palette(ui.ctx());
        let height = if art.is_some() { 84.0 } else { 56.0 };
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let mut x = rect.left();
        if let Some(url) = art {
            let texture = self.cover(ui.ctx(), url);
            theme::cover(ui, Rect::from_min_size(rect.min, vec2(height, height)), texture.as_ref(), icon::RECORD);
            x += height + 16.0;
        }
        let g = line(ui, title, theme::strong(28.0), p.text, rect.right() - x);
        let f = line(ui, facts, theme::regular(14.0), p.weak, rect.right() - x);
        let top = rect.center().y - (g.size().y + f.size().y) / 2.0;
        let below = top + g.size().y;
        ui.painter().galley(pos2(x, top), g, p.text);
        ui.painter().galley(pos2(x, below), f, p.weak);
    }

    fn more_menu(&mut self, ui: &mut Ui, source: &Source, title: &str, own: bool, listed: bool) {
        let button = ui.add(IconButton::new(icon::MORE, "Mehr"));
        egui::Popup::menu(&button).show(|ui| {
            ui.set_min_width(210.0);
            if ui.button("Duplikate markieren").clicked() {
                let rows = plan::duplicates(&self.list.tracks);
                let text = match rows.len() {
                    0 => "Keine Duplikate gefunden".to_owned(),
                    1 => "1 Duplikat markiert".to_owned(),
                    n => format!("{n} Duplikate markiert"),
                };
                self.list.select(rows);
                self.notices.push((crate::backend::Tone::Good, text, Instant::now()));
            }
            if ui.button("Als CSV speichern").clicked() {
                self.backend.send(Cmd::ExportList { name: title.to_owned(), tracks: self.list.shown() });
            }
            if let Source::Playlist(id) = source {
                let (id, name) = (id.clone(), title.to_owned());
                ui.separator();
                if own && ui.button("Umbenennen …").clicked() {
                    self.dialog = Some(Dialog::Rename { id: id.clone(), name: name.clone() });
                }
                let text = if own { "Löschen …" } else { "Nicht mehr folgen …" };
                if listed && ui.button(text).clicked() {
                    self.dialog = Some(Dialog::Delete { id, name, own });
                }
            }
        });
    }

    /// Always takes the same space, so that the table does not jump when something is selected.
    fn selection_bar(&mut self, ui: &mut Ui, own: bool, targets: &[Target]) {
        let mut asks = Vec::new();
        ui.allocate_ui_with_layout(vec2(ui.available_width(), 34.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_height(34.0);
            let n = self.list.selected.len();
            if n > 0 {
                ui.label(if n == 1 { "1 Song markiert".to_owned() } else { format!("{n} Songs markiert") });
                if ui.button("Einreihen").clicked() {
                    asks.push(Ask::Enqueue);
                }
                if self.page != Page::Songs(Source::Files) {
                    ui.menu_button("Zu Playlist hinzufügen", |ui| add_menu(ui, targets, &mut asks));
                }
                if self.list.removable && self.edit.is_none() && ui.button("Entfernen").clicked() {
                    asks.push(Ask::Remove);
                }
            } else if own && self.list.sort.is_some() {
                ui.weak("Nur hier sortiert.");
                let can = self.list.movable && self.edit.is_none();
                if ui.add_enabled(can, egui::Button::new("Reihenfolge bei Spotify speichern …")).clicked()
                    && let Some(target) = self.list.sorted_order()
                {
                    let steps = plan::reorder(&target).len();
                    self.dialog = Some(Dialog::Sort { steps, target });
                }
            } else if !self.list.tracks.is_empty() {
                ui.weak(if self.page == Page::Songs(Source::Files) {
                    "Doppelklick spielt. Spotify erfährt davon nichts."
                } else if own {
                    "Doppelklick spielt. Ziehen verschiebt, auch auf andere Playlists links."
                } else {
                    "Doppelklick spielt. Ziehen auf eine Playlist links fügt hinzu."
                });
            }
        });
        self.act(asks);
    }

    // ---- search -------------------------------------------------------------------------------------

    fn search_page(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("Songs, Alben, Künstler, Playlists")
                    .font(theme::regular(18.0))
                    .margin(egui::Margin::symmetric(12, 9))
                    .desired_width((ui.available_width() - 200.0).min(520.0)),
            );
            if std::mem::take(&mut self.focus_search) {
                r.request_focus();
            }
            if r.changed() {
                // Typing only searches this computer.
                self.found = None;
                self.asked.clear();
                self.loading = false;
                self.problem = None;
                self.backend.send(Cmd::Find(self.query.clone()));
            }
            let entered = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let any = !self.query.trim().is_empty();
            if (ui.add_enabled(any, egui::Button::new("Bei Spotify suchen")).clicked() || entered) && any {
                self.asked = self.query.trim().to_owned();
                self.found = None;
                self.problem = None;
                self.loading = true;
                self.backend.send(Cmd::Search(self.asked.clone()));
            }
            if self.loading {
                ui.spinner();
            }
        });
        ui.add_space(8.0);
        if self.found.is_none() {
            let nothing = self.list.tracks.is_empty();
            let hint = if self.query.trim().is_empty() {
                "Beim Tippen durchsucht Groove nur diesen Rechner: Lieblingssongs, schon geöffnete Playlists und eigene Musik. Erst Enter fragt Spotify."
            } else {
                "Auf diesem Rechner nichts gefunden. Enter sucht bei Spotify."
            };
            if self.empty_note(ui, nothing, hint) {
                return;
            }
            let n = self.list.tracks.len();
            ui.weak(format!("{n} Treffer auf diesem Rechner. Enter sucht bei Spotify."));
            let targets = self.targets();
            return self.song_table(ui, &targets);
        }
        let Some(f) = self.found.take() else { return };
        if f.tracks.is_empty() && f.albums.is_empty() && f.artists.is_empty() && f.playlists.is_empty() {
            ui.weak(format!("Nichts gefunden zu „{}“.", f.query));
            self.found = Some(f);
            return;
        }
        let mut go = None;
        egui::ScrollArea::horizontal().id_salt("cards").max_height(CARD + 52.0).show(ui, |ui| {
            ui.horizontal(|ui| {
                for a in f.artists.iter().take(3) {
                    if self.card(ui, &a.name, "Künstler", a.cover.as_deref(), icon::ARTIST).clicked() {
                        go = Some(Page::Artist(a.id.clone(), a.name.clone()));
                    }
                }
                for a in &f.albums {
                    let by = a.artists.first().map(|a| a.name.as_str()).unwrap_or_default();
                    if self.card(ui, &a.name, by, a.cover.as_deref(), icon::RECORD).clicked() {
                        go = Some(Page::Songs(Source::Album(a.id.clone())));
                    }
                }
                for l in &f.playlists {
                    let by = format!("Playlist von {}", l.owner_name);
                    if self.card(ui, &l.name, &by, l.cover.as_deref(), icon::PLAYLIST).clicked() {
                        // Not part of the library, so remember it for its title.
                        if self.playlist(&l.id).is_none() {
                            self.visiting.insert(l.id.clone(), l.clone());
                        }
                        go = Some(Page::Songs(Source::Playlist(l.id.clone())));
                    }
                }
            });
        });
        self.found = Some(f);
        ui.add_space(4.0);
        let targets = self.targets();
        self.song_table(ui, &targets);
        if let Some(p) = go {
            self.go(p);
        }
    }

    // ---- albums and artists ---------------------------------------------------------------------------

    fn card(&mut self, ui: &mut Ui, title: &str, sub: &str, art: Option<&str>, fallback: char) -> egui::Response {
        let p = theme::palette(ui.ctx());
        let (rect, r) = ui.allocate_exact_size(vec2(CARD, CARD + 42.0), Sense::click());
        r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{title}, {sub}")));
        if !ui.is_rect_visible(rect) {
            return r;
        }
        let texture = art.and_then(|u| self.cover(ui.ctx(), u));
        let image = Rect::from_min_size(rect.min, vec2(CARD, CARD));
        theme::cover(ui, image, texture.as_ref(), fallback);
        let hot = r.hovered() || r.has_focus();
        if hot {
            ui.painter().rect_stroke(image, 4.0, Stroke::new(2.0, p.accent), egui::StrokeKind::Outside);
        }
        let g = line(ui, title, theme::strong(13.5), if hot { p.accent } else { p.text }, CARD);
        let s = line(ui, sub, theme::regular(12.5), p.weak, CARD);
        ui.painter().galley(pos2(rect.left(), image.bottom() + 5.0), g, p.text);
        ui.painter().galley(pos2(rect.left(), image.bottom() + 23.0), s, p.weak);
        r.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    fn grid(&mut self, ui: &mut Ui, cards: &[(Page, String, String, Option<String>)], fallback: char) {
        let gap = 18.0;
        let per_row = (((ui.available_width() - 14.0 + gap) / (CARD + gap)) as usize).max(1);
        let rows = cards.len().div_ceil(per_row);
        ui.spacing_mut().item_spacing = vec2(gap, gap);
        let mut go = None;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, CARD + 42.0, rows, |ui, range| {
            for row in range {
                ui.horizontal(|ui| {
                    for (page, title, sub, art) in cards.iter().skip(row * per_row).take(per_row) {
                        if self.card(ui, title, sub, art.as_deref(), fallback).clicked() {
                            go = Some(page.clone());
                        }
                    }
                });
            }
        });
        if let Some(p) = go {
            self.go(p);
        }
    }

    fn library_head(&mut self, ui: &mut Ui, title: &str) -> String {
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).font(theme::strong(28.0)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(egui::TextEdit::singleline(&mut self.library_filter).hint_text("Filtern").desired_width(180.0));
            });
        });
        ui.add_space(8.0);
        self.library_filter.to_lowercase()
    }

    fn albums_page(&mut self, ui: &mut Ui) {
        let f = self.library_head(ui, "Alben");
        let cards: Vec<_> = self
            .albums
            .iter()
            .map(|a| {
                let by = a.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
                (Page::Songs(Source::Album(a.id.clone())), a.name.clone(), by, a.cover.clone())
            })
            .filter(|c| format!("{} {}", c.1, c.2).to_lowercase().contains(&f))
            .collect();
        if cards.is_empty() {
            ui.weak("Keine gespeicherten Alben.");
        }
        self.grid(ui, &cards, icon::RECORD);
    }

    fn artists_page(&mut self, ui: &mut Ui) {
        let f = self.library_head(ui, "Künstler");
        let cards: Vec<_> = self
            .artists
            .iter()
            .filter(|a| a.name.to_lowercase().contains(&f))
            .map(|a| (Page::Artist(a.id.clone(), a.name.clone()), a.name.clone(), String::new(), a.cover.clone()))
            .collect();
        if cards.is_empty() {
            ui.weak("Du folgst noch niemandem.");
        }
        self.grid(ui, &cards, icon::ARTIST);
    }

    fn artist_page(&mut self, ui: &mut Ui, id: &str, name: &str) {
        let info = self.artist.clone();
        let count = info.as_ref().map_or(0, |i| i.1.len());
        let art = info.as_ref().and_then(|i| i.0.cover.clone());
        self.heading(ui, name, &format!("{count} Veröffentlichungen"), art.as_deref());
        ui.add_space(6.0);
        let follows = self.artists.iter().any(|a| a.id == id);
        if ui.button(if follows { "Nicht mehr folgen" } else { "Folgen" }).clicked() {
            let artist = info.as_ref().map(|i| i.0.clone());
            let artist = artist.unwrap_or_else(|| Artist { id: id.to_owned(), name: name.to_owned(), cover: None });
            self.backend.send(Cmd::Follow { artist, on: !follows });
        }
        ui.add_space(10.0);
        if self.empty_note(ui, count == 0, "Keine Alben oder Singles.") {
            return;
        }
        let cards: Vec<_> = info
            .map(|i| i.1)
            .unwrap_or_default()
            .into_iter()
            .map(|a| (Page::Songs(Source::Album(a.id)), a.name, a.year, a.cover))
            .collect();
        self.grid(ui, &cards, icon::RECORD);
    }

    // ---- statistics ---------------------------------------------------------------------------------------

    fn stats_page(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Hörstatistik").font(theme::strong(28.0)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let more = ui.add(IconButton::new(icon::MORE, "Mehr"));
                egui::Popup::menu(&more).show(|ui| {
                    if ui.button("Als CSV speichern").clicked() {
                        self.backend.send(Cmd::ExportStats);
                    }
                    if ui.button("Verlauf löschen …").clicked() {
                        self.dialog = Some(Dialog::ClearHistory);
                    }
                });
                for (name, span) in
                    [("Gesamt", Span::All), ("12 Monate", Span::Year), ("30 Tage", Span::Month), ("7 Tage", Span::Week)]
                {
                    if ui.selectable_label(self.span == span, name).clicked() {
                        self.span = span;
                        self.backend.send(Cmd::Stats(span));
                    }
                }
            });
        });
        ui.add_space(4.0);
        let Some(s) = self.stats.take() else { return };
        if s.ms == 0 {
            ui.weak(if self.settings.record_history {
                "In diesem Zeitraum wurde hier noch nichts gehört. Aufgezeichnet wird nur auf diesem Rechner."
            } else {
                "Die Aufzeichnung ist in den Einstellungen ausgeschaltet."
            });
            self.stats = Some(s);
            return;
        }
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let width = ui.available_width() - 14.0;
            ui.set_max_width(width);
            ui.label(RichText::new(long_time(s.ms)).font(theme::strong(40.0)));
            ui.weak(format!("{} Wiedergaben von {} Songs, {} Künstler", s.plays, s.songs, s.artists));
            ui.add_space(18.0);
            let label =
                if matches!(s.span, Span::Week | Span::Month) { "Hörzeit pro Tag" } else { "Hörzeit pro Monat" };
            ui.label(RichText::new(label).font(theme::strong(15.0)));
            bars(ui, "time", &s.bars, 130.0);
            ui.add_space(18.0);
            let half = (width - 32.0) / 2.0;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 32.0;
                for (title, list) in [("Meistgehörte Songs", &s.top_songs), ("Meistgehörte Künstler", &s.top_artists)]
                {
                    ui.vertical(|ui| {
                        ui.set_width(half);
                        ui.label(RichText::new(title).font(theme::strong(15.0)));
                        ui.add_space(4.0);
                        ranking(ui, &list[..list.len().min(10)]);
                    });
                }
            });
            ui.add_space(18.0);
            ui.label(RichText::new("Hörzeit nach Uhrzeit").font(theme::strong(15.0)));
            let hours: Vec<_> = s.hours.iter().enumerate().map(|(h, ms)| (format!("{h} Uhr"), *ms)).collect();
            bars(ui, "hours", &hours, 90.0);
            ui.add_space(12.0);
        });
        self.stats = Some(s);
    }

    // ---- backups --------------------------------------------------------------------------------------------

    fn backups_page(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Sicherungen").font(theme::strong(28.0)));
        ui.weak("Vor jedem Entfernen, Umsortieren und Löschen merkt sich Groove den alten Stand, je Playlist die letzten zehn.");
        ui.add_space(12.0);
        let Some(list) = &self.backups else { return };
        if list.is_empty() {
            ui.weak("Noch keine Sicherungen.");
        }
        let mut restore = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for b in list {
                ui.horizontal(|ui| {
                    let day = chrono::DateTime::from_timestamp(b.at, 0)
                        .map(|d| d.with_timezone(&chrono::Local).format("%d.%m.%Y, %H:%M").to_string())
                        .unwrap_or_default();
                    ui.vertical(|ui| {
                        ui.set_width((ui.available_width() - 260.0).max(200.0));
                        ui.add(egui::Label::new(RichText::new(&b.playlist).font(theme::strong(14.5))).truncate());
                        ui.weak(format!("{day} · vorher {} Einträge · {}", b.count, b.reason));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(14.0);
                        if ui.button("Als neue Playlist anlegen").clicked() {
                            restore = Some(b.id);
                        }
                    });
                });
                ui.separator();
            }
        });
        if let Some(id) = restore {
            self.backend.send(Cmd::Restore(id));
        }
    }

    // ---- settings ---------------------------------------------------------------------------------------------

    fn settings_page(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui.ctx());
        let web = self.web_ready == Some(true);
        let playback = matches!(self.player, Some(Step::Ready { .. }));
        let before = self.settings.clone();
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.set_max_width(620.0);
            ui.label(RichText::new(if web { "Einstellungen" } else { "Groove einrichten" }).font(theme::strong(28.0)));
            if !web {
                ui.weak("Für Spotify braucht Groove Premium und zwei Dinge: die Bibliothek und die Wiedergabe. Eigene Musik läuft auch ohne.");
            }
            if let Some(why) = self.login_problem.clone() {
                ui.add_space(12.0);
                egui::Frame::new().stroke(Stroke::new(1.0, p.bad)).corner_radius(8).inner_margin(14).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("Die Anmeldung hat nicht geklappt").font(theme::strong(15.0)).color(p.bad));
                    ui.add(egui::Label::new(why).wrap().selectable(true));
                    if !web && ui.button("Noch einmal prüfen").clicked() {
                        self.login_problem = None;
                        self.backend.send(Cmd::Library { fresh: true });
                    }
                });
            }
            section(ui, "Bibliothek und Playlists", web);
            if web {
                let who = self.me.as_ref().map(|m| m.name.clone()).unwrap_or_default();
                ui.label(format!("Angemeldet als {who}."));
                if let Some(at) = self.library_at {
                    let day = chrono::DateTime::from_timestamp(at, 0)
                        .map(|d| d.with_timezone(&chrono::Local).format("%d.%m., %H:%M Uhr").to_string())
                        .unwrap_or_default();
                    ui.weak(format!("Zuletzt von Spotify geladen: {day}. Von selbst fragt Groove höchstens einmal am Tag nach."));
                    if ui.button("Jetzt neu laden").clicked() {
                        self.backend.send(Cmd::Library { fresh: true });
                    }
                }
            } else {
                ui.label("Spotify verlangt dafür eine eigene, kostenlose App-Kennung:");
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.label("1. Im");
                    ui.hyperlink_to("Spotify-Dashboard", "https://developer.spotify.com/dashboard");
                    ui.label("eine App anlegen, Name beliebig, bei der API „Web API“ ankreuzen.");
                });
                ui.horizontal(|ui| {
                    ui.label("2. Als Redirect URI eintragen:");
                    ui.code(WEB_API_REDIRECT);
                    if ui.small_button("Kopieren").clicked() {
                        ui.copy_text(WEB_API_REDIRECT.to_owned());
                    }
                });
                ui.label("3. Die Client-ID der App hier einfügen:");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.client_id).hint_text("Client-ID").desired_width(300.0));
                    let ok = self.client_id.trim().len() == 32;
                    let b = theme::primary(ui, "Bei Spotify anmelden");
                    if ui.add_enabled(ok, b).clicked() {
                        self.settings.client_id = self.client_id.trim().to_owned();
                        self.backend.send(Cmd::LoginWeb(self.settings.client_id.clone()));
                    }
                });
            }
            if self.login_running {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Warte auf die Anmeldung im Browser …");
                });
            }

            self.player_section(ui, web);

            self.music_section(ui);

            ui.add_space(14.0);
            ui.label(RichText::new("Klang").font(theme::strong(16.0)));
            ui.checkbox(&mut self.settings.normalise, "Lautstärke zwischen Songs angleichen");
            ui.horizontal(|ui| {
                ui.label("Zwischenspeicher für Musik");
                for (mb, name) in [(512, "512 MB"), (2048, "2 GB"), (8192, "8 GB")] {
                    ui.radio_value(&mut self.settings.audio_cache_mb, mb, name);
                }
            });

            ui.add_space(14.0);
            ui.label(RichText::new("Aussehen und Verlauf").font(theme::strong(16.0)));
            ui.horizontal(|ui| {
                for (look, name) in [(Look::System, "Wie das System"), (Look::Hell, "Hell"), (Look::Dunkel, "Dunkel")] {
                    if ui.radio_value(&mut self.settings.look, look, name).changed() {
                        ui.ctx().set_theme(preference(look));
                    }
                }
            });
            ui.checkbox(&mut self.settings.record_history, "Hörzeiten auf diesem Rechner aufzeichnen");

            if web || playback {
                ui.add_space(18.0);
                if ui.button("Von Spotify abmelden").clicked() {
                    self.backend.send(Cmd::Logout);
                }
                ui.weak("Entfernt die Anmeldung und den API-Schlüssel von diesem Rechner. Verlauf und Sicherungen bleiben.");
            }
            ui.add_space(18.0);
            ui.label(RichText::new("Leertaste: Pause · Strg/⌘ K: Suche · Strg/⌘ F: Filtern · Strg/⌘ ← →: Song wechseln · Strg/⌘ R: neu laden").color(p.weak).small());
        });
        if self.settings != before {
            self.backend.send(Cmd::Settings(self.settings.clone()));
        }
    }
}

impl App {
    fn music_section(&mut self, ui: &mut Ui) {
        ui.add_space(14.0);
        ui.label(RichText::new("Eigene Musik").font(theme::strong(16.0)));
        let mut drop = None;
        for (i, folder) in self.settings.music.iter().enumerate() {
            ui.horizontal(|ui| {
                if ui.add(IconButton::new(icon::CLOSE, "Ordner nicht mehr verwenden").size(13.0)).clicked() {
                    drop = Some(i);
                }
                ui.add(egui::Label::new(folder.display().to_string()).truncate());
                if !folder.is_dir() {
                    ui.weak("gerade nicht erreichbar");
                }
            });
        }
        if let Some(i) = drop {
            // Only forgets the folder; the files stay where they are.
            self.settings.music.remove(i);
        }
        if ui.button("Ordner hinzufügen …").clicked() {
            self.pick_music();
        }
    }

    fn install_button(&self, ui: &mut Ui, text: &str, main: bool) {
        let clicked = if main { ui.add(theme::primary(ui, text)).clicked() } else { ui.button(text).clicked() };
        if clicked {
            self.backend.send(Cmd::InstallSoloist { trust: false });
        }
    }

    fn player_section(&mut self, ui: &mut Ui, web: bool) {
        let p = theme::palette(ui.ctx());
        let step = self.player.clone().unwrap_or(Step::Starting);
        section(ui, "Wiedergabe", matches!(step, Step::Ready { .. }));
        if self.installing {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Soloist wird von Spotify geladen und geprüft …");
            });
            return;
        }
        match step {
            Step::Missing => {
                ui.label("Den Ton liefert Soloist, Spotifys eigener Player ohne Fenster. Groove lädt ihn direkt von Spotify und startet ihn im Hintergrund.");
                self.install_button(ui, "Soloist installieren", web);
            }
            Step::Expired => {
                ui.label("Diese Version von Soloist ist abgelaufen. Spotify begrenzt jede auf 90 Tage.");
                self.install_button(ui, "Soloist aktualisieren", true);
            }
            Step::NeedsKey => {
                ui.label("Soloist braucht einmalig einen eigenen API-Schlüssel. Das ist nicht die Client-ID von oben.");
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.label("1. Auf der Seite");
                    ui.hyperlink_to("Soloist API Key", KEY_PAGE);
                    ui.label("einen Schlüssel erzeugen und kopieren.");
                });
                ui.label("2. Hier einfügen. Groove reicht ihn an Soloist weiter und speichert ihn selbst nicht:");
                ui.horizontal(|ui| {
                    let field = egui::TextEdit::singleline(&mut self.api_key).password(true).hint_text("API-Schlüssel");
                    ui.add(field.desired_width(300.0));
                    let b = theme::primary(ui, "Speichern");
                    if ui.add_enabled(!self.api_key.trim().is_empty(), b).clicked() {
                        let key = std::mem::take(&mut self.api_key);
                        self.control(Control::Key(key));
                    }
                });
            }
            Step::Starting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Soloist startet …");
                });
            }
            Step::Pairing => {
                ui.label("Jetzt noch einmalig verbinden:");
                ui.label("1. Die Spotify-App öffnen, auf diesem Rechner oder auf dem Handy im selben WLAN.");
                ui.label("2. Dort bei den Geräten „Groove“ auswählen und kurz einen Song starten.");
                ui.weak("Danach wird die Spotify-App nicht mehr gebraucht. Taucht „Groove“ nicht auf: VPN auf beiden Geräten ausschalten, Docker, Podman und Ähnliches beenden, Firewall und die Freigabe für das lokale Netzwerk prüfen.");
                if ui.button("Anderen API-Schlüssel eingeben").clicked() {
                    self.player = Some(Step::NeedsKey);
                }
            }
            Step::Ready { days_left } => {
                ui.label("Groove spielt über Soloist, die Spotify-App muss nicht laufen.");
                if let Some(d) = days_left {
                    let days = if d == 1 { "1 Tag".to_owned() } else { format!("{} Tage", d.max(0)) };
                    let color = if d <= 10 { p.bad } else { p.weak };
                    ui.label(RichText::new(format!("Diese Version läuft noch {days}.")).color(color));
                }
                ui.horizontal(|ui| {
                    self.install_button(ui, "Soloist aktualisieren", days_left.is_some_and(|d| d <= 10));
                    if ui
                        .button("Neu starten")
                        .on_hover_text("Hilft zum Beispiel nach einem Wechsel des Kopfhörers")
                        .clicked()
                    {
                        self.control(Control::Restart);
                    }
                });
            }
            Step::Failed(why) => {
                ui.label(RichText::new("Soloist läuft nicht:").color(p.bad));
                ui.add(egui::Label::new(why).wrap().selectable(true));
                ui.horizontal(|ui| {
                    if ui.add(theme::primary(ui, "Noch einmal starten")).clicked() {
                        self.control(Control::Restart);
                    }
                    if ui.button("Anderen API-Schlüssel eingeben").clicked() {
                        self.player = Some(Step::NeedsKey);
                    }
                    self.install_button(ui, "Soloist aktualisieren", false);
                });
            }
        }
    }
}

fn section(ui: &mut Ui, title: &str, ready: bool) {
    let p = theme::palette(ui.ctx());
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).font(theme::strong(16.0)));
        let (text, color) = if ready { ("bereit", p.accent) } else { ("noch nicht eingerichtet", p.weak) };
        ui.label(RichText::new(text).color(color));
    });
}

/// Bars with a hover readout; the tallest one is labelled, and so are a few positions on the axis.
fn bars(ui: &mut Ui, id: &str, data: &[(String, u64)], height: f32) {
    let p = theme::palette(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height + 36.0), Sense::hover());
    let plot = Rect::from_min_max(rect.min + vec2(0.0, 18.0), pos2(rect.right(), rect.bottom() - 18.0));
    let max = data.iter().map(|d| d.1).max().unwrap_or(0).max(1);
    let peak = data.iter().position(|d| d.1 == max);
    let step = plot.width() / data.len().max(1) as f32;
    let wide = (step - 2.0).clamp(1.0, 40.0);
    let every = (56.0 / step).ceil().max(1.0) as usize;
    for (i, (label, v)) in data.iter().enumerate() {
        let x = plot.left() + (i as f32 + 0.5) * step;
        let slot = Rect::from_center_size(pos2(x, rect.center().y), vec2(step, rect.height()));
        let r = ui.interact(slot, ui.scope_id().with((id, i)), Sense::hover());
        let h = plot.height() * *v as f32 / max as f32;
        let h = if *v > 0 { h.max(2.0) } else { 0.0 };
        let bar = Rect::from_min_max(pos2(x - wide / 2.0, plot.bottom() - h), pos2(x + wide / 2.0, plot.bottom()));
        let round = egui::CornerRadius { nw: 3, ne: 3, sw: 0, se: 0 };
        ui.painter().rect_filled(bar, round, if r.hovered() { p.text } else { p.accent });
        if peak == Some(i) {
            let g = line(ui, &long_time(*v), theme::regular(12.0), p.weak, 120.0);
            let gx = (x - g.size().x / 2.0).clamp(plot.left(), plot.right() - g.size().x);
            ui.painter().galley(pos2(gx, bar.top() - 17.0), g, p.weak);
        }
        if i % every == 0 {
            let g = line(ui, label, theme::regular(11.5), p.weak, 80.0);
            let gx = (x - g.size().x / 2.0).clamp(plot.left(), plot.right() - g.size().x);
            ui.painter().galley(pos2(gx, plot.bottom() + 4.0), g, p.weak);
        }
        r.on_hover_text(format!("{label}: {}", long_time(*v)));
    }
    ui.painter().hline(plot.x_range(), plot.bottom(), Stroke::new(1.0, p.line));
}

fn ranking(ui: &mut Ui, list: &[Ranked]) {
    let p = theme::palette(ui.ctx());
    ui.spacing_mut().item_spacing.y = 2.0;
    for (i, r) in list.iter().enumerate() {
        let tall = if r.detail.is_empty() { 28.0 } else { 40.0 };
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), tall), Sense::hover());
        let y = rect.center().y;
        ui.painter().text(pos2(rect.left() + 18.0, y), egui::Align2::RIGHT_CENTER, i + 1, theme::regular(13.0), p.weak);
        let plays = if r.plays == 1 { "1-mal".to_owned() } else { format!("{}-mal", r.plays) };
        let n =
            ui.painter().text(pos2(rect.right(), y), egui::Align2::RIGHT_CENTER, plays, theme::regular(13.0), p.weak);
        let width = n.left() - rect.left() - 42.0;
        let g = line(ui, &r.name, theme::regular(14.0), p.text, width);
        let x = rect.left() + 28.0;
        if r.detail.is_empty() {
            ui.painter().galley(pos2(x, y - g.size().y / 2.0), g, p.text);
        } else {
            let d = line(ui, &r.detail, theme::regular(12.5), p.weak, width);
            ui.painter().galley(pos2(x, y - g.size().y + 1.0), g, p.text);
            ui.painter().galley(pos2(x, y + 1.0), d, p.weak);
        }
    }
}
