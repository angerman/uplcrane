//! egui layout: toolbar, central viewport states (empty, loading,
//! asset required, error, replay verification, state snapshot),
//! and the fixed-width inspector. Pure layout over a telemetry
//! snapshot; file dialogs and runtime commands stay in `gui.rs`.
//! Tokens and controls come from [`crate::theme`].

use std::path::PathBuf;

use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align, Align2, Context, FontId, Frame, Id, Layout, Margin, Rect, RichText, ScrollArea,
    SidePanel, Stroke, StrokeKind, TopBottomPanel, Ui, UiBuilder, pos2, vec2,
};

use crate::gpu::ShaderMode;
use crate::runtime::{
    ClockMode, LoadStage, ReplayVerification, RuntimePhase, SharedState, TelemetrySnapshot,
};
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
pub fn draw_ui(
    ctx: &Context,
    ui_state: &mut UiState,
    state: &SharedState,
    actions: &mut Vec<UiAction>,
) -> Rect {
    let t = &state.telemetry;
    let phase = &state.phase;
    let loaded = matches!(phase, RuntimePhase::Running | RuntimePhase::Paused);
    let paused = matches!(phase, RuntimePhase::Paused);

    TopBottomPanel::top("toolbar")
        .frame(Frame::NONE.fill(CHROME).inner_margin(Margin::symmetric(SP_12 as i8, SP_8 as i8)))
        .show(ctx, |ui| toolbar(ui, ui_state, loaded, paused, actions));

    if loaded && !ui_state.show_inspector {
        TopBottomPanel::bottom("status")
            .exact_height(CONTROL_H)
            .frame(Frame::NONE.fill(CHROME).inner_margin(Margin::symmetric(SP_12 as i8, 0)))
            .show(ctx, |ui| status_strip(ui, t, paused));
    }

    if ui_state.show_inspector {
        SidePanel::right("inspector")
            .exact_width(INSPECTOR_W)
            .resizable(false)
            .frame(Frame::NONE.fill(CHROME).inner_margin(Margin::symmetric(SP_12 as i8, 0)))
            .show(ctx, |ui| {
                ScrollArea::vertical().show(ui, |ui| {
                    Frame::NONE
                        .inner_margin(Margin::symmetric(SP_4 as i8, 0))
                        .show(ui, |ui| inspector(ui, ui_state, state, actions));
                });
            });
    }

    let rect = egui::CentralPanel::default()
        .frame(Frame::NONE)
        .show(ctx, |ui| {
            let rect = ui.max_rect();
            viewport(ui, rect, ui_state, state, actions);
            rect
        })
        .inner;

    if !ui_state.drag_paths.is_empty() && !matches!(phase, RuntimePhase::Empty) {
        drop_overlay(ctx, rect, &ui_state.drag_paths);
    }
    rect
}

fn toolbar(ui: &mut Ui, s: &mut UiState, loaded: bool, paused: bool, actions: &mut Vec<UiAction>) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = SP_8;
        if control(ui, "Open", Kind::Secondary, true, 0.0).clicked() {
            actions.push(UiAction::OpenCartridge);
        }
        if control(ui, "Attach Asset", Kind::Secondary, true, 0.0).clicked() {
            actions.push(UiAction::OpenAsset);
        }
        ui.add_space(SP_16);
        // Fixed width so Pause/Resume never shifts the toolbar.
        let label = if paused { "Resume" } else { "Pause" };
        if control(ui, label, Kind::Secondary, loaded, 76.0).clicked() {
            actions.push(UiAction::TogglePause);
        }
        if control(ui, "Step", Kind::Secondary, paused, 0.0)
            .on_hover_text("Advance one tic while paused")
            .clicked()
        {
            actions.push(UiAction::StepOneTic);
        }
        if control(ui, "Reset", Kind::Secondary, loaded, 0.0).clicked() {
            actions.push(UiAction::Reset);
        }
        ui.add_space(SP_16);
        if let Some(mode) = segmented(
            ui,
            "shader",
            s.shader,
            &[
                (ShaderMode::Pixel, "Pixel"),
                (ShaderMode::Scanlines, "Scanlines"),
                (ShaderMode::Crt, "CRT"),
            ],
            None,
        ) {
            s.shader = mode;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let hint = if s.show_inspector { "Hide telemetry" } else { "Show telemetry" };
            if control(ui, "Inspector", Kind::Toggle(s.show_inspector), true, 0.0)
                .on_hover_text(format!("{hint} ({INSPECTOR_SHORTCUT})"))
                .clicked()
            {
                actions.push(UiAction::ToggleInspector);
            }
            if control(ui, "Mute", Kind::Toggle(s.muted), true, 0.0).clicked() {
                s.muted = !s.muted;
                actions.push(UiAction::SetMuted(s.muted));
            }
        });
    });
}

fn status_strip(ui: &mut Ui, t: &TelemetrySnapshot, paused: bool) {
    ui.horizontal_centered(|ui| {
        ui.label(RichText::new(dash(&t.title)).color(TEXT_2));
        if paused {
            ui.label(RichText::new("Paused").color(TEXT));
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = SP_16;
            ui.label(RichText::new(format!("tic {}", fmt_int(t.tic_count as i64))).monospace().color(TEXT_2));
            ui.label(RichText::new(format!("{:.1} fps", t.fps)).monospace().color(TEXT_2));
        });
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
            let drop = (!s.drag_paths.is_empty()).then(|| drop_label(&s.drag_paths));
            let highlight = matches!(drop, Some(Some(_)));
            let pending = s.pending_asset.clone();
            let h = if pending.is_some() { 196.0 } else { 172.0 };
            centered_card(ui, rect, vec2(456.0, h), highlight, |ui| {
                let heading = match drop {
                    Some(Some(label)) => label,
                    Some(None) => "Unsupported file type",
                    None => "Open a cartridge",
                };
                title(ui, heading, TEXT);
                ui.add_space(SP_8);
                body(ui, "Drop a .zflat cartridge or a .flat program onto this window.", TEXT_2);
                body(ui, "Asset packs (.wad, .sfc, .dhb1) can be dropped with it or after it.", TEXT_2);
                if let Some(asset) = &pending {
                    ui.add_space(SP_4);
                    body(ui, &format!("Asset ready: {asset}"), TEXT);
                }
                ui.add_space(SP_16);
                if control(ui, "Open Cartridge", Kind::Primary, true, 0.0).clicked() {
                    actions.push(UiAction::OpenCartridge);
                }
            });
        }
        RuntimePhase::Loading(stage) => {
            centered_column(ui, rect, 360.0, 72.0, |ui| {
                ui.horizontal(|ui| {
                    // Centre the spinner + label pair as one unit.
                    let label = stage_label(*stage, &s.loading_name);
                    let w = text_galley(ui, label, FontId::proportional(BODY_PT)).size().x + 16.0 + SP_8;
                    ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
                    ui.add(egui::Spinner::new().size(16.0).color(TEXT_2));
                    ui.label(RichText::new(label).color(TEXT));
                });
                ui.add_space(SP_4);
                body(ui, dash(&s.loading_name), TEXT_2);
                ui.label(
                    RichText::new(format!("Step {} of 5", stage_index(*stage))).color(MUTED),
                );
            });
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
