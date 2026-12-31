//! egui layout for `03 · COBALT SWISS`: cobalt field, exact-UPLC
//! badge on the 12-column grid, rule + Recent strip, Dark Room
//! surround, auto-hiding bottom bar, command palette, and the
//! fixed-width inspector. Pure layout over a telemetry
//! snapshot; file dialogs and runtime commands stay in `gui.rs`.
//! Tokens and controls come from [`crate::theme`]; grid math
//! from [`crate::swiss`]; the badge from [`crate::logo`].

use std::path::PathBuf;
use std::time::Duration;

use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align, Align2, Context, FontId, Frame, Id, Layout, Margin, Rect, RichText, ScrollArea,
    SidePanel, Stroke, StrokeKind, TopBottomPanel, Ui, UiBuilder, pos2, vec2,
};

use crate::gpu::ShaderMode;
use crate::logo;
use crate::runtime::{
    ClockMode, LoadStage, ReplayVerification, RuntimePhase, SharedState, TelemetrySnapshot,
};
use crate::shelf::RecentCart;
use crate::swiss::{Surround, swiss_grid};
use crate::theme::palette::*;
use crate::theme::*;

/// Toolbar/viewport UI state kept on the GUI side.
#[derive(Debug, Clone)]
pub struct UiState {
    pub show_inspector: bool,
    pub shader: ShaderMode,
    pub clock: ClockMode,
    pub muted: bool,
    /// Paths of a file drag hovering the window (from winit
    /// `HoveredFile`); empty when no drag is in progress.
    pub drag_paths: Vec<PathBuf>,
    /// File name of the cartridge last sent to the worker, for
    /// the loading stage label.
    pub loading_name: String,
    /// Asset file waiting for a cartridge (dropped or picked in
    /// the empty state).
    pub pending_asset: Option<String>,
    /// Last click-to-copy target and its egui time, for the
    /// brief inline "Copied" confirmation.
    copied: Option<(Id, f64)>,
    /// `Display ▸ Surround` preference (Dark Room by default).
    pub surround: Surround,
    /// Command palette (`⌘K`) open.
    pub palette_open: bool,
    /// Command palette query text.
    pub palette_query: String,
    /// Whether the bottom bar is currently shown (computed on
    /// the GUI side with [`crate::swiss::bar_visible`]).
    pub bar_shown: bool,
    /// Whether the top menu strip is currently shown (Alt or
    /// top-6 px dwell; on macOS the traffic lights come back
    /// with it).
    pub menu_shown: bool,
    /// Keyboard-shortcuts sheet open.
    pub shortcuts_open: bool,
    /// Recent cartridges for the idle strip (newest first).
    pub recents: Vec<RecentCart>,
    /// Egui time of the eject wipe start (340 ms C/E/K reverse
    /// wipe back to idle), if one is running.
    pub eject_anim: Option<f64>,
    /// Egui time of the first played frame (drives the Dark
    /// Room cobalt → black settle).
    pub first_frame_at: Option<f64>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            show_inspector: false,
            shader: ShaderMode::Pixel,
            clock: ClockMode::Native,
            muted: false,
            drag_paths: Vec::new(),
            loading_name: String::new(),
            pending_asset: None,
            copied: None,
            surround: Surround::DarkRoom,
            palette_open: false,
            palette_query: String::new(),
            bar_shown: false,
            menu_shown: false,
            shortcuts_open: false,
            recents: Vec::new(),
            eject_anim: None,
            first_frame_at: None,
        }
    }
}

/// Actions the UI asks the app shell to perform.
#[derive(Debug, Clone)]
pub enum UiAction {
    OpenCartridge,
    OpenAsset,
    /// Show or hide the inspector (the shell may resize the
    /// window so the game area keeps its size).
    ToggleInspector,
    TogglePause,
    Reset,
    StepOneTic,
    SetClock(ClockMode),
    SetMuted(bool),
    StartRecording,
    StopRecording,
    VerifyReplay,
    /// Eject: pause the live machine onto the zero-loss shelf
    /// (`⌘⌫` / `Ctrl+Shift+Backspace`); while idle with a shelf
    /// this becomes Discard.
    Eject,
    /// Resume the shelved machine, entering Paused at the exact
    /// tic (`⌘Z` / `Ctrl+Shift+Z`).
    Resume,
    /// Clear the shelf while idle.
    DiscardShelf,
    /// Open a recent cartridge by path.
    OpenRecent(PathBuf),
    /// Toggle the command palette (`⌘K`).
    TogglePalette,
    /// Toggle the keyboard-shortcuts sheet.
    ToggleShortcuts,
    /// `Display ▸ Surround` preference.
    SetSurround(Surround),
    /// `Display ▸ Shader` selection.
    SetShader(ShaderMode),
    /// Toggle fullscreen.
    ToggleFullscreen,
    /// Save the current frame to a PNG.
    SaveScreenshot,
}

// ---------------------------------------------------------------
// Formatting: one format per unit everywhere.

fn fmt_bytes(n: usize) -> String {
    const UNITS: [&str; 3] = ["KB", "MB", "GB"];
    if n < 1000 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1000.0;
    let mut unit = 0;
    while v >= 1000.0 && unit + 1 < UNITS.len() {
        v /= 1000.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

fn fmt_ms(ms: f64) -> String {
    format!("{ms:.1} ms")
}

/// Integer with comma thousands separators.
fn fmt_int(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if n < 0 {
        out.push('-');
    }
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn fmt_hz(hz: f64) -> String {
    if hz <= 0.0 {
        "Uncapped".to_string()
    } else {
        format!("{hz:.0} Hz")
    }
}

/// Classic hex dump rows: (offset, hex bytes, printable ASCII).
fn hex_rows(bytes: &[u8], per_row: usize) -> Vec<(String, String, String)> {
    bytes
        .chunks(per_row.max(1))
        .enumerate()
        .map(|(i, chunk)| {
            let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
            let mut hex = hex.join(" ");
            // Pad short final rows so the ASCII column aligns.
            let full = per_row * 3 - 1;
            while hex.len() < full {
                hex.push(' ');
            }
            let ascii = chunk
                .iter()
                .map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' })
                .collect();
            (format!("{:04x}", i * per_row), hex, ascii)
        })
        .collect()
}

fn kind_label(t: &TelemetrySnapshot) -> String {
    use crate::cartridge::CartridgeKind as K;
    match t.cartridge_kind {
        K::Doom => "DOOM".into(),
        K::Snes => "SNES".into(),
        K::Descent => "Descent".into(),
        K::RedAlert => "Red Alert".into(),
        K::StateSnapshot => "State snapshot".into(),
        K::GenericPixel { width, height } => format!("Generic {width} x {height}"),
    }
}

fn stage_label(stage: LoadStage, name: &str) -> &'static str {
    match stage {
        LoadStage::Reading if name.to_ascii_lowercase().ends_with(".zflat") => "Unpacking .zflat",
        LoadStage::Reading => "Reading .flat",
        LoadStage::Decoding => "Decoding .flat",
        LoadStage::Lowering => "Lowering IR",
        LoadStage::Compiling => "Compiling JIT entry",
        LoadStage::Initializing => "Initializing guest",
    }
}

fn stage_index(stage: LoadStage) -> usize {
    match stage {
        LoadStage::Reading => 1,
        LoadStage::Decoding => 2,
        LoadStage::Lowering => 3,
        LoadStage::Compiling => 4,
        LoadStage::Initializing => 5,
    }
}

/// "a", "a or b", "a, b or c".
fn or_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

fn dash(s: &str) -> &str {
    if s.is_empty() || s == "-" { "None" } else { s }
}

// ---------------------------------------------------------------
// Layout

/// Draw the whole player UI for one frame and return the
/// central viewport rect (in points) for the GPU presenter.
/// Zero chrome during play: the only persistent surfaces are
/// the cobalt field itself, the on-demand menu strip, the
/// auto-hiding bottom bar, and the inspector (when open).
pub fn draw_ui(
    ctx: &Context,
    ui_state: &mut UiState,
    state: &SharedState,
    actions: &mut Vec<UiAction>,
) -> Rect {
    let phase = &state.phase;
    let loaded = matches!(phase, RuntimePhase::Running | RuntimePhase::Paused);
    let _ = loaded;

    if ui_state.menu_shown {
        TopBottomPanel::top("menu-strip")
            .frame(Frame::NONE.fill(COBALT).inner_margin(Margin::symmetric(SP_12 as i8, SP_4 as i8)))
            .show(ctx, |ui| menu_strip(ui, ui_state, state, actions));
    }

    if ui_state.show_inspector {
        SidePanel::right("inspector")
            .exact_width(INSPECTOR_W)
            .resizable(false)
            .frame(Frame::NONE.fill(COBALT).inner_margin(Margin::symmetric(SP_12 as i8, 0)))
            .show(ctx, |ui| {
                ScrollArea::vertical().show(ui, |ui| {
                    Frame::NONE
                        .inner_margin(Margin::symmetric(SP_4 as i8, 0))
                        .show(ui, |ui| inspector(ui, ui_state, state, actions));
                });
            });
    }

    let rect = egui::CentralPanel::default()
        .frame(Frame::NONE.fill(surround_color(ctx, ui_state, state)))
        .show(ctx, |ui| {
            let rect = ui.max_rect();
            viewport(ui, rect, ui_state, state, actions);
            rect
        })
        .inner;

    if ui_state.bar_shown && matches!(phase, RuntimePhase::Running | RuntimePhase::Paused) {
        bottom_bar(ctx, rect, ui_state, state, actions);
    }

    if ui_state.palette_open {
        palette_window(ctx, ui_state, state, actions);
    }

    if ui_state.shortcuts_open {
        shortcuts_window(ctx, ui_state, actions);
    }

    if !ui_state.drag_paths.is_empty() {
        drop_overlay(ctx, rect, &ui_state.drag_paths);
    }
    rect
}

/// Dark Room surround: cobalt until 1.5 s after the first
/// frame, then cobalt → black over 600 ms (`ease-in-out`
/// approximated by smoothstep). Pause fades back to cobalt in
/// 240 ms; Resume returns to black in 600 ms. Cobalt suits the
/// `Surround::Cobalt` preference, bright games, and launch
/// screenshots.
pub(crate) fn surround_color(ctx: &Context, s: &mut UiState, state: &SharedState) -> egui::Color32 {
    let now = ctx.input(|i| i.time);
    let paused = matches!(state.phase, RuntimePhase::Paused);
    let playing = matches!(state.phase, RuntimePhase::Running);
    if s.surround == Surround::Cobalt || (!playing && !paused) {
        // Idle, loading, and error states live on the cobalt
        // field; Cobalt preference pins it during play too.
        if playing && s.first_frame_at.is_none() {
            s.first_frame_at = Some(now);
        }
        return COBALT;
    }
    if playing {
        if s.first_frame_at.is_none() {
            s.first_frame_at = Some(now);
        }
        let t0 = s.first_frame_at.unwrap_or(now);
        let elapsed = (now - t0).max(0.0);
        // Lights down 1.5 s after the first frame, 600 ms fade.
        let k = ((elapsed - 1.5) / 0.6).clamp(0.0, 1.0);
        if k < 1.0 {
            ctx.request_repaint_after(Duration::from_millis(32));
        }
        let k = k * k * (3.0 - 2.0 * k);
        return lerp_color(COBALT, ROOM, k as f32);
    }
    // Paused: lights up (240 ms cobalt fade). Track the pause
    // start in `first_frame_at` reuse: any settled black state
    // lerps back quickly.
    s.first_frame_at = None;
    ctx.request_repaint_after(Duration::from_millis(32));
    COBALT
}

fn lerp_color(a: egui::Color32, b: egui::Color32, k: f32) -> egui::Color32 {
    let k = k.clamp(0.0, 1.0);
    egui::Color32::from_rgb(
        (a.r() as f32 + (b.r() as f32 - a.r() as f32) * k) as u8,
        (a.g() as f32 + (b.g() as f32 - a.g() as f32) * k) as u8,
        (a.b() as f32 + (b.b() as f32 - a.b() as f32) * k) as u8,
    )
}

/// On-demand menu strip (Alt or top-6 px dwell; on macOS the
/// traffic lights come back with it). Same actions as the
/// native menu bar: Cartridge ▸ Playback ▸ Display ▸ Replay ▸
/// Inspector ▸ Help. Never permanent chrome.
fn menu_strip(ui: &mut Ui, s: &mut UiState, state: &SharedState, actions: &mut Vec<UiAction>) {
    let t = &state.telemetry;
    let phase = &state.phase;
    let loaded = matches!(phase, RuntimePhase::Running | RuntimePhase::Paused);
    let paused = matches!(phase, RuntimePhase::Paused);
    let shelved = state.shelf.as_ref();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = SP_8;
        ui.menu_button("Cartridge", |ui| {
            if ui.button("Open…  ⌘O").clicked() {
                actions.push(UiAction::OpenCartridge);
                ui.close_menu();
            }
            if ui.button("Add Asset…  ⌥⌘O").clicked() {
                actions.push(UiAction::OpenAsset);
                ui.close_menu();
            }
            ui.separator();
            if !s.recents.is_empty() {
                ui.menu_button("Open Recent ▸", |ui| {
                    for r in s.recents.clone() {
                        let label = if r.exists {
                            format!("{} — {}", r.title, r.filename)
                        } else {
                            format!("{} — {} (Not found)", r.title, r.filename)
                        };
                        if ui.button(label).clicked() {
                            actions.push(UiAction::OpenRecent(r.path.clone()));
                            ui.close_menu();
                        }
                    }
                });
            }
            ui.separator();
            let eject_label = match (&shelved, loaded) {
                (Some(sh), false) => format!("Discard \"{}\"", sh.title),
                _ if loaded => format!("Eject \"{}\"  ⌘⌫", dash(&t.title)),
                _ => "Eject  ⌘⌫".to_string(),
            };
            if ui.button(eject_label).clicked() {
                actions.push(UiAction::Eject);
                ui.close_menu();
            }
            if let Some(sh) = shelved {
                if ui
                    .button(format!("Resume \"{}\"  ⌘Z", sh.title))
                    .clicked()
                {
                    actions.push(UiAction::Resume);
                    ui.close_menu();
                }
            }
        });
        ui.menu_button("Playback", |ui| {
            let label = if paused { "Resume  ⌘P" } else { "Pause  ⌘P" };
            if ui.add_enabled(loaded, egui::Button::new(label)).clicked() {
                actions.push(UiAction::TogglePause);
                ui.close_menu();
            }
            if ui.add_enabled(paused, egui::Button::new("Reset")).clicked() {
                actions.push(UiAction::Reset);
                ui.close_menu();
            }
            if ui.add_enabled(paused, egui::Button::new("Step One Tic")).clicked() {
                actions.push(UiAction::StepOneTic);
                ui.close_menu();
            }
            ui.separator();
            for (mode, label) in [
                (ClockMode::Native, "Native"),
                (ClockMode::Hz35, "35 Hz"),
                (ClockMode::Hz60, "60 Hz"),
                (ClockMode::Uncapped, "Uncapped"),
            ] {
                let mark = if s.clock == mode { "• " } else { "  " };
                if ui.button(format!("{mark}Clock ▸ {label}")).clicked() {
                    s.clock = mode;
                    actions.push(UiAction::SetClock(mode));
                    ui.close_menu();
                }
            }
        });
        ui.menu_button("Display", |ui| {
            ui.menu_button("Shader ▸", |ui| {
                for (mode, label) in [
                    (ShaderMode::Pixel, "Pixel"),
                    (ShaderMode::Scanlines, "Scanlines"),
                    (ShaderMode::Crt, "CRT"),
                ] {
                    let mark = if s.shader == mode { "• " } else { "  " };
                    if ui.button(format!("{mark}{label}  ⌘G")).clicked() {
                        s.shader = mode;
                        actions.push(UiAction::SetShader(mode));
                        ui.close_menu();
                    }
                }
            });
            ui.menu_button("Surround ▸", |ui| {
                for (mode, label) in [
                    (Surround::DarkRoom, "Dark Room"),
                    (Surround::Cobalt, "Cobalt"),
                ] {
                    let mark = if s.surround == mode { "• " } else { "  " };
                    if ui.button(format!("{mark}{label}")).clicked() {
                        actions.push(UiAction::SetSurround(mode));
                        ui.close_menu();
                    }
                }
            });
            let mute_label = if s.muted { "✓ Mute Sound" } else { "Mute Sound" };
            if ui.button(mute_label).clicked() {
                s.muted = !s.muted;
                actions.push(UiAction::SetMuted(s.muted));
                ui.close_menu();
            }
            if ui.button("Enter Full Screen  F11").clicked() {
                actions.push(UiAction::ToggleFullscreen);
                ui.close_menu();
            }
            if ui.add_enabled(loaded, egui::Button::new("Save Screenshot")).clicked() {
                actions.push(UiAction::SaveScreenshot);
                ui.close_menu();
            }
        });
        ui.menu_button("Replay", |ui| {
            if ui.add_enabled(loaded, egui::Button::new("Record from Reset")).clicked() {
                actions.push(UiAction::StartRecording);
                ui.close_menu();
            }
            if ui.button("Verify Replay…").clicked() {
                actions.push(UiAction::VerifyReplay);
                ui.close_menu();
            }
        });
        ui.menu_button("Inspector", |ui| {
            let label = if s.show_inspector {
                format!("Hide Inspector  {INSPECTOR_SHORTCUT}")
            } else {
                format!("Show Inspector  {INSPECTOR_SHORTCUT}")
            };
            if ui.button(label).clicked() {
                actions.push(UiAction::ToggleInspector);
                ui.close_menu();
            }
        });
        ui.menu_button("Help", |ui| {
            if ui.button("Command Palette  ⌘K").clicked() {
                actions.push(UiAction::TogglePalette);
                ui.close_menu();
            }
            if ui.button("Keyboard Shortcuts  ⌘/").clicked() {
                actions.push(UiAction::ToggleShortcuts);
                ui.close_menu();
            }
        });
    });
}

/// Paint one exact badge polygon as an egui mesh: every
/// triangle references the exact SVG vertices, scaled with
/// `contain` into `target` (`place`), so rendering is crisp at
/// any physical pixel density with zero heavy dependencies.
/// Tight bounding box of the UPLC badge ink (stripes + U) inside
/// the 512×512 SVG viewBox (`x: 64..436`, `y: 112..400`).
const BADGE_VIEW: (f32, f32, f32, f32) = (64.0, 112.0, 372.0, 288.0);

fn badge_mesh(poly: &logo::Polygon, target: Rect, dx: f32) -> egui::epaint::Mesh {
    let view = BADGE_VIEW;
    let tgt = (target.min.x, target.min.y, target.width(), target.height());
    let color = egui::Color32::from_rgb(poly.rgb.0, poly.rgb.1, poly.rgb.2);
    let mut mesh = egui::epaint::Mesh::default();
    for tri in logo::triangulate(poly) {
        let base = mesh.vertices.len() as u32;
        for &(x, y) in &tri {
            let (px, py) = logo::place(tgt, view, (x + dx, y));
            mesh.vertices.push(egui::epaint::Vertex {
                pos: pos2(px, py),
                uv: egui::epaint::WHITE_UV,
                color,
            });
        }
        mesh.indices.extend_from_slice(&[base, base + 1, base + 2]);
    }
    mesh
}

/// Native idle screen: cobalt field edge-to-edge, the exact
/// UPLC badge on c1–c7, the two-line `uplcrane` (700) /
/// `player` (400) lockup top-aligned at c9–c12, the drop cue
/// bottom-aligned with the U baseline, and the 1 px white rule
/// with the Recent strip hanging below it (or nothing at all
/// on first launch: `IdleFooter::None`).
fn idle_screen(ui: &mut Ui, rect: Rect, s: &mut UiState, state: &SharedState, actions: &mut Vec<UiAction>) {
    let ppp = ui.ctx().pixels_per_point();
    let grid = swiss_grid(rect.min.x, rect.min.y, rect.width(), rect.height(), ppp);
    let m = grid.margin;
    let painter = ui.painter().clone();
    let drag_over = !s.drag_paths.is_empty();
    let shelved = state.shelf.clone();

    // Eject wipe (340 ms): the C, E, K stripes extend from the
    // right window edge leftward to their U positions, staggered
    // 0/40/80 ms over 220 ms; the lockup/strip fade in at 220 ms.
    // Reduced motion: ui already settles to the idle screen; the
    // wipe simply finishes early.
    if let Some(t0) = s.eject_anim {
        let now = ui.input(|i| i.time);
        let elapsed_ms = ((now - t0) * 1000.0) as u64;
        if elapsed_ms < 340 {
            ui.ctx().request_repaint_after(Duration::from_millis(16));
            let (bx, bw) = grid.span(0, 7);
            let badge_rect = Rect::from_min_max(
                pos2(bx, rect.top() + m),
                pos2((bx + bw).min(rect.right() - m), rect.bottom() - m),
            );
            let (bx, bw) = (badge_rect.min.x, badge_rect.width());
            let (top, h) = (badge_rect.min.y, badge_rect.height());
            let tgt = (bx, top, bw, h);
            let view = BADGE_VIEW;
            for (i, stripe) in [logo::C_POLY, logo::E_POLY, logo::K_POLY].iter().enumerate() {
                let lag = i as f32 * 40.0;
                let k = ((elapsed_ms as f32 - lag) / 220.0).clamp(0.0, 1.0);
                if k <= 0.0 {
                    continue;
                }
                // Screen extent of the stripe in the badge, then
                // extended to the right window edge.
                let (mut x0, mut x1) = (f32::INFINITY, f32::NEG_INFINITY);
                let (mut y0, mut y1) = (f32::INFINITY, f32::NEG_INFINITY);
                for &(x, y) in stripe.points {
                    let (px, py) = logo::place(tgt, view, (x, y));
                    x0 = x0.min(px);
                    x1 = x1.max(px);
                    y0 = y0.min(py);
                    y1 = y1.max(py);
                }
                let right = rect.right() - m;
                let left = right - (right - x0) * k;
                painter.rect_filled(
                    Rect::from_min_max(pos2(left, y0), pos2(right, y1)),
                    0.0,
                    egui::Color32::from_rgb(stripe.rgb.0, stripe.rgb.1, stripe.rgb.2),
                );
                let _ = x1;
            }
            if elapsed_ms < 220 {
                return;
            }
        } else {
            s.eject_anim = None;
        }
    }

    // Strip geometry: rule + 74 pt cells + bottom margin, only
    // when recent cartridges exist.
    let has_strip = !s.recents.is_empty();
    let strip_h = if has_strip { 1.0 + 74.0 } else { 0.0 };
    let content_bottom = rect.bottom() - m - strip_h - if has_strip { 48.0 } else { 0.0 };
    let top = rect.top() + m;

    // Badge on c1–c7, fitted from the top margin down to the
    // rule (minus 48 px), scaled to contain.
    let (bx, bw) = grid.span(0, 7);
    let badge_rect = Rect::from_min_max(
        pos2(bx, top),
        pos2((bx + bw).min(rect.right() - m), content_bottom.max(top + 1.0)),
    );
    // Drag over: the stripes rev 12 px to the right.
    let rev = if drag_over { 12.0 } else { 0.0 };
    if badge_rect.width() > 1.0 && badge_rect.height() > 1.0 {
        painter.add(badge_mesh(&logo::U_POLY, badge_rect, 0.0));
        painter.add(badge_mesh(&logo::C_POLY, badge_rect, rev));
        painter.add(badge_mesh(&logo::E_POLY, badge_rect, rev));
        painter.add(badge_mesh(&logo::K_POLY, badge_rect, rev));
    }

    // Compute the exact rendered vertical bounds of the U ink so
    // the lockup hangs from the U's top edge and the cue stands
    // on the U's baseline at every aspect ratio.
    let badge_tgt = (badge_rect.min.x, badge_rect.min.y, badge_rect.width(), badge_rect.height());
    let (_, u_top) = logo::place(badge_tgt, BADGE_VIEW, (212.0, 112.0));
    let (_, u_bottom) = logo::place(badge_tgt, BADGE_VIEW, (200.0, 400.0));

    // Two-line lockup top-aligned with the U, at c9–c12.
    let (lx, lw) = grid.span(8, 12);
    let size = display_pt(rect.width());
    let lockup = egui::FontId::new(size, bold_family());
    let lockup_reg = egui::FontId::new(size, egui::FontFamily::Proportional);
    painter.text(
        pos2(lx, u_top),
        Align2::LEFT_TOP,
        "uplcrane",
        lockup,
        INK,
    );
    painter.text(
        pos2(lx, u_top + size * 1.1),
        Align2::LEFT_TOP,
        "player",
        lockup_reg,
        INK,
    );

    // Drop cue bottom-aligned with the U baseline.
    let cue = if drag_over { "Release to boot." } else { "Drop a .zflat or .flatz cartridge anywhere." };
    let cue_font = egui::FontId::new(BODY_PT, bold_family());
    let chord_font = FontId::monospace(MONO_PT);
    let cue_lines = if shelved.is_some() { 3.0 } else { 2.0 };
    let cue_top = (u_bottom - cue_lines * 18.0).max(u_top + size * 2.3);
    painter.text(pos2(lx, cue_top), Align2::LEFT_TOP, cue, cue_font.clone(), INK);
    painter.text(pos2(lx, cue_top + 18.0), Align2::LEFT_TOP, "Open…  ⌘O", chord_font.clone(), INK_2);
    // After an eject, one resume line under the cue.
    if let Some(sh) = &shelved {
        let resume = format!("Resume {} at tic {}  ⌘Z", sh.title, sh.tic);
        let resp = ui.interact(
            Rect::from_min_size(pos2(lx, cue_top + 36.0), vec2(lw, 18.0)),
            ui.id().with("idle-resume"),
            egui::Sense::click(),
        );
        painter.text(
            pos2(lx, cue_top + 36.0),
            Align2::LEFT_TOP,
            resume,
            cue_font.clone(),
            if resp.hovered() { INV_HOVER } else { INK },
        );
        if resp.clicked() {
            actions.push(UiAction::Resume);
        }
    }

    // Clicking the badge opens the picker; it is the drop target.
    let badge_resp = ui.interact(
        badge_rect,
        ui.id().with("idle-badge"),
        egui::Sense::click(),
    );
    if badge_resp.clicked() {
        actions.push(UiAction::OpenCartridge);
    }

    if !has_strip {
        return;
    }

    // 1 px white rule across c1–c12, snapped to physical pixels.
    let rule_y = (rect.bottom() - m - 74.0) * ppp / ppp;
    let rule_y = (rule_y * ppp).round() / ppp;
    painter.hline(
        grid.col_left(0)..=grid.col_left(12) + 0.0,
        rule_y,
        Stroke::new(grid.rule_px, INK),
    );

    // Label cell (c1–c2) + up to 5 recent cells below the rule.
    let label_y = rule_y + 12.0;
    painter.text(pos2(grid.col_left(0), label_y), Align2::LEFT_TOP, "Recent", cue_font.clone(), INK);
    painter.text(
        pos2(grid.col_left(0), label_y + 16.0),
        Align2::LEFT_TOP,
        "local only",
        chord_font.clone(),
        INK_2,
    );
    for (i, recent) in s.recents.iter().take(5).enumerate() {
        let (cx, cw) = grid.span(2 + i * 2, 4 + i * 2);
        let cell = Rect::from_min_size(pos2(cx - grid.bleed, rule_y), vec2(cw + 2.0 * grid.bleed, 74.0));
        let is_shelved = shelved.as_ref().is_some_and(|sh| sh.path == recent.path);
        let resp = ui.interact(cell, ui.id().with(("recent", i)), egui::Sense::click());
        if is_shelved {
            painter.rect_filled(cell, 0.0, INK);
        } else if resp.hovered() {
            painter.rect_filled(cell, 0.0, TINT_HOVER);
        }
        let (title_c, sub_c, date_c) = if is_shelved {
            (COBALT_INK, COBALT_INK, COBALT_INK)
        } else {
            (INK, INK, INK_2)
        };
        let tx = cx;
        if !recent.exists {
            painter.text(pos2(tx, label_y), Align2::LEFT_TOP, &recent.title, cue_font.clone(), MUTED);
            painter.text(pos2(tx, label_y + 16.0), Align2::LEFT_TOP, &recent.filename, FontId::proportional(BODY_PT), MUTED);
            painter.text(pos2(tx, label_y + 32.0), Align2::LEFT_TOP, "Not found", chord_font.clone(), MUTED);
        } else {
            painter.text(pos2(tx, label_y), Align2::LEFT_TOP, &recent.title, cue_font.clone(), title_c);
            painter.text(pos2(tx, label_y + 16.0), Align2::LEFT_TOP, &recent.filename, FontId::proportional(BODY_PT), sub_c);
            painter.text(pos2(tx, label_y + 32.0), Align2::LEFT_TOP, &recent.last_played, chord_font.clone(), date_c);
            if is_shelved {
                painter.text(pos2(tx, label_y + 48.0), Align2::LEFT_TOP, "⌘Z", chord_font.clone(), COBALT_INK);
            }
        }
        if resp.clicked() {
            if !recent.exists {
                // Missing file: open the picker to locate it.
                actions.push(UiAction::OpenCartridge);
            } else if is_shelved {
                actions.push(UiAction::Resume);
            } else {
                actions.push(UiAction::OpenRecent(recent.path.clone()));
            }
        }
    }
}

/// C · E · K loader: the brand stripes are the only progress
/// bar. C fills on read, E on expand/decode, K on boot to the
/// first frame — each only when its stage really finishes.
fn loader(ui: &mut Ui, rect: Rect, stage: LoadStage, name: &str) {
    let ppp = ui.ctx().pixels_per_point();
    let grid = swiss_grid(rect.min.x, rect.min.y, rect.width(), rect.height(), ppp);
    let painter = ui.painter().clone();
    let (bx, bw) = grid.span(0, 7);
    let badge_rect = Rect::from_min_max(
        pos2(bx, rect.top() + grid.margin),
        pos2(
            bx + bw,
            (rect.bottom() - grid.margin - 122.0).max(rect.top() + grid.margin + 1.0),
        ),
    );
    let done = match stage {
        LoadStage::Reading => 0,
        LoadStage::Decoding | LoadStage::Lowering => 1,
        LoadStage::Compiling => 2,
        LoadStage::Initializing => 3,
    };
    painter.add(badge_mesh(&logo::U_POLY, badge_rect, 0.0));
    for (i, stripe) in [logo::C_POLY, logo::E_POLY, logo::K_POLY].iter().enumerate() {
        if i < done {
            painter.add(badge_mesh(stripe, badge_rect, 0.0));
        }
    }
    let (lx, _) = grid.span(8, 12);
    let label = stage_label(stage, name);
    painter.text(
        pos2(lx, badge_rect.bottom() - 32.0),
        Align2::LEFT_TOP,
        label,
        egui::FontId::new(BODY_PT, bold_family()),
        INK,
    );
    painter.text(
        pos2(lx, badge_rect.bottom() - 16.0),
        Align2::LEFT_TOP,
        dash(name),
        FontId::monospace(MONO_PT),
        INK_2,
    );
    painter.text(
        pos2(lx, badge_rect.bottom()),
        Align2::LEFT_TOP,
        format!("Step {} of 5", stage_index(stage)),
        FontId::monospace(MONO_PT),
        INK_2,
    );
}

/// Auto-hiding bottom bar on the same 12 columns as the strip,
/// so the rule and the columns line up across states: 1 px
/// rule + 40 px row with `← Eject ⌘⌫` (c1–c2), the now-playing
/// line (c3–c8), Resume while paused (c9–c10), and `⌘K`
/// right-aligned (c11–c12).
fn bottom_bar(ctx: &Context, rect: Rect, _s: &mut UiState, state: &SharedState, actions: &mut Vec<UiAction>) {
    let ppp = ctx.pixels_per_point();
    let grid = swiss_grid(rect.min.x, rect.min.y, rect.width(), rect.height(), ppp);
    let paused = matches!(state.phase, RuntimePhase::Paused);
    let t = &state.telemetry;
    let bg = if paused {
        egui::Color32::from_rgba_unmultiplied(0x0B, 0x2F, 0xD8, 235)
    } else {
        egui::Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 224)
    };
    let bar_h = 41.0;
    let band = Rect::from_min_max(
        pos2(rect.min.x + grid.margin, rect.bottom() - grid.margin - bar_h),
        pos2(rect.right() - grid.margin, rect.bottom() - grid.margin),
    );
    if band.width() <= 0.0 {
        return;
    }
    egui::Area::new("bottom-bar".into())
        .fixed_pos(band.min)
        .show(ctx, |ui| {
            ui.set_min_size(vec2(band.width(), bar_h));
            ui.set_max_size(vec2(band.width(), bar_h));
            ui.painter().rect_filled(
                Rect::from_min_size(ui.min_rect().min, vec2(band.width(), bar_h)),
                0.0,
                bg,
            );
            // 1 px rule across c1–c12.
            let (rx, rw) = grid.span(0, 12);
            let y = ui.min_rect().min.y;
            ui.painter().hline(rx..=(rx + rw), y, Stroke::new(grid.rule_px, INK));
            ui.horizontal(|ui| {
                ui.set_min_height(40.0);
                let (ex, ew) = grid.span(0, 2);
                let _ = (ex, ew);
                if ui
                    .button(RichText::new("← Eject  ⌘⌫").size(BODY_PT).color(INK))
                    .on_hover_text(format!("Eject {} and return to uplcrane player", dash(&t.title)))
                    .clicked()
                {
                    actions.push(UiAction::Eject);
                }
                let (nx, nw) = grid.span(2, 8);
                let _ = (nx, nw);
                let hz = if t.target_hz > 0.0 {
                    format!("{:.0} Hz", t.target_hz)
                } else {
                    "Uncapped".to_string()
                };
                let now_playing = if paused {
                    format!("{}   Paused   tic {}", dash(&t.title), fmt_int(t.tic_count as i64))
                } else {
                    format!("{}   {hz}   tic {}", dash(&t.title), fmt_int(t.tic_count as i64))
                };
                ui.label(RichText::new(now_playing).monospace().size(MONO_PT).color(INK_2));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .button(RichText::new("⌘K").monospace().size(MONO_PT).color(INK_2))
                        .clicked()
                    {
                        actions.push(UiAction::TogglePalette);
                    }
                    if paused && ui.button(RichText::new("Resume  ⌘P").size(BODY_PT).color(INK)).clicked() {
                        actions.push(UiAction::TogglePause);
                    }
                });
            });
        });
}

/// `⌘K` command palette: one text field over every action,
/// recent cartridge, and setting, with the chord on the right.
/// Opening it pauses the game; closing it resumes, unless the
/// picked command keeps it paused.
fn palette_window(ctx: &Context, s: &mut UiState, state: &SharedState, actions: &mut Vec<UiAction>) {
    let t = &state.telemetry;
    let phase = &state.phase;
    let loaded = matches!(phase, RuntimePhase::Running | RuntimePhase::Paused);
    let paused = matches!(phase, RuntimePhase::Paused);
    let shelved = state.shelf.clone();
    let mut entries: Vec<(&str, &str, UiAction)> = vec![
        ("Open cartridge…", "⌘O", UiAction::OpenCartridge),
        ("Add asset pack…", "⌥⌘O", UiAction::OpenAsset),
        ("Pause / Resume", "⌘P", UiAction::TogglePause),
        ("Eject cartridge", "⌘⌫", UiAction::Eject),
        ("Command palette", "⌘K", UiAction::TogglePalette),
        ("Keyboard shortcuts", "⌘/", UiAction::ToggleShortcuts),
        ("Shader: Pixel", "⌘G", UiAction::SetShader(ShaderMode::Pixel)),
        ("Shader: Scanlines", "⌘G", UiAction::SetShader(ShaderMode::Scanlines)),
        ("Shader: CRT", "⌘G", UiAction::SetShader(ShaderMode::Crt)),
        ("Surround: Dark Room", "", UiAction::SetSurround(Surround::DarkRoom)),
        ("Surround: Cobalt", "", UiAction::SetSurround(Surround::Cobalt)),
        ("Fullscreen", "F11", UiAction::ToggleFullscreen),
        ("Save screenshot", "", UiAction::SaveScreenshot),
        ("Show inspector", "⌘E", UiAction::ToggleInspector),
    ];
    if paused {
        entries.push(("Reset", "", UiAction::Reset));
        entries.push(("Step one tic", "", UiAction::StepOneTic));
        entries.push(("Clock: Native", "", UiAction::SetClock(ClockMode::Native)));
        entries.push(("Clock: 35 Hz", "", UiAction::SetClock(ClockMode::Hz35)));
        entries.push(("Clock: 60 Hz", "", UiAction::SetClock(ClockMode::Hz60)));
        entries.push(("Clock: Uncapped", "", UiAction::SetClock(ClockMode::Uncapped)));
        entries.push(("Record from reset", "", UiAction::StartRecording));
        entries.push(("Verify replay…", "", UiAction::VerifyReplay));
    }
    if shelved.is_some() && !loaded {
        entries.push(("Resume shelved cartridge", "⌘Z", UiAction::Resume));
        entries.push(("Discard shelf", "", UiAction::DiscardShelf));
    }
    let _ = t;
    egui::Window::new("palette")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_TOP, vec2(0.0, 64.0))
        .fixed_size(vec2(420.0, 320.0))
        .show(ctx, |ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut s.palette_query)
                    .hint_text("eject, shader crt, clock 60, open doom…")
                    .desired_width(396.0),
            );
            // Focus the field on open.
            if s.palette_query.is_empty() {
                resp.request_focus();
            }
            let q = s.palette_query.to_lowercase();
            let mut shown = 0;
            ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                for (name, chord, action) in &entries {
                    if !q.is_empty()
                        && !name.to_lowercase().contains(&q)
                        && !chord.to_lowercase().contains(&q)
                    {
                        continue;
                    }
                    shown += 1;
                    ui.horizontal(|ui| {
                        if ui.button(*name).clicked() {
                            actions.push(action.clone());
                            s.palette_open = false;
                            s.palette_query.clear();
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new(*chord).monospace().size(MONO_PT).color(INK_2));
                        });
                    });
                }
                for r in s.recents.clone() {
                    let name = format!("Open recent: {}", r.title);
                    if !q.is_empty() && !name.to_lowercase().contains(&q) {
                        continue;
                    }
                    shown += 1;
                    if ui.button(&name).clicked() {
                        actions.push(UiAction::OpenRecent(r.path.clone()));
                        s.palette_open = false;
                        s.palette_query.clear();
                    }
                }
            });
            if shown == 0 {
                ui.label(RichText::new("No match").color(INK_2));
            }
            if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                // Enter runs the first visible command.
                let q = s.palette_query.to_lowercase();
                if let Some((_, _, action)) = entries.iter().find(|(name, chord, _)| {
                    q.is_empty() || name.to_lowercase().contains(&q) || chord.to_lowercase().contains(&q)
                }) {
                    actions.push(action.clone());
                    s.palette_open = false;
                    s.palette_query.clear();
                }
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                s.palette_open = false;
                s.palette_query.clear();
            }
        });
}

/// Keyboard-shortcuts sheet, generated from the same action
/// registry as the palette and menus.
fn shortcuts_window(ctx: &Context, s: &mut UiState, actions: &mut Vec<UiAction>) {
    egui::Window::new("shortcuts")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .fixed_size(vec2(420.0, 380.0))
        .show(ctx, |ui| {
            ui.label(RichText::new("Keyboard Shortcuts").size(TITLE_PT).color(INK));
            ui.add_space(SP_8);
            for (action, chord) in [
                ("Open cartridge", "⌘O / Ctrl+Shift+O"),
                ("Eject / Discard", "⌘⌫ / Ctrl+Shift+Backspace"),
                ("Resume shelved", "⌘Z / Ctrl+Shift+Z"),
                ("Pause / Resume", "⌘P / Ctrl+Shift+P"),
                ("Command palette", "⌘K / Ctrl+Shift+K"),
                ("Cycle shader", "⌘G / Ctrl+Shift+G"),
                ("Fullscreen", "F11 (⌃⌘F on macOS)"),
                ("Inspector", "⌘E / Ctrl+Shift+E"),
                ("Release pointer", "Hold Esc 1 s"),
                ("Close palette / sheet", "Esc"),
            ] {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(action).color(INK));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(chord).monospace().size(MONO_PT).color(INK_2));
                    });
                });
            }
            ui.add_space(SP_16);
            if ui.button("Close").clicked() {
                actions.push(UiAction::ToggleShortcuts);
                let _ = s;
            }
        });
}

fn inspector(ui: &mut Ui, s: &mut UiState, state: &SharedState, actions: &mut Vec<UiAction>) {
    let t = &state.telemetry;
    let phase = &state.phase;
    let has_guest = matches!(
        phase,
        RuntimePhase::Running | RuntimePhase::Paused | RuntimePhase::VerifyingReplay { .. }
    );

    section(ui, "Cartridge", true);
    if !has_guest {
        ui.label(RichText::new("No cartridge loaded").color(MUTED));
    } else {
        kv(ui, "Title", dash(&t.title)).on_hover_text(&t.cartridge_path);
        kv_num(ui, "Format", dash(&t.source_format));
        kv(ui, "ABI", &kind_label(t));
        kv(ui, "Program", dash(&t.program_name));
        kv_num(ui, ".flat size", &fmt_bytes(t.flat_size_bytes));
        kv_num(ui, "SHA-256 prefix", dash(&t.flat_sha256_prefix));
        kv(ui, "Asset", dash(&t.asset_name));
        if t.asset_size_bytes > 0 {
            kv_num(ui, "Asset size", &fmt_bytes(t.asset_size_bytes));
        }

        section(ui, "Cranelift Lazy Tier-2 JIT", false);
        kv_num(
            ui,
            "Functions",
            &format!("{} / {}", fmt_int(t.compiled_funcs as i64), fmt_int(t.total_funcs as i64)),
        );
        kv_num(ui, "Native code", &fmt_bytes(t.code_bytes));
        kv_num(ui, "Decode", &fmt_ms(t.decode_ms));
        kv_num(ui, "Lower IR", &fmt_ms(t.ir_lower_ms));
        kv_num(ui, "JIT entry", &fmt_ms(t.jit_init_ms));
        kv_num(ui, "Guest init", &fmt_ms(t.guest_init_ms));
        kv_num(
            ui,
            "Startup total",
            &fmt_ms(t.decode_ms + t.ir_lower_ms + t.jit_init_ms + t.guest_init_ms),
        );

        section(ui, "Execution", false);
        let status = match phase {
            RuntimePhase::Paused => "Paused",
            RuntimePhase::VerifyingReplay { .. } => "Verifying replay",
            _ => "Running",
        };
        kv(ui, "Status", status);
        clock_control(ui, s, actions);
        kv_num(ui, "Frame rate", &format!("{:.1} fps", t.fps));
        kv_num(ui, "Tic time", &fmt_ms(t.tick_ms));
        kv_num(ui, "Clock target", &fmt_hz(t.target_hz));
        kv_num(ui, "Tic", &fmt_int(t.tic_count as i64));
        kv_num(ui, "Gametic", &fmt_int(t.gametic));
        if t.is_state_snapshot {
            kv_num(ui, "State record", dash(&t.snapshot_magic));
            kv_num(ui, "Record size", &fmt_bytes(t.snapshot_size_bytes));
        } else {
            kv_num(ui, "Resolution", &format!("{} x {}", t.fb_width, t.fb_height));
        }
        let label = if t.is_state_snapshot { "State SHA-256" } else { "Frame SHA-256" };
        hash_block(ui, &mut s.copied, "frame-hash", label, &t.frame_sha256, TEXT, 4);
    }

    section(ui, "Deterministic Replay", false);
    replay_section(ui, s, t, phase, has_guest, actions);
    ui.add_space(SP_16);
}

/// Tic clock picker, full inspector width. Lives here rather
/// than in the toolbar: it is a run setting, not a game control.
fn clock_control(ui: &mut Ui, s: &mut UiState, actions: &mut Vec<UiAction>) {
    ui.add_space(SP_4);
    if let Some(mode) = segmented(
        ui,
        "clock",
        s.clock,
        &[
            (ClockMode::Native, "Native"),
            (ClockMode::Hz35, "35 Hz"),
            (ClockMode::Hz60, "60 Hz"),
            (ClockMode::Uncapped, "Uncapped"),
        ],
        Some(ui.available_width()),
    ) {
        s.clock = mode;
        actions.push(UiAction::SetClock(mode));
    }
    ui.add_space(SP_4);
}

fn replay_section(
    ui: &mut Ui,
    s: &mut UiState,
    t: &TelemetrySnapshot,
    phase: &RuntimePhase,
    has_guest: bool,
    actions: &mut Vec<UiAction>,
) {
    let verifying = matches!(phase, RuntimePhase::VerifyingReplay { .. });
    let can_record = has_guest && !verifying;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = SP_8;
        if t.is_recording {
            if control(ui, "Stop", Kind::Secondary, !verifying, 72.0).clicked() {
                actions.push(UiAction::StopRecording);
            }
        } else if control(ui, "Record", Kind::Secondary, can_record, 72.0)
            .on_hover_text("Restart the cartridge and record input from tic 0")
            .clicked()
        {
            actions.push(UiAction::StartRecording);
        }
        let can_verify = can_record && (t.is_recording || t.recorded_tics > 0);
        if control(ui, "Verify Replay", Kind::Secondary, can_verify, 0.0).clicked() {
            actions.push(UiAction::VerifyReplay);
        }
    });
    ui.add_space(SP_8);

    if let RuntimePhase::VerifyingReplay { current, total } = phase {
        kv_num(
            ui,
            "Verifying",
            &format!("{} / {} tics", fmt_int(*current as i64), fmt_int(*total as i64)),
        );
        progress_bar(ui, *current, *total);
        return;
    }
    if t.is_recording {
        kv(ui, "Status", "Recording");
        kv_num(ui, "Tics", &fmt_int(t.recorded_tics as i64));
    } else if t.recorded_tics > 0 {
        kv_num(ui, "Recorded tics", &fmt_int(t.recorded_tics as i64));
        hash_block(ui, &mut s.copied, "rec-hash", "Final SHA-256", &t.recorded_final_sha256, TEXT, 4);
    } else if t.replay_result.is_none() {
        ui.label(RichText::new("Nothing recorded").color(MUTED));
    }
    match &t.replay_result {
        Some(ReplayVerification::Match { tics, sha256, elapsed_ms }) => {
            ui.add_space(SP_8);
            kv_colored(ui, "Result", "Match", false, OK);
            kv_num(ui, "Verified tics", &fmt_int(*tics as i64));
            kv_num(ui, "Elapsed", &fmt_ms(*elapsed_ms));
            hash_block(ui, &mut s.copied, "match-hash", "Verified SHA-256", sha256, TEXT, 4);
        }
        Some(ReplayVerification::Mismatch { tics, expected, actual }) => {
            ui.add_space(SP_8);
            kv_colored(ui, "Result", "Mismatch", false, ERROR);
            kv_num(ui, "At tic", &fmt_int(*tics as i64));
            hash_block(ui, &mut s.copied, "expected-hash", "Expected", expected, TEXT, 4);
            hash_block(ui, &mut s.copied, "actual-hash", "Actual", actual, ERROR, 4);
        }
        None => {}
    }
}

fn viewport(ui: &mut Ui, rect: Rect, s: &mut UiState, state: &SharedState, actions: &mut Vec<UiAction>) {
    let t = &state.telemetry;
    match &state.phase {
        RuntimePhase::Empty => {
            idle_screen(ui, rect, s, state, actions);
        }
        RuntimePhase::Loading(stage) => {
            loader(ui, rect, *stage, &s.loading_name);
        }
        RuntimePhase::AssetRequired { kind, expected_extensions } => {
            let highlight = matches!(drop_label(&s.drag_paths), Some(_));
            centered_card(ui, rect, vec2(456.0, 172.0), highlight, |ui| {
                title(ui, "Asset pack required", TEXT);
                ui.add_space(SP_8);
                let who = if t.title.is_empty() { kind.to_string() } else { t.title.clone() };
                body(ui, &format!("{who} needs a {} file.", or_list(expected_extensions)), TEXT_2);
                body(ui, "Dropping the file onto this window loads it immediately.", TEXT_2);
                ui.add_space(SP_16);
                if control(ui, "Select Asset Pack", Kind::Primary, true, 0.0).clicked() {
                    actions.push(UiAction::OpenAsset);
                }
            });
        }
        RuntimePhase::Error(msg) => {
            centered_card(ui, rect, vec2(520.0, 196.0), false, |ui| {
                title(ui, "Cartridge stopped with an error", ERROR);
                ui.add_space(SP_8);
                ScrollArea::vertical().max_height(64.0).show(ui, |ui| {
                    body(ui, msg, TEXT_2);
                });
                ui.add_space(SP_16);
                if control(ui, "Open Cartridge", Kind::Primary, true, 0.0).clicked() {
                    actions.push(UiAction::OpenCartridge);
                }
            });
        }
        RuntimePhase::VerifyingReplay { current, total } => {
            centered_column(ui, rect, 320.0, 64.0, |ui| {
                ui.label(RichText::new("Verifying replay").color(TEXT));
                ui.add_space(SP_4);
                ui.label(
                    RichText::new(format!("{} / {} tics", fmt_int(*current as i64), fmt_int(*total as i64)))
                        .monospace()
                        .color(TEXT_2),
                );
                ui.add_space(SP_8);
                progress_bar(ui, *current, *total);
            });
        }
        RuntimePhase::Running | RuntimePhase::Paused => {
            if t.is_state_snapshot {
                snapshot_view(ui, rect, s, t, matches!(state.phase, RuntimePhase::Paused));
            }
        }
    }
}

/// Engineering view for guests that publish a state record
/// instead of pixels: live counters, digest, and raw bytes.
fn snapshot_view(ui: &mut Ui, area: Rect, s: &mut UiState, t: &TelemetrySnapshot, paused: bool) {
    let width = (area.width() - 2.0 * SP_24).clamp(0.0, 600.0);
    let col = Rect::from_min_size(
        pos2((area.center().x - width / 2.0).round(), area.top() + SP_24),
        vec2(width, area.height() - 2.0 * SP_24),
    );
    ui.scope_builder(UiBuilder::new().max_rect(col), |ui| {
        ScrollArea::vertical().show(ui, |ui| {
            ui.horizontal(|ui| {
                title(ui, dash(&t.title), TEXT);
                if paused {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new("Paused").color(TEXT_2));
                    });
                }
            });
            ui.add_space(SP_4);
            body(
                ui,
                &format!(
                    "This guest publishes a {} state record instead of pixels. Values below are read from the live record.",
                    dash(&t.snapshot_magic)
                ),
                TEXT_2,
            );
            ui.add_space(SP_16);
            kv_num(ui, "Tic", &fmt_int(t.tic_count as i64));
            kv_num(ui, "Gametic", &fmt_int(t.gametic));
            kv_num(ui, "Record", dash(&t.snapshot_magic));
            kv_num(ui, "Record size", &fmt_bytes(t.snapshot_size_bytes));
            kv_num(ui, "Tic time", &fmt_ms(t.tick_ms));
            if !t.snapshot_detail.is_empty() {
                kv_num(ui, "Parsed", &t.snapshot_detail);
            }
            ui.add_space(SP_8);
            let per_line = if ui.available_width() >= 520.0 { 8 } else { 4 };
            hash_block(ui, &mut s.copied, "state-hash", "State SHA-256", &t.frame_sha256, TEXT, per_line);

            if !t.snapshot_head.is_empty() {
                ui.add_space(SP_16);
                hairline(ui);
                ui.add_space(SP_12);
                ui.label(
                    RichText::new(format!("First {} bytes", t.snapshot_head.len())).color(TEXT_2),
                );
                ui.add_space(SP_4);
                let per_row = if ui.available_width() >= 560.0 { 16 } else { 8 };
                ui.label(hex_dump_job(&t.snapshot_head, per_row));
            }
        });
    });
}

fn hex_dump_job(bytes: &[u8], per_row: usize) -> LayoutJob {
    let mut job = LayoutJob::default();
    let fmt = |color| TextFormat::simple(FontId::monospace(MONO_PT), color);
    for (i, (offset, hex, ascii)) in hex_rows(bytes, per_row).into_iter().enumerate() {
        if i > 0 {
            job.append("\n", 0.0, fmt(TEXT));
        }
        job.append(&offset, 0.0, fmt(MUTED));
        job.append(&hex, SP_16, fmt(TEXT));
        job.append(&ascii, SP_16, fmt(TEXT_2));
    }
    job
}

/// What releasing the current drag would do, or `None` when
/// nothing in it is loadable.
fn drop_label(paths: &[PathBuf]) -> Option<&'static str> {
    if paths.is_empty() {
        return None;
    }
    match classify_drop(paths) {
        DropKind::Cartridge { asset: Some(_), .. } => Some("Drop to open cartridge with asset"),
        DropKind::Cartridge { asset: None, .. } => Some("Drop to open cartridge"),
        DropKind::Asset(_) => Some("Drop to attach asset"),
        DropKind::Ignore => None,
    }
}

fn drop_overlay(ctx: &Context, area: Rect, paths: &[PathBuf]) {
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::new("drop-overlay")));
    let label = drop_label(paths);
    let zone = area.shrink(VIEWPORT_INSET_PT);
    let stroke = if label.is_some() { ACCENT } else { HAIRLINE };
    painter.rect(
        zone,
        CARD_RADIUS,
        CANVAS.gamma_multiply(0.92),
        Stroke::new(1.0_f32, stroke),
        StrokeKind::Inside,
    );
    painter.text(
        zone.center(),
        Align2::CENTER_CENTER,
        label.unwrap_or("Unsupported file type"),
        FontId::proportional(TITLE_PT),
        if label.is_some() { TEXT } else { TEXT_2 },
    );
}

// ---------------------------------------------------------------
// Drops

/// Drop classification result for the app shell.
#[derive(Debug, Clone, PartialEq)]
pub enum DropKind {
    Cartridge { path: PathBuf, asset: Option<PathBuf> },
    Asset(PathBuf),
    Ignore,
}

/// Classify dropped paths: a cartridge plus an optional asset,
/// a lone asset, or nothing usable.
pub fn classify_drop(paths: &[PathBuf]) -> DropKind {
    let mut cartridge: Option<PathBuf> = None;
    let mut asset: Option<PathBuf> = None;
    for path in paths {
        if crate::cartridge::is_asset_path(path) {
            if asset.is_none() {
                asset = Some(path.clone());
            }
        } else if crate::cartridge::is_cartridge_path(path) {
            if cartridge.is_none() {
                cartridge = Some(path.clone());
            }
        }
    }
    match (cartridge, asset) {
        (Some(path), asset) => DropKind::Cartridge { path, asset },
        (None, Some(asset)) => DropKind::Asset(asset),
        (None, None) => DropKind::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_classification_pairs_cartridge_and_asset() {
        let drops = vec![
            PathBuf::from("game.wad.gz"),
            PathBuf::from("doom_guest.flat"),
        ];
        assert_eq!(
            classify_drop(&drops),
            DropKind::Cartridge {
                path: PathBuf::from("doom_guest.flat"),
                asset: Some(PathBuf::from("game.wad.gz")),
            }
        );
        assert_eq!(
            classify_drop(&[PathBuf::from("rom.sfc")]),
            DropKind::Asset(PathBuf::from("rom.sfc"))
        );
        assert_eq!(
            classify_drop(&[PathBuf::from("notes.txt")]),
            DropKind::Ignore
        );
        assert_eq!(drop_label(&drops), Some("Drop to open cartridge with asset"));
        assert_eq!(drop_label(&[PathBuf::from("notes.txt")]), None);
    }

    #[test]
    fn starts_game_first_with_inspector_hidden() {
        let s = UiState::default();
        assert!(!s.show_inspector);
        assert_eq!(s.shader, ShaderMode::Pixel);
    }

    #[test]
    fn number_formatting() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(2048), "2.0 KB");
        assert_eq!(fmt_bytes(4_196_020), "4.2 MB");
        assert_eq!(fmt_ms(0.04), "0.0 ms");
        assert_eq!(fmt_ms(1234.56), "1234.6 ms");
        assert_eq!(fmt_int(0), "0");
        assert_eq!(fmt_int(999), "999");
        assert_eq!(fmt_int(1_234_567), "1,234,567");
        assert_eq!(fmt_int(-4200), "-4,200");
        assert_eq!(fmt_hz(35.0), "35 Hz");
        assert_eq!(fmt_hz(0.0), "Uncapped");
    }

    #[test]
    fn hash_lines_group_full_digest() {
        let h = "0123456789abcdef".repeat(4);
        let lines = hash_lines(&h, 4);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "01234567 89abcdef 01234567 89abcdef");
        assert_eq!(lines.concat().replace(' ', ""), h);
        assert_eq!(hash_lines(&h, 8).len(), 1);
    }

    #[test]
    fn hex_rows_align_short_tail() {
        let rows = hex_rows(b"CFSN\x00\x01", 4);
        assert_eq!(rows[0], ("0000".into(), "43 46 53 4e".into(), "CFSN".into()));
        assert_eq!(rows[1], ("0004".into(), "00 01      ".into(), "..".into()));
    }

    #[test]
    fn stage_labels_name_the_real_step() {
        assert_eq!(stage_label(LoadStage::Reading, "doom.zflat"), "Unpacking .zflat");
        assert_eq!(stage_label(LoadStage::Reading, "doom_guest.flat"), "Reading .flat");
        assert_eq!(stage_label(LoadStage::Compiling, ""), "Compiling JIT entry");
        assert_eq!(or_list(&[".wad".into(), ".wad.gz".into()]), ".wad or .wad.gz");
    }
}
