//! The song table: sorting, filtering, selecting and dragging.

use super::theme::{self, icon};
use crate::model::{Kind, Track, clock};
use eframe::egui::{self, Align2, Key, Modifiers, Rect, Sense, Stroke, Ui, pos2, vec2};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::sync::Arc;

const ROW: f32 = 42.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Column {
    Title,
    Artist,
    Album,
    Added,
    Length,
}

#[derive(Default)]
pub struct SongList {
    pub tracks: Vec<Arc<Track>>,
    pub filter: String,
    pub sort: Option<(Column, bool)>,
    pub selected: BTreeSet<usize>,
    /// Rows may be dragged to a new place (own playlist, fully loaded).
    pub movable: bool,
    pub removable: bool,
    anchor: Option<usize>,
    /// Visible rows as indices into `tracks`.
    rows: Vec<usize>,
    dirty: bool,
    scroll_to: Option<usize>,
}

/// What the user asked for; indices refer to `tracks`.
pub enum Ask {
    Play(usize),
    Enqueue,
    Remove,
    Move { before: usize },
    AddTo { id: String, name: String },
    AddToNew,
    Like,
    OpenAlbum(String),
    OpenArtist(String, String),
}

/// Payload while dragging songs, e.g. onto a playlist in the side bar.
pub struct Dragged;

pub struct Target {
    pub id: String,
    pub name: String,
}

impl SongList {
    pub fn set(&mut self, tracks: Vec<Arc<Track>>) {
        self.tracks = tracks;
        self.selected.clear();
        self.anchor = None;
        self.dirty = true;
    }

    pub fn extend(&mut self, tracks: Vec<Arc<Track>>) {
        self.tracks.extend(tracks);
        self.dirty = true;
    }

    pub fn select(&mut self, rows: impl IntoIterator<Item = usize>) {
        self.selected = rows.into_iter().collect();
        self.filter.clear();
        self.dirty = true;
        self.scroll_to = self.selected.first().copied();
    }

    pub fn picked(&self) -> Vec<Arc<Track>> {
        // In the order in which they are shown.
        self.rows.iter().filter(|i| self.selected.contains(i)).map(|&i| self.tracks[i].clone()).collect()
    }

    /// Everything visible, in display order: this is what "play" plays.
    pub fn shown(&self) -> Vec<Arc<Track>> {
        self.rows.iter().map(|&i| self.tracks[i].clone()).collect()
    }

    pub fn position(&self, index: usize) -> Option<usize> {
        self.rows.iter().position(|&i| i == index)
    }

    pub fn sorted_order(&self) -> Option<Vec<usize>> {
        self.sort.map(|_| self.order(|_| true))
    }

    fn order(&self, keep: impl Fn(&Track) -> bool) -> Vec<usize> {
        let mut rows: Vec<usize> = (0..self.tracks.len()).filter(|&i| keep(&self.tracks[i])).collect();
        if let Some((column, ascending)) = self.sort {
            // Artist and album sorts fall back to the album, then keep the original order.
            let key = |t: &Track| -> (String, String) {
                match column {
                    Column::Title => (sort_text(&t.name), String::new()),
                    Column::Artist => (sort_text(&t.artist_line()), sort_text(&t.album.name)),
                    Column::Album => (sort_text(&t.album.name), String::new()),
                    Column::Added => (t.added_at.clone().unwrap_or_default(), String::new()),
                    Column::Length => (format!("{:010}", t.duration_ms), String::new()),
                }
            };
            let mut keyed: Vec<_> = rows.iter().map(|&i| (key(&self.tracks[i]), i)).collect();
            keyed.sort_by(|a, b| {
                let o = a.0.cmp(&b.0);
                let o = if ascending { o } else { o.reverse() };
                if o == Ordering::Equal { a.1.cmp(&b.1) } else { o }
            });
            rows = keyed.into_iter().map(|k| k.1).collect();
        }
        rows
    }

    pub fn update(&mut self) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        let words: Vec<String> = self.filter.to_lowercase().split_whitespace().map(str::to_owned).collect();
        self.rows = self.order(|t| {
            if words.is_empty() {
                return true;
            }
            let hay = format!("{} {} {}", t.name, t.artist_line(), t.album.name).to_lowercase();
            words.iter().all(|w| hay.contains(w))
        });
    }

    pub fn touch(&mut self) {
        self.dirty = true;
    }

    fn click(&mut self, row: usize, m: Modifiers) {
        let index = self.rows[row];
        if m.shift
            && let Some(a) = self.anchor.and_then(|a| self.position(a))
        {
            let (from, to) = (a.min(row), a.max(row));
            if !m.command {
                self.selected.clear();
            }
            self.selected.extend(&self.rows[from..=to]);
            return;
        }
        if m.command {
            if !self.selected.remove(&index) {
                self.selected.insert(index);
            }
        } else {
            self.selected = [index].into();
        }
        self.anchor = Some(index);
    }

    fn keys(&mut self, ui: &Ui, asks: &mut Vec<Ask>) {
        if ui.ctx().text_edit_focused() || self.rows.is_empty() {
            return;
        }
        let (all, esc, enter, del, up, down) = ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::COMMAND, Key::A),
                i.key_pressed(Key::Escape),
                i.key_pressed(Key::Enter),
                i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace),
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
            )
        });
        if all {
            self.selected = self.rows.iter().copied().collect();
        }
        if esc {
            self.selected.clear();
        }
        if enter && let Some(&i) = self.selected.first() {
            asks.push(Ask::Play(i));
        }
        if del && self.removable && !self.selected.is_empty() {
            asks.push(Ask::Remove);
        }
        if up || down {
            let here = self.anchor.and_then(|a| self.position(a));
            let next = match here {
                None => 0,
                Some(h) if up => h.saturating_sub(1),
                Some(h) => (h + 1).min(self.rows.len() - 1),
            };
            let index = self.rows[next];
            self.selected = [index].into();
            self.anchor = Some(index);
            self.scroll_to = Some(index);
        }
    }

    pub fn show(&mut self, ui: &mut Ui, playing: Option<&str>, targets: &[Target]) -> Vec<Ask> {
        self.update();
        let mut asks = Vec::new();
        self.keys(ui, &mut asks);
        let width = ui.available_width() - 14.0;
        let has_dates = self.tracks.iter().any(|t| t.added_at.is_some());
        let cols = Cols::new(width, has_dates);
        self.header(ui, &cols, width);

        let mut scroll = egui::ScrollArea::vertical().auto_shrink(false);
        if let Some(row) = self.scroll_to.take().and_then(|i| self.position(i)) {
            let id = ui.scope_id().with("height");
            let height: f32 = ui.data(|d| d.get_temp(id)).unwrap_or(400.0);
            let offset: f32 = ui.data(|d| d.get_temp(id.with("offset"))).unwrap_or(0.0);
            let y = row as f32 * ROW;
            if y < offset || y + ROW > offset + height {
                scroll = scroll.vertical_scroll_offset((y - height / 3.0).max(0.0));
            }
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        let out = scroll.show_rows(ui, ROW, self.rows.len(), |ui, range| {
            let first = range.start;
            for row in range {
                self.row(ui, row, &cols, width, playing, targets, &mut asks);
            }
            self.drop_zone(ui, first, width, &mut asks);
        });
        let id = ui.scope_id().with("height");
        ui.data_mut(|d| {
            d.insert_temp(id, out.inner_rect.height());
            d.insert_temp(id.with("offset"), out.state.clamped_offset().y);
        });
        asks
    }

    fn header(&mut self, ui: &mut Ui, cols: &Cols, width: f32) {
        let p = theme::palette(ui.ctx());
        let (rect, _) = ui.allocate_exact_size(vec2(width, 26.0), Sense::hover());
        let mut label = |ui: &mut Ui, x: f32, text: &str, column: Column, right: bool| -> f32 {
            let active = self.sort.filter(|s| s.0 == column);
            let color = if active.is_some() { p.accent } else { p.weak };
            let arrow = match active {
                Some((_, true)) => " ↑",
                Some((_, false)) => " ↓",
                None => "",
            };
            let g = theme::line(ui, &format!("{text}{arrow}"), theme::regular(12.5), color, 160.0);
            let x = if right { x - g.size().x } else { x };
            let hit = Rect::from_min_size(pos2(rect.left() + x, rect.top()), vec2(g.size().x, rect.height()));
            let r = ui.interact(hit.expand2(vec2(4.0, 0.0)), ui.scope_id().with(("sort", text)), Sense::click());
            r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Nach {text} sortieren")));
            let y = rect.center().y - g.size().y / 2.0;
            let end = x + g.size().x;
            ui.painter().galley(pos2(hit.left(), y), g, color);
            if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                // Up, down, back to the original order.
                self.sort = match active {
                    None => Some((column, true)),
                    Some((_, true)) => Some((column, false)),
                    Some((_, false)) => None,
                };
                self.dirty = true;
            }
            end
        };
        let x = label(ui, cols.title, "Titel", Column::Title, false);
        label(ui, x + 14.0, "Künstler", Column::Artist, false);
        if let Some(x) = cols.album {
            label(ui, x, "Album", Column::Album, false);
        }
        if let Some(x) = cols.added {
            label(ui, x, "Hinzugefügt", Column::Added, false);
        }
        label(ui, cols.length, "Länge", Column::Length, true);
        ui.painter().hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, p.line));
        self.update();
    }

    #[allow(clippy::too_many_arguments)]
    fn row(
        &mut self,
        ui: &mut Ui,
        row: usize,
        cols: &Cols,
        width: f32,
        playing: Option<&str>,
        targets: &[Target],
        asks: &mut Vec<Ask>,
    ) {
        let p = theme::palette(ui.ctx());
        let index = self.rows[row];
        let t = self.tracks[index].clone();
        let (rect, _) = ui.allocate_exact_size(vec2(width, ROW), Sense::hover());
        let r = ui.interact(rect, ui.scope_id().with(("row", index)), Sense::click_and_drag());
        let selected = self.selected.contains(&index);
        r.widget_info(|| {
            let text = format!("{}, {}, {}", t.name, t.artist_line(), clock(t.duration_ms.into()));
            egui::WidgetInfo::selected(egui::Role::ListBoxOption, true, selected, text)
        });

        if r.drag_started() {
            if !selected {
                self.selected = [index].into();
                self.anchor = Some(index);
            }
            egui::DragAndDrop::set_payload(ui.ctx(), Dragged);
        }
        if r.clicked() {
            self.click(row, ui.input(|i| i.modifiers));
        }
        if r.double_clicked() && t.playable() {
            asks.push(Ask::Play(index));
        }
        if r.secondary_clicked() && !selected {
            self.click(row, Modifiers::NONE);
        }

        let is_current = playing == Some(t.uri.as_str());
        if selected {
            ui.painter().rect_filled(rect, 5.0, p.selected);
        } else if r.hovered() {
            ui.painter().rect_filled(rect, 5.0, p.raised);
        }
        let (main, weak) = match (is_current, t.playable()) {
            (true, _) => (p.accent, p.accent),
            (_, true) => (p.text, p.weak),
            _ => (p.weak, p.weak),
        };
        let mid = rect.center().y;
        let number = pos2(rect.left() + 34.0, mid);
        if is_current {
            theme::paint_icon(ui, pos2(rect.left() + 26.0, mid), icon::PLAY, 13.0, true, p.accent);
        } else {
            ui.painter().text(number, Align2::RIGHT_CENTER, index + 1, theme::regular(12.5), p.weak);
        }
        let cell = |ui: &Ui, x: f32, y: f32, text: &str, size: f32, color, w: f32| {
            let g = theme::line(ui, text, theme::regular(size), color, w);
            ui.painter().galley(pos2(rect.left() + x, y - g.size().y / 2.0), g, color);
        };
        let second = match t.kind {
            Kind::Track | Kind::File => t.artist_line(),
            Kind::Local => format!("{} · lokale Datei, hier nicht abspielbar", t.artist_line()),
            Kind::Episode => "Podcast-Folge, wird übersprungen".into(),
            Kind::Missing => "Spotify liefert dazu nichts mehr".into(),
        };
        cell(ui, cols.title, mid - 8.5, &t.name, 14.0, main, cols.title_width);
        cell(ui, cols.title, mid + 9.0, &second, 12.5, weak, cols.title_width);
        if let Some(x) = cols.album {
            cell(ui, x, mid, &t.album.name, 13.0, weak, cols.album_width);
        }
        if let Some(x) = cols.added {
            cell(ui, x, mid, &day(t.added_at.as_deref()), 13.0, weak, 84.0);
        }
        let at = pos2(rect.left() + cols.length, mid);
        ui.painter().text(at, Align2::RIGHT_CENTER, clock(t.duration_ms.into()), theme::regular(13.0), weak);

        r.context_menu(|ui| self.menu(ui, index, &t, targets, asks));
    }

    fn menu(&self, ui: &mut Ui, index: usize, t: &Track, targets: &[Target], asks: &mut Vec<Ask>) {
        ui.set_min_width(200.0);
        if t.playable() && ui.button("Ab hier abspielen").clicked() {
            asks.push(Ask::Play(index));
        }
        if ui.button("Einreihen").clicked() {
            asks.push(Ask::Enqueue);
        }
        if t.kind == Kind::File {
            return;
        }
        ui.menu_button("Zu Playlist hinzufügen", |ui| add_menu(ui, targets, asks));
        if ui.button("Zu Lieblingssongs").clicked() {
            asks.push(Ask::Like);
        }
        ui.separator();
        if !t.album.id.is_empty() && ui.button("Album öffnen").clicked() {
            asks.push(Ask::OpenAlbum(t.album.id.clone()));
        }
        for a in t.artists.iter().filter(|a| !a.id.is_empty()).take(4) {
            if ui.button(format!("{} öffnen", a.name)).clicked() {
                asks.push(Ask::OpenArtist(a.id.clone(), a.name.clone()));
            }
        }
        if self.removable {
            ui.separator();
            let text = if self.selected.len() > 1 {
                format!("{} Songs entfernen", self.selected.len())
            } else {
                "Entfernen".into()
            };
            if ui.button(text).clicked() {
                asks.push(Ask::Remove);
            }
        }
    }

    /// Shows where dragged rows would land and scrolls near the edges.
    fn drop_zone(&mut self, ui: &mut Ui, first: usize, width: f32, asks: &mut Vec<Ask>) {
        let dragging = egui::DragAndDrop::has_payload_of_type::<Dragged>(ui.ctx());
        let clip = ui.clip_rect();
        let pointer = ui.input(|i| i.pointer.latest_pos());
        let usable = self.movable && self.sort.is_none() && self.filter.is_empty();
        let Some(at) = pointer.filter(|p| dragging && usable && clip.contains(*p)) else {
            return;
        };
        // Distance from the top of the first rendered row, whose number is `first`.
        let top = ui.max_rect().top();
        let before = (first as f32 + (at.y - top) / ROW).round().max(0.0) as usize;
        let before = before.min(self.rows.len());
        let p = theme::palette(ui.ctx());
        let y = top + (before as f32 - first as f32) * ROW;
        let x = ui.max_rect().left();
        ui.painter().hline(x..=x + width, y, Stroke::new(2.0, p.accent));
        let edge = 36.0;
        let push = if at.y < clip.top() + edge {
            8.0
        } else if at.y > clip.bottom() - edge {
            -8.0
        } else {
            0.0
        };
        if push != 0.0 {
            ui.scroll_with_delta(vec2(0.0, push));
            ui.ctx().request_repaint();
        }
        if ui.input(|i| i.pointer.any_released()) {
            egui::DragAndDrop::clear_payload(ui.ctx());
            asks.push(Ask::Move { before });
        }
    }
}

pub fn add_menu(ui: &mut Ui, targets: &[Target], asks: &mut Vec<Ask>) {
    ui.set_min_width(220.0);
    if ui.button("Neue Playlist …").clicked() {
        asks.push(Ask::AddToNew);
        ui.close();
    }
    ui.separator();
    egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
        for t in targets {
            if ui.add(egui::Button::new(&t.name).truncate()).clicked() {
                asks.push(Ask::AddTo { id: t.id.clone(), name: t.name.clone() });
                ui.close();
            }
        }
    });
}

struct Cols {
    title: f32,
    title_width: f32,
    album: Option<f32>,
    album_width: f32,
    added: Option<f32>,
    length: f32,
}

impl Cols {
    fn new(width: f32, dates: bool) -> Self {
        let title = 48.0;
        let length = width - 10.0;
        let mut right = length - 56.0;
        let added = (dates && width > 620.0).then(|| {
            right -= 96.0;
            right + 6.0
        });
        let (mut album, mut album_width) = (None, 0.0);
        if width > 520.0 {
            album_width = (right - title) * 0.38;
            album = Some(right - album_width);
            right -= album_width + 16.0;
            album_width -= 12.0;
        }
        Cols { title, title_width: right - title, album, album_width, added, length }
    }
}

/// Ignores case and a leading article, and files umlauts next to their base letter.
fn sort_text(s: &str) -> String {
    let s = s.to_lowercase();
    let s = ["the ", "der ", "die ", "das "].iter().find_map(|a| s.strip_prefix(a)).unwrap_or(&s);
    s.chars()
        .map(|c| match c {
            'ä' | 'á' | 'à' | 'â' | 'å' => 'a',
            'ö' | 'ó' | 'ò' | 'ô' | 'ø' => 'o',
            'ü' | 'ú' | 'ù' | 'û' => 'u',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            c => c,
        })
        .collect()
}

fn day(iso: Option<&str>) -> String {
    let Some(d) = iso.and_then(|s| s.get(..10)) else { return String::new() };
    let mut p = d.split('-');
    match (p.next(), p.next(), p.next()) {
        (Some(y), Some(m), Some(d)) => format!("{d}.{m}.{y}"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(names: &[&str]) -> SongList {
        let mut l = SongList::default();
        l.set(
            names
                .iter()
                .map(|n| Arc::new(Track { name: n.to_string(), uri: n.to_string(), ..Default::default() }))
                .collect(),
        );
        l.update();
        l
    }

    #[test]
    fn sorts_like_a_person_would() {
        let mut l = list(&["Zug", "The Boat", "Ärger", "apfel"]);
        l.sort = Some((Column::Title, true));
        assert_eq!(l.sorted_order().unwrap(), [3, 2, 1, 0]);
        l.sort = Some((Column::Title, false));
        assert_eq!(l.sorted_order().unwrap(), [0, 1, 2, 3]);
    }

    #[test]
    fn filter_needs_every_word() {
        let mut l = list(&["Rote Tür", "Rote Bank", "Tür"]);
        l.filter = "tür rot".into();
        l.touch();
        l.update();
        assert_eq!(l.rows, [0]);
    }

    #[test]
    fn shift_selects_what_is_visible_in_between() {
        let mut l = list(&["c", "b", "a", "d"]);
        l.sort = Some((Column::Title, true));
        l.touch();
        l.update();
        l.click(0, Modifiers::NONE);
        l.click(2, Modifiers::SHIFT);
        assert_eq!(l.selected, [0, 1, 2].into());
        l.click(1, Modifiers::COMMAND);
        assert_eq!(l.selected, [0, 2].into());
        assert_eq!(l.picked().iter().map(|t| t.name.as_str()).collect::<String>(), "ac");
    }
}
