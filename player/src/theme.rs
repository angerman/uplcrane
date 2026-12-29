//! Design tokens and the painted control set for the player UI.
//!
//! One spec, applied everywhere: the neutral dark palette, a
//! 4px/8px spacing scale, a three-step type scale (17 title,
//! 13 body, 12 mono for every number and digest), and one
//! component per interaction type (button, toggle, segmented
//! control, key/value row, click-to-copy digest). Colour
//! carries meaning only: blue for the one primary action,
//! green for a verified replay match, red for errors and
//! replay mismatch.

use std::sync::Arc;

use egui::emath::GuiRounding as _;
use egui::{
    Align, Align2, Color32, Context, CornerRadius, FontFamily, FontId, Galley, Id, Layout,
    Margin, Rect, Response, RichText, Sense, Stroke, StrokeKind, TextStyle, Ui, UiBuilder,
    Vec2, pos2, vec2,
};

/// Colour tokens (sRGB). The GPU presenter reads `CANVAS`,
/// `MATTE`, and `HAIRLINE` from here too.
pub mod palette {
    use egui::Color32;

    /// Letterbox matte around the game screen.
    pub const MATTE: Color32 = Color32::from_rgb(0x0B, 0x0C, 0x0E);
    /// Central canvas behind the viewport states.
    pub const CANVAS: Color32 = Color32::from_rgb(0x11, 0x12, 0x14);
    /// Toolbar, inspector, status strip.
    pub const CHROME: Color32 = Color32::from_rgb(0x18, 0x1A, 0x1D);
    /// Controls and cards.
    pub const ELEVATED: Color32 = Color32::from_rgb(0x22, 0x25, 0x2A);
    pub const HOVER: Color32 = Color32::from_rgb(0x2A, 0x2E, 0x34);
    /// Pressed controls and selected segments.
    pub const SELECTED: Color32 = Color32::from_rgb(0x34, 0x39, 0x41);
    /// 1px dividers, control borders, game-screen frame.
    pub const HAIRLINE: Color32 = Color32::from_rgb(0x2C, 0x30, 0x37);
    pub const TEXT: Color32 = Color32::from_rgb(0xE8, 0xEA, 0xED);
    pub const TEXT_2: Color32 = Color32::from_rgb(0x9B, 0xA1, 0xA6);
    pub const MUTED: Color32 = Color32::from_rgb(0x6C, 0x72, 0x7A);
    /// Primary action only (macOS system blue).
    pub const ACCENT: Color32 = Color32::from_rgb(0x0A, 0x84, 0xFF);
    pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x2E, 0x96, 0xFF);
    pub const ACCENT_PRESSED: Color32 = Color32::from_rgb(0x08, 0x6D, 0xD6);
    /// Verified replay match only.
    pub const OK: Color32 = Color32::from_rgb(0x22, 0xC5, 0x5E);
    /// Errors and replay mismatch only.
    pub const ERROR: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);
}


use palette::*;

// Spacing scale: 4px micro steps, 8px rhythm.
pub(crate) const SP_4: f32 = 4.0;
pub(crate) const SP_8: f32 = 8.0;
pub(crate) const SP_12: f32 = 12.0;
pub(crate) const SP_16: f32 = 16.0;
pub(crate) const SP_24: f32 = 24.0;

// Type scale: title, body, numeric/mono.
pub(crate) const TITLE_PT: f32 = 17.0;
pub(crate) const BODY_PT: f32 = 13.0;
pub(crate) const MONO_PT: f32 = 12.0;

pub(crate) const CONTROL_H: f32 = 24.0;
pub(crate) const PRIMARY_H: f32 = 28.0;
pub(crate) const ROW_H: f32 = 20.0;
pub(crate) const RADIUS: u8 = 6;
pub(crate) const CARD_RADIUS: u8 = 8;
/// Fixed inspector width, margins included.
pub const INSPECTOR_W: f32 = 288.0;
/// Matte margin between the viewport edge and the game frame.
pub const VIEWPORT_INSET_PT: f32 = 8.0;
/// Inspector toggle shortcut as shown in its tooltip. A bare I
/// also works while no guest is running.
#[cfg(target_os = "macos")]
pub(crate) const INSPECTOR_SHORTCUT: &str = "Cmd+I";
#[cfg(not(target_os = "macos"))]
pub(crate) const INSPECTOR_SHORTCUT: &str = "Ctrl+I";

// ---------------------------------------------------------------
// Theme

/// Install fonts, type scale, spacing, and the dark neutral
/// palette. Call once after creating the egui context.
pub fn apply_theme(ctx: &Context) {
    install_system_fonts(ctx);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        style.text_styles = [
            (TextStyle::Heading, FontId::proportional(TITLE_PT)),
            (TextStyle::Body, FontId::proportional(BODY_PT)),
            (TextStyle::Button, FontId::proportional(BODY_PT)),
            (TextStyle::Monospace, FontId::monospace(MONO_PT)),
            (TextStyle::Small, FontId::proportional(MONO_PT)),
        ]
        .into();

        let sp = &mut style.spacing;
        sp.item_spacing = vec2(SP_8, SP_4);
        sp.button_padding = vec2(SP_12, SP_4);
        sp.interact_size = vec2(CONTROL_H, CONTROL_H);
        sp.window_margin = Margin::same(SP_12 as i8);
        sp.menu_margin = Margin::same(SP_8 as i8);
        sp.indent = SP_16;
        sp.scroll = egui::style::ScrollStyle {
            bar_width: SP_8,
            floating_width: SP_4,
            ..egui::style::ScrollStyle::floating()
        };
        style.interaction.selectable_labels = false;

        let v = &mut style.visuals;
        v.dark_mode = true;
        v.override_text_color = None;
        v.panel_fill = CHROME;
        v.window_fill = ELEVATED;
        v.window_stroke = Stroke::new(1.0_f32, HAIRLINE);
        v.window_shadow = egui::Shadow::NONE;
        v.popup_shadow = egui::Shadow::NONE;
        v.window_corner_radius = CornerRadius::same(CARD_RADIUS);
        v.menu_corner_radius = CornerRadius::same(RADIUS);
        v.extreme_bg_color = CANVAS;
        v.faint_bg_color = ELEVATED;
        v.code_bg_color = ELEVATED;
        v.hyperlink_color = ACCENT;
        v.error_fg_color = ERROR;
        v.warn_fg_color = TEXT;
        v.selection.bg_fill = ACCENT.gamma_multiply(0.4);
        v.selection.stroke = Stroke::new(1.0_f32, TEXT);
        let widget = |fill: Color32, stroke: Color32| egui::style::WidgetVisuals {
            bg_fill: fill,
            weak_bg_fill: fill,
            bg_stroke: Stroke::new(1.0_f32, stroke),
            corner_radius: CornerRadius::same(RADIUS),
            fg_stroke: Stroke::new(1.0_f32, TEXT),
            expansion: 0.0,
        };
        v.widgets.noninteractive = widget(CHROME, HAIRLINE);
        v.widgets.inactive = widget(ELEVATED, HAIRLINE);
        v.widgets.hovered = widget(HOVER, HAIRLINE);
        v.widgets.active = widget(SELECTED, HAIRLINE);
        v.widgets.open = widget(HOVER, HAIRLINE);
    });
}

/// Use the macOS system faces (SF Pro, SF Mono) when present;
/// egui's bundled fonts stay as glyph fallbacks elsewhere.
fn install_system_fonts(ctx: &Context) {
    let mut fonts = egui::FontDefinitions::default();
    for (family, name, path) in [
        (FontFamily::Proportional, "sf-pro", "/System/Library/Fonts/SFNS.ttf"),
        (FontFamily::Monospace, "sf-mono", "/System/Library/Fonts/SFNSMono.ttf"),
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert(name.to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, name.to_owned());
        }
    }
    ctx.set_fonts(fonts);
}

/// Split a hex digest into display lines of `groups_per_line`
/// space-separated 8-character groups.
pub(crate) fn hash_lines(hash: &str, groups_per_line: usize) -> Vec<String> {
    let groups: Vec<&str> = hash
        .as_bytes()
        .chunks(8)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect();
    groups
        .chunks(groups_per_line.max(1))
        .map(|line| line.join(" "))
        .collect()
}

// ---------------------------------------------------------------
// Controls: one painted component per interaction type.

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Primary,
    Secondary,
    Toggle(bool),
}

pub(crate) fn text_galley(ui: &Ui, text: &str, font: FontId) -> Arc<Galley> {
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER)
}

pub(crate) fn control(ui: &mut Ui, label: &str, kind: Kind, enabled: bool, min_w: f32) -> Response {
    let galley = text_galley(ui, label, FontId::proportional(BODY_PT));
    let h = if kind == Kind::Primary { PRIMARY_H } else { CONTROL_H };
    let w = (galley.size().x + 2.0 * SP_12).ceil().max(min_w);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let pressed = enabled && resp.is_pointer_button_down_on();
        let (fill, stroke, text) = match (kind, enabled) {
            (_, false) => (CHROME, Stroke::new(1.0_f32, HAIRLINE), MUTED),
            (Kind::Primary, true) => {
                let fill = if pressed {
                    ACCENT_PRESSED
                } else if hovered {
                    ACCENT_HOVER
                } else {
                    ACCENT
                };
                (fill, Stroke::NONE, Color32::WHITE)
            }
            (Kind::Secondary, true) | (Kind::Toggle(_), true) => {
                let on = matches!(kind, Kind::Toggle(true));
                let fill = if pressed || on {
                    SELECTED
                } else if hovered {
                    HOVER
                } else {
                    ELEVATED
                };
                let text = if matches!(kind, Kind::Toggle(false)) { TEXT_2 } else { TEXT };
                (fill, Stroke::new(1.0_f32, HAIRLINE), text)
            }
        };
        let painter = ui.painter();
        painter.rect(rect, RADIUS, fill, stroke, StrokeKind::Inside);
        let pos = (rect.center() - galley.size() / 2.0).round();
        painter.galley(pos, galley, text);
    }
    resp
}

/// Segmented control; returns the newly picked value. With
/// `fill_w`, segments use 8px label padding and share the
/// remaining width equally so the control spans `fill_w`.
pub(crate) fn segmented<T: PartialEq + Copy>(
    ui: &mut Ui,
    id: &str,
    current: T,
    options: &[(T, &str)],
    fill_w: Option<f32>,
) -> Option<T> {
    let font = FontId::proportional(BODY_PT);
    let galleys: Vec<_> = options
        .iter()
        .map(|(_, label)| text_galley(ui, label, font.clone()))
        .collect();
    let pad = if fill_w.is_some() { SP_8 } else { SP_12 };
    let mut widths: Vec<f32> = galleys.iter().map(|g| (g.size().x + 2.0 * pad).ceil()).collect();
    if let Some(fill_w) = fill_w {
        let extra = (fill_w - widths.iter().sum::<f32>()).max(0.0) / widths.len().max(1) as f32;
        for w in &mut widths {
            *w = (*w + extra).floor();
        }
    }
    let (rect, _) = ui.allocate_exact_size(vec2(widths.iter().sum(), CONTROL_H), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect(rect, RADIUS, ELEVATED, Stroke::new(1.0_f32, HAIRLINE), StrokeKind::Inside);
    let mut picked = None;
    let mut x = rect.left();
    for (((value, label), galley), w) in options.iter().zip(galleys).zip(widths) {
        let seg = Rect::from_min_size(pos2(x, rect.top()), vec2(w, CONTROL_H));
        let resp = ui.interact(seg, ui.id().with((id, *label)), Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, *value == current, *label)
        });
        let selected = *value == current;
        // Inner radius = outer radius - 2px inset (concentric).
        let inner = seg.shrink(2.0);
        if selected {
            painter.rect_filled(inner, RADIUS - 2, SELECTED);
        } else if resp.hovered() {
            painter.rect_filled(inner, RADIUS - 2, HOVER);
        }
        let pos = (seg.center() - galley.size() / 2.0).round();
        painter.galley(pos, galley, if selected { TEXT } else { TEXT_2 });
        if resp.clicked() && !selected {
            picked = Some(*value);
        }
        x += w;
    }
    picked
}

pub(crate) fn hairline(ui: &mut Ui) {
    let rect = ui.available_rect_before_wrap();
    let y = rect.top().round() + 0.5;
    ui.painter().hline(rect.x_range(), y, Stroke::new(1.0_f32, HAIRLINE));
    ui.add_space(1.0);
}

pub(crate) fn section(ui: &mut Ui, title: &str, first: bool) {
    if !first {
        ui.add_space(SP_12);
        hairline(ui);
    }
    ui.add_space(SP_12);
    ui.label(RichText::new(title).color(TEXT).size(BODY_PT));
    ui.add_space(SP_4);
}

/// Label left, value right-aligned. `mono` for numbers, hashes,
/// and extensions so digits line up down the column.
pub(crate) fn kv_colored(ui: &mut Ui, label: &str, value: &str, mono: bool, color: Color32) -> Response {
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), ROW_H),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.label(RichText::new(label).color(TEXT_2));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let text = RichText::new(value).color(color);
                let text = if mono { text.monospace() } else { text };
                ui.add(egui::Label::new(text).truncate());
            });
        },
    )
    .response
}

pub(crate) fn kv(ui: &mut Ui, label: &str, value: &str) -> Response {
    kv_colored(ui, label, value, false, TEXT)
}

pub(crate) fn kv_num(ui: &mut Ui, label: &str, value: &str) {
    kv_colored(ui, label, value, true, TEXT);
}

/// Full SHA-256 as grouped monospace lines; the whole block is
/// a click target that copies the digest.
pub(crate) fn hash_block(
    ui: &mut Ui,
    copied: &mut Option<(Id, f64)>,
    id: &str,
    label: &str,
    hash: &str,
    color: Color32,
    groups_per_line: usize,
) {
    if hash.is_empty() {
        kv_colored(ui, label, "None", false, MUTED);
        return;
    }
    let id = ui.id().with(id);
    let font = FontId::monospace(MONO_PT);
    let lines = hash_lines(hash, groups_per_line);
    let galleys: Vec<_> = lines.iter().map(|l| text_galley(ui, l, font.clone())).collect();
    let line_h = galleys.first().map(|g| g.size().y).unwrap_or(MONO_PT);
    let height = ROW_H + line_h * galleys.len() as f32 + SP_4;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let now = ui.input(|i| i.time);
    if resp.clicked() {
        ui.ctx().copy_text(hash.to_owned());
        *copied = Some((id, now));
    }
    let just_copied = matches!(copied, Some((cid, t)) if *cid == id && now - *t < 1.5);
    let painter = ui.painter();
    if resp.hovered() {
        // Highlight extends into the 4px content gutter so the
        // text itself stays on the column guide.
        painter.rect_filled(rect.expand2(vec2(SP_4, 0.0)), RADIUS - 2, HOVER);
    }
    let label_pos = pos2(rect.left(), rect.top() + ROW_H / 2.0);
    painter.text(label_pos, Align2::LEFT_CENTER, label, FontId::proportional(BODY_PT), TEXT_2);
    let hint = if just_copied {
        Some("Copied")
    } else if resp.hovered() {
        Some("Copy")
    } else {
        None
    };
    if let Some(hint) = hint {
        painter.text(
            pos2(rect.right(), rect.top() + ROW_H / 2.0),
            Align2::RIGHT_CENTER,
            hint,
            FontId::proportional(BODY_PT),
            MUTED,
        );
    }
    let mut y = rect.top() + ROW_H;
    for g in galleys {
        painter.galley(pos2(rect.left(), y), g, color);
        y += line_h;
    }
}

fn card_frame(ui: &Ui, rect: Rect, highlight: bool) {
    let (fill, stroke) = if highlight {
        (ELEVATED, Stroke::new(1.0_f32, ACCENT))
    } else {
        (CHROME, Stroke::new(1.0_f32, HAIRLINE))
    };
    ui.painter().rect(rect, CARD_RADIUS, fill, stroke, StrokeKind::Inside);
}

/// Lay out `content` in a centred card of `size`.
pub(crate) fn centered_card(ui: &mut Ui, area: Rect, size: Vec2, highlight: bool, content: impl FnOnce(&mut Ui)) {
    let size = size.min(area.size() - Vec2::splat(2.0 * SP_24)).max(Vec2::ZERO);
    let card = Rect::from_center_size(area.center(), size).round_ui();
    card_frame(ui, card, highlight);
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(card.shrink(SP_24))
            .layout(Layout::top_down(Align::Center)),
        content,
    );
}

pub(crate) fn title(ui: &mut Ui, text: &str, color: Color32) {
    ui.label(RichText::new(text).size(TITLE_PT).color(color));
}

pub(crate) fn body(ui: &mut Ui, text: &str, color: Color32) {
    ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
}

/// Real progress (current / total tics), never an estimate.
pub(crate) fn progress_bar(ui: &mut Ui, current: u64, total: u64) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), SP_4), Sense::hover());
    let frac = if total == 0 { 0.0 } else { (current as f32 / total as f32).clamp(0.0, 1.0) };
    let painter = ui.painter();
    painter.rect_filled(rect, 2u8, ELEVATED);
    let mut done = rect;
    done.set_width(rect.width() * frac);
    painter.rect_filled(done, 2u8, TEXT_2);
}

pub(crate) fn centered_column(ui: &mut Ui, area: Rect, width: f32, height: f32, content: impl FnOnce(&mut Ui)) {
    let col = Rect::from_center_size(area.center(), vec2(width.min(area.width()), height)).round_ui();
    ui.scope_builder(
        UiBuilder::new().max_rect(col).layout(Layout::top_down(Align::Center)),
        content,
    );
}
