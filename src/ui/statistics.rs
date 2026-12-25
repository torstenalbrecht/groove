//! The statistics page.

use super::theme::{self, IconButton, icon, line};
use super::{App, Dialog, Tab};
use crate::backend::Cmd;
use crate::model::{clock, long_time};
use crate::stats::{Detail, Focus, Ranked, Span, Stats, local_day};
use eframe::egui::{self, Align, Layout, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};

type ToFocus = fn(&Ranked) -> Focus;

const PRIVACY_PAGE: &str = "https://www.spotify.com/account/privacy/";
const WEEKDAYS: [&str; 7] = ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"];

impl App {
    pub(super) fn stats_page(&mut self, ui: &mut Ui) {
        if let Some(d) = self.detail.take() {
            if self.detail_page(ui, &d) && self.detail.is_none() {
                self.detail = Some(d);
            }
            return;
        }
        let Some(s) = self.stats.take() else {
            ui.spinner();
            return;
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new("Hörstatistik").font(theme::strong(28.0)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let more = ui.add(IconButton::new(icon::MORE, "Mehr"));
                egui::Popup::menu(&more).show(|ui| {
                    if ui.button("Export einlesen …").clicked() {
                        self.pick_import();
                    }
                    if ui.button("Als CSV speichern").clicked() {
                        self.backend.send(Cmd::ExportStats);
                    }
                    if ui.button("Verlauf löschen …").clicked() {
                        self.dialog = Some(Dialog::ClearHistory);
                    }
                });
                if self.importing {
                    ui.weak("Lese Export …");
                    ui.spinner();
                }
            });
        });
        ui.horizontal(|ui| {
            for (tab, name) in [
                (Tab::Overview, "Überblick"),
                (Tab::Songs, "Songs"),
                (Tab::Artists, "Künstler"),
                (Tab::Albums, "Alben"),
                (Tab::History, "Verlauf"),
            ] {
                ui.selectable_value(&mut self.tab, tab, name);
            }
            if self.tab != Tab::History {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| self.span_choice(ui, &s.years));
            }
        });
        ui.add_space(8.0);
        if self.tab == Tab::History {
            self.history_tab(ui);
        } else if s.years.is_empty() {
            ui.add_space(16.0);
            ui.label("Noch nichts gehört. Mit deinem Export von Spotify ist die ganze Vergangenheit sofort da.");
            self.import_hint(ui);
        } else if s.ms == 0 {
            ui.weak("In diesem Zeitraum wurde nichts gehört.");
        } else {
            match self.tab {
                Tab::Overview => self.overview(ui, &s),
                Tab::Songs => {
                    ui.horizontal(|ui| {
                        ui.weak(format!("{} verschiedene Songs", s.songs));
                        let tracks = Self::ranked_tracks(&s.top_songs[..s.top_songs.len().min(50)]);
                        let b = egui::Button::new(format!("Top {} als Playlist speichern …", tracks.len()));
                        if self.web_ready == Some(true) && !tracks.is_empty() && ui.add(b).clicked() {
                            let name = format!("Meistgehört, {}", span_name(s.span));
                            self.dialog = Some(Dialog::NewPlaylist { name, tracks });
                        }
                    });
                    self.top_list(ui, &s.top_songs, song);
                }
                Tab::Artists => {
                    ui.weak(format!("{} verschiedene Künstler", s.artists));
                    self.top_list(ui, &s.top_artists, artist);
                }
                Tab::Albums => {
                    if s.top_albums.is_empty() {
                        ui.weak("Der kurze Export von Spotify enthält keine Alben, der ausführliche schon.");
                    }
                    self.top_list(ui, &s.top_albums, album);
                }
                Tab::History => {}
            }
        }
        // A new period may have been requested meanwhile, but its numbers come as an event.
        self.stats = Some(s);
    }

    fn span_choice(&mut self, ui: &mut Ui, years: &[i32]) {
        let old = self.span;
        let year = if let Span::In(y) = old { Some(y) } else { None };
        egui::ComboBox::from_id_salt("year")
            .width(84.0)
            .selected_text(year.map_or("Jahr".to_owned(), |y| y.to_string()))
            .show_ui(ui, |ui| {
                for y in years {
                    ui.selectable_value(&mut self.span, Span::In(*y), y.to_string());
                }
            });
        for (name, span) in
            [("Gesamt", Span::All), ("12 Monate", Span::Year), ("30 Tage", Span::Month), ("7 Tage", Span::Week)]
        {
            ui.selectable_value(&mut self.span, span, name);
        }
        if self.span != old {
            self.backend.send(Cmd::Stats(self.span));
        }
    }

    fn focus(&mut self, f: Focus) {
        self.backend.send(Cmd::Detail(f));
    }

    fn top_list(&mut self, ui: &mut Ui, list: &[Ranked], focus: ToFocus) {
        ui.add_space(4.0);
        egui::ScrollArea::vertical().id_salt(self.tab as u8).auto_shrink(false).show(ui, |ui| {
            ui.set_max_width((ui.available_width() - 14.0).min(760.0));
            if let Some(r) = ranking(ui, list, true) {
                self.focus(focus(r));
            }
        });
    }

    fn overview(&mut self, ui: &mut Ui, s: &Stats) {
        egui::ScrollArea::vertical().id_salt("overview").auto_shrink(false).show(ui, |ui| {
            let width = ui.available_width() - 14.0;
            ui.set_max_width(width);
            ui.label(RichText::new(long_time(s.ms)).font(theme::strong(40.0)));
            let mut facts = format!("{} Wiedergaben von {} Songs, {} Künstler", s.plays, s.songs, s.artists);
            if let Some(n) = s.discovered.filter(|n| *n > 0) {
                facts += &format!(", davon {n} neu entdeckt");
            }
            ui.weak(facts);
            if let Some(before) = s.before {
                let change = (s.ms as f64 / before as f64 - 1.0) * 100.0;
                let word = if change >= 0.0 { "mehr" } else { "weniger" };
                ui.weak(format!("{:.0} % {word} als im gleich langen Zeitraum davor", change.abs()));
            }
            ui.add_space(18.0);
            strong(ui, &format!("Hörzeit pro {}", s.unit));
            bars(ui, "time", &s.bars, 130.0);
            ui.add_space(18.0);
            let third = (width - 56.0) / 3.0;
            let mut go = None;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 28.0;
                let lists: [(&str, &[Ranked], ToFocus); 3] = [
                    ("Songs", &s.top_songs, song),
                    ("Künstler", &s.top_artists, artist),
                    ("Alben", &s.top_albums, album),
                ];
                for (title, list, focus) in lists {
                    ui.vertical(|ui| {
                        ui.set_width(third);
                        strong(ui, title);
                        if let Some(r) = ranking(ui, &list[..list.len().min(10)], false) {
                            go = Some(focus(r));
                        }
                    });
                }
            });
            if let Some(f) = go {
                self.focus(f);
            }
            ui.add_space(18.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 28.0;
                ui.vertical(|ui| {
                    ui.set_width(width * 0.64);
                    strong(ui, "Nach Uhrzeit");
                    let hours: Vec<_> = s.hours.iter().enumerate().map(|(h, ms)| (format!("{h} Uhr"), *ms)).collect();
                    bars(ui, "hours", &hours, 90.0);
                });
                ui.vertical(|ui| {
                    ui.set_width(width * 0.36 - 28.0);
                    strong(ui, "Nach Wochentag");
                    let days: Vec<_> = WEEKDAYS.iter().zip(s.weekdays).map(|(d, ms)| (d.to_string(), ms)).collect();
                    bars(ui, "days", &days, 90.0);
                });
            });
            ui.add_space(18.0);
            strong(ui, "Rekorde in diesem Zeitraum");
            egui::Grid::new("records").num_columns(2).spacing(vec2(24.0, 6.0)).show(ui, |ui| {
                let mut row = |name: &str, value: String| {
                    ui.weak(name);
                    ui.label(value);
                    ui.end_row();
                };
                if let Some((day, ms)) = s.best_day {
                    row("Tag mit der meisten Musik", format!("{}, {}", day.format("%d.%m.%Y"), long_time(ms)));
                }
                if let Some((at, ms)) = s.session {
                    row("Längste Zeit am Stück", format!("{}, {}", long_time(ms), moment(at)));
                }
                let days = if s.streak == 1 { "1 Tag".to_owned() } else { format!("{} Tage", s.streak) };
                row("Tage in Folge mit Musik", days);
            });
            ui.add_space(12.0);
        });
    }

    fn history_tab(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui.ctx());
        let field = egui::TextEdit::singleline(&mut self.history_search).hint_text("Verlauf durchsuchen");
        if ui.add(field.desired_width(280.0)).changed() {
            self.backend.send(Cmd::History(self.history_search.clone()));
        }
        ui.add_space(6.0);
        if self.history.is_empty() {
            ui.weak("Keine Einträge.");
            return;
        }
        let mut go = None;
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, 30.0, self.history.len(), |ui, range| {
            for h in &self.history[range] {
                let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width() - 14.0, 30.0), Sense::click());
                r.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{}, {}", h.name, h.artist))
                });
                if r.hovered() {
                    ui.painter().rect_filled(rect, 5.0, p.raised);
                }
                let y = rect.center().y;
                let cell = |x: f32, text: &str, color, width: f32| {
                    let g = line(ui, text, theme::regular(13.5), color, width);
                    ui.painter().galley(pos2(rect.left() + x, y - g.size().y / 2.0), g, color);
                };
                let rest = rect.width() - 150.0 - 70.0;
                cell(6.0, &moment(h.at), p.weak, 140.0);
                cell(150.0, &h.name, p.text, rest * 0.55 - 12.0);
                cell(150.0 + rest * 0.55, &h.artist, p.weak, rest * 0.45 - 12.0);
                let at = pos2(rect.right() - 6.0, y);
                ui.painter().text(at, egui::Align2::RIGHT_CENTER, clock(h.ms), theme::regular(13.0), p.weak);
                if r.clicked() {
                    // The first artist identifies the song; names rarely contain a comma.
                    let artist = h.artist.split(", ").next().unwrap_or_default().to_owned();
                    go = Some(Focus::Song { name: h.name.clone(), artist });
                }
                r.on_hover_text(if h.foreign {
                    "Aus dem Export oder von einem anderen Gerät"
                } else {
                    "In Groove gehört"
                });
            }
        });
        if let Some(f) = go {
            self.focus(f);
        }
    }

    /// False if the user wants to leave.
    fn detail_page(&mut self, ui: &mut Ui, d: &Detail) -> bool {
        let mut stay = true;
        let (kind, name, by) = match &d.focus {
            Focus::Song { name, artist } => ("Song", name, Some(artist)),
            Focus::Album { name, artist } => ("Album", name, Some(artist)),
            Focus::Artist(name) => ("Künstler", name, None),
        };
        let mut go = None;
        if ui.button("Zurück zur Statistik").clicked() {
            stay = false;
        }
        ui.add_space(8.0);
        let color = theme::palette(ui.ctx()).text;
        let title = line(ui, name, theme::strong(28.0), color, ui.available_width());
        ui.label(title);
        ui.horizontal(|ui| {
            ui.weak(kind);
            if let Some(a) = by.filter(|a| !a.is_empty())
                && ui.link(a).clicked()
            {
                go = Some(Focus::Artist(a.clone()));
            }
        });
        ui.add_space(10.0);
        egui::ScrollArea::vertical().id_salt(("detail", name)).auto_shrink(false).show(ui, |ui| {
            ui.set_max_width(ui.available_width() - 14.0);
            let plays = if d.plays == 1 { "1 Wiedergabe".to_owned() } else { format!("{} Wiedergaben", d.plays) };
            ui.label(RichText::new(format!("{plays}, {}", long_time(d.ms))).font(theme::strong(18.0)));
            ui.weak(format!("Zum ersten Mal am {}, zuletzt am {}", moment(d.first), moment(d.last)));
            ui.add_space(16.0);
            strong(ui, &format!("Hörzeit pro {}", d.unit));
            bars(ui, "detail", &d.bars, 130.0);
            if !d.songs.is_empty() {
                ui.add_space(16.0);
                strong(ui, "Songs");
                ui.scope(|ui| {
                    ui.set_max_width(ui.available_width().min(760.0));
                    if let Some(r) = ranking(ui, &d.songs, true) {
                        go = Some(song(r));
                    }
                });
            }
            ui.add_space(12.0);
        });
        if let Some(f) = go {
            self.focus(f);
        }
        stay
    }

    pub(super) fn import_hint(&mut self, ui: &mut Ui) {
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label("Fordere bei");
            ui.hyperlink_to("Spotify unter „Datenschutz“", PRIVACY_PAGE);
            ui.label("deinen „erweiterten Streamingverlauf“ an. Den Link zum ZIP schickt Spotify per Mail, das kann bis zu 30 Tage dauern.");
        });
        ui.weak("Groove übernimmt nur Songs und Zeiten. IP-Adressen, Länder und Geräte darin werden verworfen.");
        ui.weak("Den Verlauf aus your_spotify liest Groove hier ebenfalls ein, die Anleitung steht in der README.");
        if ui.add_enabled(!self.importing, egui::Button::new("Export einlesen …")).clicked() {
            self.pick_import();
        }
    }
}

fn song(r: &Ranked) -> Focus {
    Focus::Song { name: r.name.clone(), artist: r.artist.clone() }
}
fn album(r: &Ranked) -> Focus {
    Focus::Album { name: r.name.clone(), artist: r.artist.clone() }
}
fn artist(r: &Ranked) -> Focus {
    Focus::Artist(r.name.clone())
}

fn span_name(s: Span) -> String {
    match s {
        Span::Week => "letzte 7 Tage".into(),
        Span::Month => "letzte 30 Tage".into(),
        Span::Year => "letzte 12 Monate".into(),
        Span::In(y) => y.to_string(),
        Span::All => "gesamt".into(),
    }
}

fn moment(at: i64) -> String {
    let time =
        chrono::DateTime::from_timestamp(at, 0).map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string());
    format!("{}, {}", local_day(at).format("%d.%m.%Y"), time.unwrap_or_default())
}

fn strong(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(theme::strong(15.0)));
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

/// Returns the entry that was clicked. `times` also shows how long each was heard.
fn ranking<'a>(ui: &mut Ui, list: &'a [Ranked], times: bool) -> Option<&'a Ranked> {
    let mut clicked = None;
    let p = theme::palette(ui.ctx());
    ui.spacing_mut().item_spacing.y = 2.0;
    for (i, r) in list.iter().enumerate() {
        let tall = if r.detail.is_empty() { 28.0 } else { 40.0 };
        let (rect, hit) = ui.allocate_exact_size(vec2(ui.available_width(), tall), Sense::click());
        hit.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{} {}", r.name, r.detail)));
        if hit.hovered() || hit.has_focus() {
            ui.painter().rect_filled(rect.expand2(vec2(4.0, 0.0)), 5.0, p.raised);
        }
        if hit.clicked() {
            clicked = Some(r);
        }
        let y = rect.center().y;
        ui.painter().text(pos2(rect.left() + 18.0, y), egui::Align2::RIGHT_CENTER, i + 1, theme::regular(13.0), p.weak);
        let mut plays = if r.plays == 1 { "1-mal".to_owned() } else { format!("{}-mal", r.plays) };
        if times {
            plays += &format!(" · {}", long_time(r.ms));
        }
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
    clicked
}
