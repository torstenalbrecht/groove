//! Colours, type and small drawing helpers.

use eframe::egui::{self, Color32, CornerRadius, FontData, FontFamily, FontId, Galley, Stroke, Theme, Ui, pos2, vec2};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub struct Palette {
    pub page: Color32,
    pub side: Color32,
    pub raised: Color32,
    pub line: Color32,
    pub text: Color32,
    pub weak: Color32,
    pub accent: Color32,
    pub on_accent: Color32,
    pub selected: Color32,
    pub bad: Color32,
}

const fn rgb(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

const DARK: Palette = Palette {
    page: rgb(0x10242B),
    side: rgb(0x0B1A20),
    raised: rgb(0x1A353E),
    line: rgb(0x2B4C56),
    text: rgb(0xE6EEEC),
    weak: rgb(0x93ACB0),
    accent: rgb(0xFFB077),
    on_accent: rgb(0x2A1505),
    selected: rgb(0x23474F),
    bad: rgb(0xFF9488),
};

const LIGHT: Palette = Palette {
    page: rgb(0xF5F8F7),
    side: rgb(0xE5ECEB),
    raised: rgb(0xFFFFFF),
    line: rgb(0xC6D4D2),
    text: rgb(0x12292D),
    weak: rgb(0x4F6A6C),
    accent: rgb(0xAE4A1B),
    on_accent: rgb(0xFFFFFF),
    selected: rgb(0xCFE1DE),
    bad: rgb(0xB3261E),
};

pub fn palette(ctx: &egui::Context) -> Palette {
    if ctx.theme() == Theme::Dark { DARK } else { LIGHT }
}

pub mod icon {
    pub const PLAY: char = '\u{e3d0}';
    pub const PAUSE: char = '\u{e39e}';
    pub const BACK: char = '\u{e5a4}';
    pub const FORWARD: char = '\u{e5a6}';
    pub const HEART: char = '\u{e2a8}';
    pub const SHUFFLE: char = '\u{e422}';
    pub const REPEAT: char = '\u{e3f6}';
    pub const REPEAT_ONE: char = '\u{e3f8}';
    pub const VOLUME: char = '\u{e44a}';
    pub const MUTE: char = '\u{e44e}';
    pub const SEARCH: char = '\u{e30c}';
    pub const PLAYLIST: char = '\u{e6aa}';
    pub const RECORD: char = '\u{ecac}';
    pub const CHART: char = '\u{e150}';
    pub const GEAR: char = '\u{e272}';
    pub const PLUS: char = '\u{e3d4}';
    pub const CLOSE: char = '\u{e4f6}';
    pub const RESTORE: char = '\u{e038}';
    pub const QUEUE: char = '\u{e6ac}';
    pub const ARTIST: char = '\u{e75c}';
    pub const MORE: char = '\u{e208}';
    pub const LEFT: char = '\u{e138}';
}

pub fn regular(size: f32) -> FontId {
    FontId::proportional(size)
}
pub fn strong(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("strong".into()))
}
fn icons(size: f32, filled: bool) -> FontId {
    FontId::new(size, FontFamily::Name(if filled { "icons-fill" } else { "icons" }.into()))
}

pub fn install(ctx: &egui::Context) {
    set_fonts(ctx, None);
    for (theme, p) in [(Theme::Dark, DARK), (Theme::Light, LIGHT)] {
        ctx.style_mut_of(theme, |s| {
            use egui::TextStyle::*;
            s.text_styles =
                [(Small, regular(12.0)), (Body, regular(14.0)), (Button, regular(14.0)), (Heading, strong(24.0))]
                    .into_iter()
                    .chain([(Monospace, FontId::monospace(13.0))])
                    .collect();
            s.spacing.item_spacing = vec2(8.0, 6.0);
            s.spacing.button_padding = vec2(12.0, 6.0);
            s.spacing.interact_size.y = 30.0;
            s.spacing.window_margin = egui::Margin::same(18);
            s.spacing.menu_margin = egui::Margin::same(6);
            let v = &mut s.visuals;
            v.panel_fill = p.page;
            v.window_fill = p.raised;
            v.window_stroke = Stroke::new(1.0, p.line);
            v.window_corner_radius = CornerRadius::same(10);
            v.menu_corner_radius = CornerRadius::same(8);
            v.extreme_bg_color = p.side;
            v.text_edit_bg_color = Some(if theme == Theme::Dark { p.side } else { p.raised });
            v.faint_bg_color = p.raised;
            v.override_text_color = None;
            v.weak_text_color = Some(p.weak);
            v.hyperlink_color = p.accent;
            v.warn_fg_color = p.accent;
            v.error_fg_color = p.bad;
            v.selection.bg_fill = if theme == Theme::Dark { p.line } else { p.selected };
            v.selection.stroke = Stroke::new(1.0, p.text);
            v.slider_trailing_fill = true;
            let w = &mut v.widgets;
            for (state, fill, edge) in [
                (&mut w.noninteractive, p.page, p.line),
                (&mut w.inactive, p.raised, p.line),
                (&mut w.hovered, p.selected, p.weak),
                (&mut w.active, p.selected, p.accent),
                (&mut w.open, p.selected, p.line),
            ] {
                state.bg_fill = fill;
                state.weak_bg_fill = fill;
                state.bg_stroke = Stroke::new(1.0, edge);
                state.fg_stroke = Stroke::new(1.0, p.text);
                state.corner_radius = CornerRadius::same(6);
                state.expansion = 0.0;
            }
        });
    }
}

fn set_fonts(ctx: &egui::Context, world: Option<FontData>) {
    let mut f = egui::FontDefinitions::default();
    let fallback = f.families[&FontFamily::Proportional].clone();
    let mut add = |name: &str, data: FontData| {
        f.font_data.insert(name.into(), Arc::new(data));
    };
    add("text", FontData::from_static(include_bytes!("../../assets/HankenGrotesk_400Regular.ttf")));
    add("bold", FontData::from_static(include_bytes!("../../assets/HankenGrotesk_600SemiBold.ttf")));
    add("icons", FontData::from_static(include_bytes!("../../assets/icons.ttf")));
    add("icons-fill", FontData::from_static(include_bytes!("../../assets/icons-fill.ttf")));
    let mut rest = fallback;
    if let Some(w) = world {
        add("world", w);
        rest.push("world".into());
    }
    let with = |first: &str| std::iter::once(first.to_owned()).chain(rest.iter().cloned()).collect::<Vec<_>>();
    f.families.insert(FontFamily::Proportional, with("text"));
    f.families.insert(FontFamily::Name("strong".into()), with("bold"));
    f.families.insert(FontFamily::Name("icons".into()), vec!["icons".into()]);
    f.families.insert(FontFamily::Name("icons-fill".into()), vec!["icons-fill".into()]);
    ctx.set_fonts(f);
}

/// Scripts the bundled fonts cannot show (Chinese, Japanese, Korean, Arabic, Hebrew, Thai …).
pub fn needs_world_font(s: &str) -> bool {
    s.chars().any(
        |c| matches!(c as u32, 0x0530..=0x1DFF | 0x2E80..=0xD7FF | 0xF900..=0xFAFF | 0xFB1D..=0xFEFF | 0xFF00..=0xFFEF),
    )
}

/// These system fonts are large, so they are only loaded once such a title shows up.
pub fn load_world_font(ctx: &egui::Context) {
    const CANDIDATES: &[&str] = &[
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/Library/Fonts/Arial Unicode.ttf",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-sans-cjk-fonts/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "C:\\Windows\\Fonts\\YuGothM.ttc",
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\malgun.ttf",
    ];
    match CANDIDATES.iter().find_map(|p| std::fs::read(p).ok()) {
        Some(raw) => set_fonts(ctx, Some(FontData::from_owned(raw))),
        None => log::warn!("no font found for non-Latin titles"),
    }
}

/// One line of text, cut with an ellipsis at `width`.
pub fn line(ui: &Ui, text: &str, font: FontId, color: Color32, width: f32) -> Arc<Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
    ui.fonts_mut(|f| f.layout_job(job))
}

pub fn paint_icon(ui: &Ui, center: egui::Pos2, i: char, size: f32, filled: bool, color: Color32) {
    ui.painter().text(center, egui::Align2::CENTER_CENTER, i, icons(size, filled), color);
}

pub struct IconButton {
    pub icon: char,
    pub size: f32,
    pub filled: bool,
    pub active: bool,
    pub label: &'static str,
}

impl IconButton {
    pub fn new(icon: char, label: &'static str) -> Self {
        IconButton { icon, size: 18.0, filled: false, active: false, label }
    }
    pub fn size(mut self, s: f32) -> Self {
        self.size = s;
        self
    }
    pub fn filled(mut self, on: bool) -> Self {
        self.filled = on;
        self
    }
    pub fn active(mut self, on: bool) -> Self {
        self.active = on;
        self
    }
}

impl egui::Widget for IconButton {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let p = palette(ui.ctx());
        let side = (self.size + 12.0).max(30.0);
        let (rect, r) = ui.allocate_exact_size(vec2(side, side), egui::Sense::click());
        r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), self.active, self.label));
        if r.hovered() || r.has_focus() {
            ui.painter().rect_filled(rect, 6.0, p.selected);
        }
        let color = if !ui.is_enabled() {
            p.line
        } else if self.active {
            p.accent
        } else {
            p.text
        };
        paint_icon(ui, rect.center(), self.icon, self.size, self.filled, color);
        r.on_hover_text(self.label)
    }
}

pub fn primary(ui: &Ui, text: impl Into<String>) -> egui::Button<'static> {
    let p = palette(ui.ctx());
    egui::Button::new(egui::RichText::new(text).color(p.on_accent).font(strong(14.0)))
        .fill(p.accent)
        .stroke(Stroke::NONE)
}

pub fn cover(ui: &Ui, rect: egui::Rect, texture: Option<&egui::TextureHandle>, fallback: char) {
    let p = palette(ui.ctx());
    if let Some(t) = texture {
        let uv = egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        egui::Image::new(t).uv(uv).corner_radius(4).paint_at(ui, rect);
    } else {
        ui.painter().rect_filled(rect, 4.0, p.raised);
        paint_icon(ui, rect.center(), fallback, rect.height() * 0.4, false, p.weak);
    }
}
