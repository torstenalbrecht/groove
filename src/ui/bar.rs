//! The player bar and the queue.

use super::App;
use super::theme::{self, IconButton, icon, line};
use crate::backend::Cmd;
use crate::engine::Control;
use crate::model::{Kind, clock};
use crate::queue::Repeat;
use eframe::egui::{self, Align, Layout, Rect, Sense, Stroke, Ui, UiBuilder, pos2, vec2};

impl App {
    pub(super) fn player_bar(&mut self, ui: &mut Ui) {
        let full = ui.max_rect();
        let side = (full.width() * 0.29).clamp(200.0, 360.0);
        let left = Rect::from_min_max(full.min, pos2(full.left() + side, full.bottom()));
        let right = Rect::from_min_max(pos2(full.right() - side, full.top()), full.max);
        let mid = Rect::from_min_max(pos2(left.right() + 12.0, full.top()), pos2(right.left() - 12.0, full.bottom()));
        self.now_playing(&mut ui.new_child(UiBuilder::new().max_rect(left)));
        self.transport(&mut ui.new_child(UiBuilder::new().max_rect(mid)));
        let layout = Layout::right_to_left(Align::Center);
        self.volume(&mut ui.new_child(UiBuilder::new().max_rect(right).layout(layout)));
    }

    fn now_playing(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui.ctx());
        let Some(t) = self.play.track.clone() else {
            let r = ui.max_rect();
            let g =
                line(ui, "Doppelklick auf einen Song startet die Wiedergabe", theme::regular(13.0), p.weak, r.width());
            ui.painter().galley(pos2(r.left(), r.center().y - g.size().y / 2.0), g, p.weak);
            return;
        };
        let r = ui.max_rect();
        let art = Rect::from_center_size(pos2(r.left() + 28.0, r.center().y), vec2(56.0, 56.0));
        let texture = t.cover.as_deref().and_then(|u| self.cover(ui.ctx(), u));
        theme::cover(ui, art, texture.as_ref(), icon::RECORD);
        if ui.interact(art, ui.scope_id().with("art"), Sense::click()).on_hover_text("Album öffnen").clicked()
            && !t.album.id.is_empty()
        {
            self.open_album(&t.album.id);
        }
        let x = art.right() + 12.0;
        let width = r.right() - x - 40.0;
        let title = line(ui, &t.name, theme::strong(14.5), p.text, width);
        let artist = line(ui, &t.artist_line(), theme::regular(13.0), p.weak, width);
        let heart_x = x + title.size().x.max(artist.size().x) + 8.0;
        ui.painter().galley(pos2(x, r.center().y - title.size().y - 1.0), title, p.text);
        ui.painter().galley(pos2(x, r.center().y + 2.0), artist, p.weak);
        if t.kind == Kind::File {
            return;
        }
        let saved = self.liked.contains(&t.uri);
        let label = if saved { "Aus Lieblingssongs entfernen" } else { "Zu Lieblingssongs" };
        let at = Rect::from_center_size(pos2(heart_x + 15.0, r.center().y), vec2(30.0, 30.0));
        if ui.put(at, IconButton::new(icon::HEART, label).filled(saved).active(saved)).clicked() {
            self.backend.send(Cmd::Save { tracks: vec![t.clone()], saved: !saved });
        }
    }

    fn transport(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui.ctx());
        let r = ui.max_rect();
        let buttons = Rect::from_center_size(pos2(r.center().x, r.top() + 20.0), vec2(220.0, 40.0));
        let mut row = ui.new_child(UiBuilder::new().max_rect(buttons).layout(Layout::left_to_right(Align::Center)));
        row.spacing_mut().item_spacing.x = 12.0;
        let shuffle = self.play.shuffle;
        if row.add(IconButton::new(icon::SHUFFLE, "Zufällige Reihenfolge").active(shuffle)).clicked() {
            self.control(Control::Shuffle(!shuffle));
        }
        if row.add(IconButton::new(icon::BACK, "Zurück").filled(true)).clicked() {
            self.control(Control::Previous);
        }
        let (rect, play) = row.allocate_exact_size(vec2(40.0, 40.0), Sense::click());
        let label = if self.play.playing { "Pause" } else { "Abspielen" };
        play.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
        let fill = if self.play.track.is_none() { p.line } else { p.accent };
        row.painter().circle_filled(rect.center(), 19.0, fill);
        if play.has_focus() {
            row.painter().circle_stroke(rect.center(), 21.0, Stroke::new(1.5, p.text));
        }
        if self.play.loading {
            egui::Spinner::new().color(p.on_accent).paint_at(&row, rect.shrink(11.0));
        } else {
            let i = if self.play.playing { icon::PAUSE } else { icon::PLAY };
            theme::paint_icon(&row, rect.center(), i, 18.0, true, p.on_accent);
        }
        if play.on_hover_text(label).clicked() {
            self.control(Control::Toggle);
        }
        if row.add(IconButton::new(icon::FORWARD, "Weiter").filled(true)).clicked() {
            self.control(Control::Next);
        }
        let (i, label, next) = match self.play.repeat {
            Repeat::Off => (icon::REPEAT, "Wiederholen: aus", Repeat::All),
            Repeat::All => (icon::REPEAT, "Wiederholen: Liste", Repeat::One),
            Repeat::One => (icon::REPEAT_ONE, "Wiederholen: Song", Repeat::Off),
        };
        if row.add(IconButton::new(i, label).active(self.play.repeat != Repeat::Off)).clicked() {
            self.control(Control::Repeat(next));
        }
        self.groove(ui, Rect::from_min_max(pos2(r.left(), r.bottom() - 26.0), r.max));
    }

    /// The seek bar: a record groove that is cut as far as the song has played.
    fn groove(&mut self, ui: &mut Ui, rect: Rect) {
        let p = theme::palette(ui.ctx());
        let total = self.play.track.as_ref().map_or(0, |t| t.duration_ms);
        let time = |ui: &Ui, ms: u32, x: f32, a| {
            ui.painter().text(pos2(x, rect.center().y), a, clock(ms.into()), theme::regular(12.0), p.weak);
        };
        let track = rect.shrink2(vec2(48.0, 0.0));
        let r = ui.interact(track, ui.scope_id().with("groove"), Sense::click_and_drag());
        let at_x = |x: f32| ((x - track.left()) / track.width()).clamp(0.0, 1.0);
        if total > 0 {
            if let Some(pos) = r.interact_pointer_pos() {
                self.scrub = Some((at_x(pos.x) * total as f32) as u32);
            }
            if (r.drag_stopped() || r.clicked())
                && let Some(ms) = self.scrub.take()
            {
                self.control(Control::Seek(ms));
                self.jumped_to = Some((ms, std::time::Instant::now()));
            }
        }
        if !r.is_pointer_button_down_on() && !r.dragged() {
            self.scrub = None;
        }
        // Until the player confirms a jump, keep showing the target instead of flashing back.
        let held = self.jumped_to.filter(|(_, at)| at.elapsed().as_millis() < 250).map(|j| j.0);
        let now = self.scrub.or(held).unwrap_or_else(|| self.play.position());
        r.widget_info(|| egui::WidgetInfo::slider(total > 0, f64::from(now) / 1000.0, "Position in Sekunden"));
        time(ui, now, rect.left() + 38.0, egui::Align2::RIGHT_CENTER);
        time(ui, total, rect.right() - 38.0, egui::Align2::LEFT_CENTER);
        let y = track.center().y;
        let x = track.left() + track.width() * if total > 0 { now as f32 / total as f32 } else { 0.0 };
        ui.painter().hline(x..=track.right(), y, Stroke::new(2.0, p.line));
        let points: Vec<_> = (0..)
            .map(|i| track.left() + i as f32 * 1.5)
            .take_while(|&px| px < x)
            .map(|px| {
                // Flatten towards the needle so that the line meets it at its centre.
                let calm = ((x - px) / 12.0).min(1.0) * ((px - track.left()) / 12.0).min(1.0);
                pos2(px, y + ((px - track.left()) * 0.42).sin() * 3.0 * calm)
            })
            .chain([pos2(x, y)])
            .collect();
        if points.len() > 1 {
            ui.painter().add(egui::Shape::line(points, Stroke::new(1.8, p.accent)));
        }
        if total > 0 {
            let big = r.hovered() || r.dragged();
            ui.painter().circle_filled(pos2(x, y), if big { 6.0 } else { 4.0 }, p.accent);
            if let Some(pos) = r.hover_pos() {
                let ms = (at_x(pos.x) * total as f32) as u64;
                r.on_hover_text_at_pointer(clock(ms));
            }
        }
    }

    fn volume(&mut self, ui: &mut Ui) {
        if ui.add(IconButton::new(icon::QUEUE, "Warteschlange").active(self.queue_open)).clicked() {
            self.queue_open = !self.queue_open;
        }
        let mut v = self.volume;
        ui.spacing_mut().slider_width = (ui.available_width() - 60.0).clamp(60.0, 130.0);
        let r = ui.add(egui::Slider::new(&mut v, 0.0..=1.0).show_value(false));
        r.widget_info(|| egui::WidgetInfo::slider(true, f64::from(v), "Lautstärke"));
        let mut done = r.drag_stopped() || (r.changed() && !r.dragged());
        let muted = self.volume == 0.0;
        let i = if muted { icon::MUTE } else { icon::VOLUME };
        if ui.add(IconButton::new(i, if muted { "Ton an" } else { "Stumm" })).clicked() {
            v = if muted { self.volume_before.max(0.1) } else { 0.0 };
            done = true;
        }
        if v != self.volume {
            if self.volume > 0.0 && v == 0.0 {
                self.volume_before = self.volume;
            }
            self.volume = v;
            self.control(Control::Volume(v));
        }
        if done && self.settings.volume != v {
            self.settings.volume = v;
            self.backend.send(Cmd::Settings(self.settings.clone()));
        }
    }

    pub(super) fn queue_panel(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui.ctx());
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Als Nächstes").font(theme::strong(16.0)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(IconButton::new(icon::CLOSE, "Warteschlange schließen").size(15.0)).clicked() {
                    self.queue_open = false;
                }
            });
        });
        let (songs, manual) = (self.play.upcoming.clone(), self.play.manual);
        if songs.is_empty() {
            ui.weak("Danach ist Schluss. Songs lassen sich per Rechtsklick einreihen.");
            return;
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, 40.0, songs.len(), |ui, range| {
            for i in range {
                let t = &songs[i];
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
                let r = ui.interact(rect, ui.scope_id().with(("q", i)), Sense::click());
                r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &t.name));
                let hovered = ui.rect_contains_pointer(rect);
                if hovered {
                    ui.painter().rect_filled(rect, 5.0, p.selected);
                }
                if i < manual {
                    let bar = Rect::from_min_size(rect.min + vec2(0.0, 8.0), vec2(2.0, 24.0));
                    ui.painter().rect_filled(bar, 1.0, p.accent);
                }
                let width = rect.width() - 14.0 - if hovered { 30.0 } else { 0.0 };
                for (text, dy, color, size) in
                    [(t.name.clone(), -8.0, p.text, 13.5), (t.artist_line(), 8.5, p.weak, 12.0)]
                {
                    let g = line(ui, &text, theme::regular(size), color, width);
                    let y = rect.center().y + dy - g.size().y / 2.0;
                    ui.painter().galley(pos2(rect.left() + 9.0, y), g, color);
                }
                if hovered {
                    let at = Rect::from_center_size(pos2(rect.right() - 17.0, rect.center().y), vec2(28.0, 28.0));
                    if ui.put(at, IconButton::new(icon::CLOSE, "Aus der Warteschlange nehmen").size(14.0)).clicked() {
                        self.control(Control::Unqueue(i));
                    }
                }
                if r.double_clicked() {
                    self.control(Control::Jump(i));
                }
            }
        });
    }
}
