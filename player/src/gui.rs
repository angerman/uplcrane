//! Interactive front end: winit window, wgpu presentation,
//! egui toolbar/inspector, keyboard/mouse/gamepad forwarding
//! to the JIT worker, and drag-and-drop cartridge loading.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{Window, WindowAttributes, WindowId};

use crate::cartridge::is_asset_path;
use crate::gpu::{GpuState, Presentation, ShaderMode, fit_rect};
use crate::theme::{INSPECTOR_W, VIEWPORT_INSET_PT, apply_theme};
use crate::input::{GamepadPoller, InputEvent, LiveInput};
use crate::runtime::{
    ClockMode, FrameWaker, RuntimeCommand, RuntimeHandle, RuntimePhase,
    spawn_runtime_with_waker,
};
use crate::ui::{
    DropKind, UiAction, UiState, classify_drop, draw_ui,
};

/// Initial window: a calm 4:3 game-first canvas with the
/// inspector closed.
const DEFAULT_WINDOW: (f64, f64) = (960.0, 720.0);
/// Smallest window that still fits the full toolbar.
const MIN_WINDOW: (f64, f64) = (840.0, 560.0);
/// Bounded present retries after a recoverable surface error.
const MAX_PRESENT_RETRIES: u8 = 4;
/// Delay between present retries (about one frame at 60 Hz).
const PRESENT_RETRY_DELAY: Duration = Duration::from_millis(16);

/// Whether a key press toggles the inspector: Cmd+I (Ctrl+I off
/// macOS) always, and a bare I only while no guest is loaded
/// (neither running nor paused), because I is a game key (DOOM `i`,
/// SNES X) and paused guests accept input for stepping/resuming.
fn is_inspector_shortcut(code: KeyCode, mods: ModifiersState, guest_loaded: bool) -> bool {
    if code != KeyCode::KeyI {
        return false;
    }
    let primary = if cfg!(target_os = "macos") { ModifiersState::SUPER } else { ModifiersState::CONTROL };
    mods == primary || (mods.is_empty() && !guest_loaded)
}

/// User event for the winit event loop. On macOS, Finder
/// "Open With" / double-click / Dock drops arrive as
/// `kAEOpenDocuments` Apple Events (see the `objc2` handler
/// below) and are forwarded through an `EventLoopProxy`.
#[derive(Debug)]
pub enum AppEvent {
    OpenFiles(Vec<PathBuf>),
    /// The JIT worker published a new framebuffer generation,
    /// a phase change, or fresh telemetry (coalesced by
    /// `FrameWaker`): redraw once, on demand.
    FrameReady,
}

/// Gamepad poll cadence: tight while a guest runs so input
/// stays responsive with no keyboard/mouse events, relaxed
/// otherwise so an idle window costs nothing.
fn gamepad_poll_cadence(phase: &RuntimePhase) -> Duration {
    if matches!(phase, RuntimePhase::Running) {
        Duration::from_millis(8)
    } else {
        Duration::from_millis(100)
    }
}

/// Map egui's per-frame `repaint_delay` (the ROOT viewport's
/// requested delay until the next repaint; `Duration::MAX`
/// means "no repaint requested", zero means "immediately")
/// to the `WaitUntil` deadline for the winit loop.
fn egui_repaint_deadline(now: Instant, repaint_delay: Duration) -> Option<Instant> {
    if repaint_delay == Duration::MAX {
        None
    } else {
        Some(now + repaint_delay)
    }
}

/// Register the native macOS open-documents handler. No-op on
/// other platforms, where `DroppedFile` window events (hot
/// corners of the window) are the only drag-and-drop path.
#[cfg(not(target_os = "macos"))]
fn register_open_documents_handler(_proxy: EventLoopProxy<AppEvent>) {}

/// Run the interactive player window.
pub fn run_gui(
    cartridge: Option<PathBuf>,
    asset: Option<PathBuf>,
    shader: Option<ShaderMode>,
    clock: Option<ClockMode>,
) -> Result<(), String> {
    let mut ui_state = UiState::default();
    if let Some(shader) = shader {
        ui_state.shader = shader;
    }
    if let Some(clock) = clock {
        ui_state.clock = clock;
    }
    let mut event_loop_builder = EventLoop::<AppEvent>::with_user_event();
    let event_loop = event_loop_builder
        .build()
        .map_err(|e| format!("event loop: {e}"))?;
    // The worker wakes this loop via a user event whenever it
    // publishes a new frame/phase/telemetry, so redraws are
    // demand-driven instead of an unconditional 120 Hz spin.
    let frame_proxy = event_loop.create_proxy();
    let waker = FrameWaker::new(move || {
        let _ = frame_proxy.send_event(AppEvent::FrameReady);
    });
    let runtime = spawn_runtime_with_waker(waker);
    register_open_documents_handler(event_loop.create_proxy());
    let egui_ctx = egui::Context::default();
    apply_theme(&egui_ctx);
    let mut app = App {
        window: None,
        gpu: None,
        egui_ctx,
        egui_state: None,
        runtime,
        ui_state,
        live: LiveInput::new(),
        gamepad: GamepadPoller::new(),
        pending_cartridge: cartridge,
        pending_asset: asset,
        viewport_rect: egui::Rect::ZERO,
        last_mouse_pos: None,
        last_gamepad_poll: Instant::now(),
        egui_repaint_deadline: None,
        present_retries: 0,
        present_retry_deadline: None,
        modifiers: ModifiersState::empty(),
        inspector_key_down: false,
        grown_for_inspector: false,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("GUI event loop: {e}"))?;
    Ok(())
}

struct App {
    window: Option<Arc<Window>>,
    gpu: Option<GpuState>,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,
    runtime: RuntimeHandle,
    ui_state: UiState,
    live: LiveInput,
    gamepad: GamepadPoller,
    pending_cartridge: Option<PathBuf>,
    pending_asset: Option<PathBuf>,
    viewport_rect: egui::Rect,
    last_mouse_pos: Option<(f64, f64)>,
    /// Last gamepad poll (cadence in `about_to_wait`).
    last_gamepad_poll: Instant,
    /// Next egui-driven repaint deadline (`repaint_delay`),
    /// honoured via `ControlFlow::WaitUntil`.
    egui_repaint_deadline: Option<Instant>,
    /// Consecutive failed presents (transient surface loss): bounded
    /// retries re-present a few frames later so a paused guest never
    /// stays blank after a resize or surface loss. Reset to zero on
    /// any successful present.
    present_retries: u8,
    /// Next scheduled present-retry wake, honoured via
    /// `ControlFlow::WaitUntil` in `about_to_wait`.
    present_retry_deadline: Option<Instant>,
    modifiers: ModifiersState,
    /// The I press that toggled the inspector; its repeats and
    /// release are swallowed too so the guest never sees them.
    inspector_key_down: bool,
    /// The window was widened by `INSPECTOR_W` when the
    /// inspector opened; closing it gives that width back.
    grown_for_inspector: bool,
}

impl App {
    fn forward(&self, events: Vec<InputEvent>) {
        for ev in events {
            self.runtime.send(RuntimeCommand::Input(ev));
        }
    }

    fn load(&mut self, cartridge: PathBuf, asset: Option<PathBuf>) {
        self.ui_state.loading_name = cartridge
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.runtime.send(RuntimeCommand::Load {
            cartridge_path: cartridge,
            asset_path: asset,
        });
    }

    fn handle_drop(&mut self, paths: Vec<PathBuf>) {
        match classify_drop(&paths) {
            DropKind::Cartridge { path, asset } => {
                let asset = asset.or_else(|| self.pending_asset.take());
                self.load(path, asset);
            }
            DropKind::Asset(asset) => {
                if self.load_with_asset_now(asset.clone()) {
                    self.pending_asset = None;
                } else {
                    self.pending_asset = Some(asset);
                }
            }
            DropKind::Ignore => {}
        }
    }

    /// Attach an asset to the waiting/running cartridge.
    /// Returns false only in the Empty phase.
    fn load_with_asset_now(&self, asset: PathBuf) -> bool {
        let phase = self.runtime.snapshot().phase;
        match phase {
            RuntimePhase::Empty => false,
            _ => {
                self.runtime.send(RuntimeCommand::AttachAsset(asset));
                true
            }
        }
    }

    fn open_cartridge_dialog(&mut self) {
        let picked = rfd::FileDialog::new()
            .set_title("Open cartridge")
            .add_filter("UPLC cartridge", &["zflat", "flat"])
            .pick_file();
        if let Some(path) = picked {
            let asset = self.pending_asset.take();
            self.load(path, asset);
        }
    }

    fn open_asset_dialog(&mut self) {
        let picked = rfd::FileDialog::new()
            .set_title("Select asset pack")
            .add_filter(
                "Game asset",
                &["wad", "dhb1", "sfc", "smc", "pak", "pk3", "mix", "grf", "gz"],
            )
            .pick_file();
        if let Some(path) = picked {
            if self.load_with_asset_now(path.clone()) {
                self.pending_asset = None;
            } else {
                self.pending_asset = Some(path);
            }
        }
    }

    /// Show or hide the inspector. Opening it widens a windowed
    /// (not maximized, not fullscreen) window by the panel width
    /// when the screen has room, so the game area keeps its
    /// size; closing it returns exactly that width.
    fn toggle_inspector(&mut self) {
        let open = !self.ui_state.show_inspector;
        self.ui_state.show_inspector = open;
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let size = window.inner_size().to_logical::<f64>(window.scale_factor());
        let delta = INSPECTOR_W as f64;
        if open {
            let free = window.is_maximized() || window.fullscreen().is_some();
            let screen_w = window
                .current_monitor()
                .map(|m| m.size().to_logical::<f64>(m.scale_factor()).width)
                .unwrap_or(0.0);
            if !free && size.width + delta <= screen_w {
                let _ = window.request_inner_size(LogicalSize::new(size.width + delta, size.height));
                self.grown_for_inspector = true;
            }
        } else if std::mem::take(&mut self.grown_for_inspector) {
            let width = (size.width - delta).max(MIN_WINDOW.0);
            let _ = window.request_inner_size(LogicalSize::new(width, size.height));
        }
    }

    fn handle_action(&mut self, action: UiAction) {
        match action {
            UiAction::OpenCartridge => self.open_cartridge_dialog(),
            UiAction::OpenAsset => self.open_asset_dialog(),
            UiAction::ToggleInspector => self.toggle_inspector(),
            UiAction::TogglePause => {
                let paused = matches!(self.runtime.snapshot().phase, RuntimePhase::Paused);
                self.runtime.send(RuntimeCommand::SetPaused(!paused));
            }
            UiAction::Reset => {
                self.runtime.send(RuntimeCommand::Reset);
            }
            UiAction::StepOneTic => {
                self.runtime.send(RuntimeCommand::StepOneTic);
            }
            UiAction::SetClock(mode) => {
                self.runtime.send(RuntimeCommand::SetClockMode(mode));
            }
            UiAction::SetMuted(muted) => {
                self.runtime.audio.set_muted(muted);
            }
            UiAction::StartRecording => {
                self.runtime.send(RuntimeCommand::StartRecording);
            }
            UiAction::StopRecording => {
                self.runtime.send(RuntimeCommand::StopRecording);
            }
            UiAction::VerifyReplay => {
                self.runtime.send(RuntimeCommand::VerifyReplay);
            }
        }
    }

}

impl ApplicationHandler<AppEvent> for App {
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::OpenFiles(paths) => {
                self.handle_drop(paths);
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            AppEvent::FrameReady => {
                // Consume the coalesced wake first (re-arming
                // it), then draw the freshly published state.
                self.runtime.clear_frame_wake();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(8),
            ));
            return;
        };
        let now = Instant::now();
        // An egui-driven repaint (cursor blink, tooltip,
        // animation, loading spinner) whose deadline passed
        // gets exactly one redraw; the redraw installs the
        // next deadline (or none).
        if self
            .egui_repaint_deadline
            .is_some_and(|deadline| deadline <= now)
        {
            self.egui_repaint_deadline = None;
            window.request_redraw();
        }
        // Poll gamepads on a clean cadence even with zero
        // keyboard/mouse events: ~8 ms while running, ~100 ms
        // when idle. `WaitUntil` wakes us for the next poll.
        let cadence = gamepad_poll_cadence(&self.runtime.snapshot().phase);
        if now >= self.last_gamepad_poll + cadence {
            self.last_gamepad_poll = now;
            let pad = self.gamepad.poll();
            let events = self.live.apply_gamepad(&pad);
            self.forward(events);
        }
        // A failed present whose retry is due gets exactly one
        // redraw; the redraw either presents (resetting the
        // counter) or schedules the next bounded retry (or none).
        if self
            .present_retry_deadline
            .is_some_and(|deadline| deadline <= now)
        {
            self.present_retry_deadline = None;
            window.request_redraw();
        }
        let mut deadline = self.last_gamepad_poll + cadence;
        if let Some(egui_deadline) = self.egui_repaint_deadline {
            deadline = deadline.min(egui_deadline);
        }
        if let Some(retry_deadline) = self.present_retry_deadline {
            deadline = deadline.min(retry_deadline);
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = WindowAttributes::default()
            .with_title("UPLCrane Player")
            .with_inner_size(LogicalSize::new(DEFAULT_WINDOW.0, DEFAULT_WINDOW.1))
            .with_min_inner_size(LogicalSize::new(MIN_WINDOW.0, MIN_WINDOW.1))
            .with_theme(Some(winit::window::Theme::Dark));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                eprintln!("uplcrane-player: failed to create window: {e}");
                event_loop.exit();
                return;
            }
        };
        match GpuState::new(window.clone()) {
            Ok(gpu) => {
                let size = window.inner_size();
                let mut gpu = gpu;
                gpu.resize(size.width, size.height);
                self.gpu = Some(gpu);
            }
            Err(e) => {
                eprintln!("uplcrane-player: {e}");
                event_loop.exit();
                return;
            }
        }
        self.egui_state = Some(egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            None,
        ));
        if let Some(cartridge) = self.pending_cartridge.take() {
            let asset = self.pending_asset.take();
            self.load(cartridge, asset);
        }
        if self.ui_state.clock != ClockMode::Native {
            let mode = self.ui_state.clock;
            self.runtime.send(RuntimeCommand::SetClockMode(mode));
        }
        window.request_redraw();
        self.window = Some(window);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(window) = self.window.clone() else {
            return;
        };
        // egui itself reports when an event needs a repaint
        // (mouse wheel scrolling, cursor show/hide, hover, touch,
        // IME, scale-factor changes, ...): honour it so a paused
        // guest still repaints the Inspector immediately.
        let mut egui_repaint = false;
        if let Some(state) = self.egui_state.as_mut() {
            let resp = state.on_window_event(&window, &event);
            egui_repaint = resp.repaint;
        }
        if egui_repaint {
            window.request_redraw();
        }
        // Interactive input needs one egui redraw to show
        // hover/focus/press feedback — demand-driven, once per
        // event (winit coalesces), never a continuous spin.
        match &event {
            WindowEvent::CursorMoved { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::KeyboardInput { .. }
            | WindowEvent::ModifiersChanged(_)
            | WindowEvent::Focused(_)
            | WindowEvent::HoveredFile(_)
            | WindowEvent::HoveredFileCancelled
            | WindowEvent::DroppedFile(_)
            | WindowEvent::Touch(_) => {
                window.request_redraw();
            }
            _ => {}
        }
        match event {
            WindowEvent::CloseRequested => {
                self.runtime.send(RuntimeCommand::Shutdown);
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(size.width, size.height);
                }
                window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                // Demand-driven only: the next redraw is
                // requested by a FrameReady wake, an input
                // event, a resize, or the egui repaint
                // deadline in `about_to_wait` — never here.
                self.render_frame_egui();
            }
            WindowEvent::DroppedFile(path) => {
                self.ui_state.drag_paths.clear();
                self.handle_drop(vec![path]);
            }
            WindowEvent::HoveredFile(path) => {
                // winit reports one event per dragged file.
                if !self.ui_state.drag_paths.contains(&path) {
                    self.ui_state.drag_paths.push(path);
                }
            }
            WindowEvent::HoveredFileCancelled => {
                self.ui_state.drag_paths.clear();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::Focused(false) => {
                // Focus loss: release every held key so none
                // sticks in the guest, forget mouse-cursor
                // history (next move must not synthesize a
                // huge delta), and drop any cursor grab.
                let events = self.live.release_all_keys();
                self.forward(events);
                self.inspector_key_down = false;
                self.last_mouse_pos = None;
                let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
                let _ = window.set_cursor_visible(true);
            }
            WindowEvent::Focused(true) => {}
            WindowEvent::KeyboardInput {
                event: key_event, ..
            } => {
                let KeyEvent {
                    physical_key,
                    state: key_state,
                    repeat,
                    ..
                } = key_event;
                let PhysicalKey::Code(code) = physical_key else {
                    return;
                };
                if code == KeyCode::Escape && key_state == ElementState::Pressed {
                    // Esc stays a guest key; it never closes
                    // the window.
                }
                if code == KeyCode::KeyI && self.inspector_key_down {
                    // Repeat or release of the shortcut press.
                    if key_state == ElementState::Released {
                        self.inspector_key_down = false;
                    }
                    return;
                }
                if code == KeyCode::KeyI && key_state == ElementState::Pressed && !repeat {
                    let guest_loaded = matches!(
                        self.runtime.snapshot().phase,
                        RuntimePhase::Running | RuntimePhase::Paused
                    );
                    if is_inspector_shortcut(code, self.modifiers, guest_loaded) {
                        self.inspector_key_down = true;
                        self.toggle_inspector();
                        return;
                    }
                }
                match key_state {
                    ElementState::Pressed => {
                        if !repeat {
                            let events = self.live.on_key(code, true);
                            self.forward(events);
                        }
                    }
                    ElementState::Released => {
                        let events = self.live.on_key(code, false);
                        self.forward(events);
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let _ = (state, button);
                // Mouse buttons are not part of the guest ABI;
                // movement (below) feeds Descent yaw/pitch.
                let _ = MouseButton::Left;
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = (position.x, position.y);
                if let Some((lx, ly)) = self.last_mouse_pos {
                    let dx = (x - lx) as i32;
                    let dy = (y - ly) as i32;
                    // Physical pixels → egui points via egui's
                    // own pixels_per_point (respects Cmd+/Cmd-
                    // zoom), matching the viewport rect space.
                    let ppp = self.egui_ctx.pixels_per_point();
                    let over_viewport = self.viewport_rect.contains(egui::pos2(
                        (x / ppp as f64) as f32,
                        (y / ppp as f64) as f32,
                    ));
                    if over_viewport && (dx != 0 || dy != 0) {
                        self.runtime
                            .send(RuntimeCommand::Input(InputEvent::MouseDelta { dx, dy }));
                    }
                }
                self.last_mouse_pos = Some((x, y));
            }
            _ => {}
        }
    }
}

impl App {
    /// Single egui pass per frame: take winit input, run UI,
    /// execute actions, upload the guest frame, draw GPU.
    fn render_frame_egui(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        // Gamepads are polled on their own cadence in
        // `about_to_wait`, not per redraw.

        let Some(egui_state) = self.egui_state.as_mut() else {
            return;
        };
        let raw_input = egui_state.take_egui_input(&window);

        let state = self.runtime.snapshot();
        self.ui_state.pending_asset = self
            .pending_asset
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned());
        let mut actions: Vec<UiAction> = Vec::new();
        let mut viewport_rect = self.viewport_rect;
        let mut output = self.egui_ctx.run(raw_input, |ctx| {
            viewport_rect = draw_ui(ctx, &mut self.ui_state, &state, &mut actions);
        });
        self.viewport_rect = viewport_rect;
        // Honour egui's own repaint schedule (cursor blink,
        // tooltips, animations, loading spinner) via the
        // `WaitUntil` deadline in `about_to_wait`.
        let repaint_delay = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|viewport| viewport.repaint_delay)
            .unwrap_or(Duration::MAX);
        self.egui_repaint_deadline = egui_repaint_deadline(Instant::now(), repaint_delay);
        for action in actions {
            self.handle_action(action);
        }
        if let Some(state) = self.egui_state.as_mut() {
            state.handle_platform_output(&window, output.platform_output.clone());
        }

        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };
        gpu.upload_frame(&state.framebuffer);
        // Use egui's actual pixels_per_point verbatim (never
        // clamp to the native display scale) so Cmd+/Cmd-
        // zoom keeps rendering and hit-testing aligned.
        let pixels_per_point = output.pixels_per_point;
        // Present the guest frame only while a pixel guest is
        // running or paused; every other state is drawn by egui
        // on the plain canvas (no stale frame behind it).
        let show_frame = matches!(state.phase, RuntimePhase::Running | RuntimePhase::Paused)
            && !state.framebuffer.rgba.is_empty();
        let present = show_frame.then(|| {
            let viewport = [
                viewport_rect.min.x * pixels_per_point,
                viewport_rect.min.y * pixels_per_point,
                viewport_rect.width() * pixels_per_point,
                viewport_rect.height() * pixels_per_point,
            ];
            let inset = VIEWPORT_INSET_PT * pixels_per_point;
            let inner = [
                viewport[0] + inset,
                viewport[1] + inset,
                (viewport[2] - 2.0 * inset).max(0.0),
                (viewport[3] - 2.0 * inset).max(0.0),
            ];
            Presentation {
                mode: self.ui_state.shader,
                viewport,
                fitted: fit_rect(inner, state.framebuffer.width, state.framebuffer.height),
                frame_px: pixels_per_point.round().max(1.0),
            }
        });
        let paint_jobs = self
            .egui_ctx
            .tessellate(std::mem::take(&mut output.shapes), pixels_per_point);
        // A recoverable `SurfaceError` (`Lost`/`Outdated`/`Timeout`)
        // reports `false`: schedule a bounded retry (a short wake a
        // few frames later) so a paused guest never stays blank
        // after transient surface loss or a resize. Any success
        // resets the retry counter.
        if gpu.render(present, &output, &paint_jobs, pixels_per_point) {
            self.present_retries = 0;
            self.present_retry_deadline = None;
        } else if self.present_retries < MAX_PRESENT_RETRIES {
            self.present_retries += 1;
            self.present_retry_deadline =
                Some(Instant::now() + PRESENT_RETRY_DELAY);
        } else {
            self.present_retry_deadline = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspector_shortcut_never_steals_game_keys() {
        let primary = if cfg!(target_os = "macos") { ModifiersState::SUPER } else { ModifiersState::CONTROL };
        let none = ModifiersState::empty();
        // Cmd+I (Ctrl+I) works while a guest runs; bare I goes
        // to the guest then, and toggles only when idle.
        assert!(is_inspector_shortcut(KeyCode::KeyI, primary, true));
        assert!(is_inspector_shortcut(KeyCode::KeyI, primary, false));
        assert!(!is_inspector_shortcut(KeyCode::KeyI, none, true));
        assert!(is_inspector_shortcut(KeyCode::KeyI, none, false));
        assert!(!is_inspector_shortcut(KeyCode::KeyI, ModifiersState::SHIFT, false));
        assert!(!is_inspector_shortcut(KeyCode::KeyI, primary | ModifiersState::SHIFT, true));
        assert!(!is_inspector_shortcut(KeyCode::KeyJ, primary, true));
    }

    #[test]
    fn gamepad_cadence_is_tight_only_while_running() {
        assert_eq!(
            gamepad_poll_cadence(&RuntimePhase::Running),
            Duration::from_millis(8)
        );
        for phase in [
            RuntimePhase::Empty,
            RuntimePhase::Paused,
            RuntimePhase::Loading(crate::runtime::LoadStage::Reading),
            RuntimePhase::Error("x".to_string()),
        ] {
            assert_eq!(
                gamepad_poll_cadence(&phase),
                Duration::from_millis(100),
                "{phase:?}"
            );
        }
    }

    #[test]
    fn egui_repaint_deadline_maps_delay_to_instant() {
        let now = Instant::now();
        // No repaint requested: egui reports MAX, we wait on
        // the gamepad/cadence deadline alone.
        assert_eq!(egui_repaint_deadline(now, Duration::MAX), None);
        // Immediate repaint (animations, blink): due now.
        assert_eq!(
            egui_repaint_deadline(now, Duration::ZERO),
            Some(now)
        );
        // Delayed repaint (spinner/tooltip): due after the delay.
        let delay = Duration::from_millis(33);
        assert_eq!(egui_repaint_deadline(now, delay), Some(now + delay));
    }
}

// Keep the asset-path classification referenced from the app
// shell for future picker filtering.
#[allow(dead_code)]
fn _asset_filter_anchor(path: &std::path::Path) -> bool {
    is_asset_path(path)
}

/// macOS Finder "Open With" / double-click / Dock-drop support:
/// registers an `NSAppleEventManager` handler for
/// `kCoreEventClass` (`'aevt'`, 0x61657674) + `kAEOpenDocuments`
/// (`'odoc'`, 0x6f646f63) on a dedicated handler object — winit's
/// `NSApplicationDelegate` is left untouched. Extracted file
/// URLs from the `keyDirectObject` (`'----'`) descriptor list
/// are forwarded to the winit loop via `EventLoopProxy`.
#[cfg(target_os = "macos")]
fn register_open_documents_handler(proxy: EventLoopProxy<AppEvent>) {
    open_documents::register(proxy);
}

#[cfg(target_os = "macos")]
mod open_documents {
    use std::path::PathBuf;

    use objc2::rc::Retained;
    use objc2::runtime::NSObject;
    use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass};
    use objc2_core_services::AEKeyword;
    use objc2_foundation::{NSAppleEventDescriptor, NSAppleEventManager, NSObjectProtocol};
    use winit::event_loop::EventLoopProxy;

    use super::AppEvent;

    /// `keyDirectObject` (`'----'`).
    const KEY_DIRECT_OBJECT: AEKeyword = 0x2d2d_2d2d;
    /// `kCoreEventClass` (`'aevt'`).
    const K_CORE_EVENT_CLASS: u32 = 0x6165_7674;
    /// `kAEOpenDocuments` (`'odoc'`).
    const K_AE_OPEN_DOCUMENTS: u32 = 0x6f64_6f63;

    #[derive(Debug)]
    struct Ivars {
        proxy: EventLoopProxy<AppEvent>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[ivars = Ivars]
        struct OpenDocumentsHandler;

        impl OpenDocumentsHandler {
            #[unsafe(method(handleOpenDocuments:withReplyEvent:))]
            fn handle_open_documents(
                &self,
                event: &NSAppleEventDescriptor,
                _reply: &NSAppleEventDescriptor,
            ) {
                let paths = paths_from_open_event(event);
                if !paths.is_empty() {
                    let _ = self
                        .ivars()
                        .proxy
                        .send_event(AppEvent::OpenFiles(paths));
                }
            }
        }

        unsafe impl NSObjectProtocol for OpenDocumentsHandler {}
    );

    impl OpenDocumentsHandler {
        fn new(proxy: EventLoopProxy<AppEvent>) -> Retained<Self> {
            let this = Self::alloc().set_ivars(Ivars { proxy });
            unsafe { msg_send![super(this), init] }
        }
    }

    pub(super) fn register(proxy: EventLoopProxy<AppEvent>) {
        let handler = OpenDocumentsHandler::new(proxy);
        let manager = NSAppleEventManager::sharedAppleEventManager();
        // SAFETY: `handler` outlives the registration (it is
        // leaked below for the process lifetime) and the
        // selector names the method implemented above.
        unsafe {
            manager.setEventHandler_andSelector_forEventClass_andEventID(
                &handler,
                sel!(handleOpenDocuments:withReplyEvent:),
                K_CORE_EVENT_CLASS,
                K_AE_OPEN_DOCUMENTS,
            );
        }
        // The handler must live as long as the app; leak this
        // one retained reference (the manager also retains it).
        std::mem::forget(handler);
    }

    fn paths_from_open_event(event: &NSAppleEventDescriptor) -> Vec<PathBuf> {
        let Some(direct) = event.paramDescriptorForKeyword(KEY_DIRECT_OBJECT) else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        let count = direct.numberOfItems();
        if count == 0 {
            if let Some(path) = path_from_descriptor(&direct) {
                paths.push(path);
            }
            return paths;
        }
        for index in 1..=count {
            let Some(item) = direct.descriptorAtIndex(index) else {
                continue;
            };
            if let Some(path) = path_from_descriptor(&item) {
                paths.push(path);
            }
        }
        paths
    }

    /// Resolve an Apple Event file descriptor (`typeFileURL`,
    /// `typeAlias`, `typeFSRef`, `typeBookmarkData`, etc.) to a
    /// POSIX filesystem path via `NSAppleEventDescriptor.fileURLValue`.
    fn path_from_descriptor(item: &NSAppleEventDescriptor) -> Option<PathBuf> {
        let url = item.fileURLValue()?;
        let path = url.path()?;
        let text = path.to_string();
        if text.is_empty() {
            return None;
        }
        Some(PathBuf::from(text))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use objc2_foundation::{NSString, NSURL};

        #[test]
        fn file_url_descriptor_resolves_posix_path_with_spaces() {
            let raw = "/private/tmp/player test.zflat";
            let ns_path = NSString::from_str(raw);
            let url = NSURL::fileURLWithPath(&ns_path);
            let desc = NSAppleEventDescriptor::descriptorWithFileURL(&url);
            assert_eq!(path_from_descriptor(&desc), Some(PathBuf::from(raw)));
        }
    }
}
