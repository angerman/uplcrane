//! Dedicated Cranelift Tier-2 JIT worker thread plus the
//! synchronous `run_headless` path. Both drive the exact same
//! [`Runner`]: real `LazyCompiledProgram` execution of the
//! loaded `.flat` program, tic by tic, with SHA-256 over the
//! real guest framebuffer (or state record).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};


use uplcrane::runtime::{ArenaWatermark, RuntimeCtx, Val, VAL_UNIT, encode_fixnum};
use uplcrane::{ExBudget, JitConfig, JitEngine, LazyCompiledProgram, OptLevel};

use crate::audio::AudioShared;
use crate::cartridge::{
    CartridgeKind, LoadError, ResolvedCartridge, SnapshotProbe, has_ra_state, load_cartridge,
    probe_snapshot, snapshot_bytes,
};
use crate::input::{DescentArenaInput, InputEvent, ReplayLog, write_clay_arena, write_descent_arena};
use crate::zflat::sha256_hex;

fn decode_fixnum(v: Val) -> i64 {
    (v as i64) >> 1
}

/// Every host-FFI / raw-host-pointer builtin in
/// `uplcrane::Builtin` (the `Ffi*` family, ids 101..=116 in
/// `src/ast.rs`, executed against raw host pointers in
/// `src/runtime.rs`). A sandboxed cartridge must never reach
/// them: they would escape guest linear memory into the host.
pub fn is_forbidden_sandbox_builtin(b: uplcrane::Builtin) -> bool {
    matches!(
        b,
        uplcrane::Builtin::FfiOpen
            | uplcrane::Builtin::FfiSym
            | uplcrane::Builtin::FfiCall
            | uplcrane::Builtin::FfiAlloc
            | uplcrane::Builtin::FfiFree
            | uplcrane::Builtin::FfiRead
            | uplcrane::Builtin::FfiWrite
            | uplcrane::Builtin::FfiLoad32
            | uplcrane::Builtin::FfiStore32
            | uplcrane::Builtin::FfiLoadI8
            | uplcrane::Builtin::FfiStore8
            | uplcrane::Builtin::FfiLoadU8
            | uplcrane::Builtin::FfiLoad16
            | uplcrane::Builtin::FfiStore16
            | uplcrane::Builtin::FfiLoad64
            | uplcrane::Builtin::FfiStore64
    )
}

/// Fail-closed sandbox validation: recursively (iteratively,
/// so deep terms cannot overflow the stack) reject any
/// forbidden host-FFI / raw-pointer builtin anywhere in the
/// program. Standard Plutus builtins and the bounded guest
/// linear-memory builtins (`Mem*`, `I32*`, `Fixed*`, …) stay
/// allowed. Called immediately after `decode_program`, before
/// lowering/compiling/executing anything, on every path (GUI
/// worker load and `run_headless` both go through
/// [`Runner::build`]).
pub fn validate_sandboxed_program(program: &uplcrane::Program) -> Result<(), String> {
    let mut stack: Vec<&uplcrane::Term> = vec![&program.term];
    while let Some(term) = stack.pop() {
        match term {
            uplcrane::Term::Builtin(b) if is_forbidden_sandbox_builtin(*b) => {
                return Err(format!(
                    "sandbox: cartridge uses forbidden host FFI/raw-pointer builtin '{}'; refusing to execute",
                    b.name()
                ));
            }
            uplcrane::Term::Builtin(_) | uplcrane::Term::Var(_) | uplcrane::Term::Constant(_) | uplcrane::Term::Error => {}
            uplcrane::Term::Delay(inner) | uplcrane::Term::Force(inner) => {
                stack.push(inner);
            }
            uplcrane::Term::Lam { body, .. } => stack.push(body),
            uplcrane::Term::Apply(f, a) => {
                stack.push(f);
                stack.push(a);
            }
            uplcrane::Term::Constr { fields, .. } => {
                stack.extend(fields.iter());
            }
            uplcrane::Term::Case {
                scrutinee,
                branches,
            } => {
                stack.push(scrutinee);
                stack.extend(branches.iter());
            }
        }
    }
    Ok(())
}

/// Merge accumulated per-tic mouse deltas into one Descent
/// arena record (`dx` → yaw, `dy` → pitch, ×8, clamped to the
/// `i16` range) without mutating the held arena state.
fn merge_mouse_into_descent(
    input: DescentArenaInput,
    dx: i32,
    dy: i32,
) -> DescentArenaInput {
    let mut d = input;
    d.yaw = d
        .yaw
        .saturating_add((dx.saturating_mul(8)).clamp(i16::MIN as i32, i16::MAX as i32) as i16);
    d.pitch = d
        .pitch
        .saturating_add((dy.saturating_mul(8)).clamp(i16::MIN as i32, i16::MAX as i32) as i16);
    d
}

/// Merge and clear pending mouse deltas: the merged arena is
/// submitted for exactly one tic and both accumulators return
/// to zero, so one physical movement cannot spin the ship on
/// every following tic.
fn consume_pending_mouse(
    input: DescentArenaInput,
    pending_dx: &mut i32,
    pending_dy: &mut i32,
) -> DescentArenaInput {
    let merged = merge_mouse_into_descent(input, *pending_dx, *pending_dy);
    *pending_dx = 0;
    *pending_dy = 0;
    merged
}

/// Tic pacing mode selected in the toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClockMode {
    /// The cartridge kind's native rate.
    #[default]
    Native,
    Hz35,
    Hz60,
    Uncapped,
}

impl ClockMode {
    /// Effective tic rate for a cartridge whose native rate is
    /// `native_hz`; `None` means uncapped.
    pub fn target_hz(&self, native_hz: u32) -> Option<f64> {
        match self {
            ClockMode::Native => Some(native_hz.max(1) as f64),
            ClockMode::Hz35 => Some(35.0),
            ClockMode::Hz60 => Some(60.0),
            ClockMode::Uncapped => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            ClockMode::Native => "native",
            ClockMode::Hz35 => "35",
            ClockMode::Hz60 => "60",
            ClockMode::Uncapped => "uncapped",
        }
    }
}

/// Startup stage reported while a cartridge loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadStage {
    Reading,
    Decoding,
    Lowering,
    Compiling,
    Initializing,
}

impl LoadStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            LoadStage::Reading => "reading",
            LoadStage::Decoding => "decoding",
            LoadStage::Lowering => "lowering",
            LoadStage::Compiling => "compiling",
            LoadStage::Initializing => "initializing",
        }
    }
}

/// Worker lifecycle phase published to the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum RuntimePhase {
    Empty,
    Loading(LoadStage),
    AssetRequired {
        kind: CartridgeKind,
        expected_extensions: Vec<String>,
    },
    Running,
    Paused,
    VerifyingReplay { current: u64, total: u64 },
    Error(String),
}

/// Outcome of a deterministic replay verification.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplayVerification {
    Match {
        tics: u64,
        sha256: String,
        elapsed_ms: f64,
    },
    Mismatch {
        tics: u64,
        expected: String,
        actual: String,
    },
}

/// Bytes of the guest state record published for the hex
/// preview of `StateSnapshot` guests.
pub const SNAPSHOT_HEAD_BYTES: usize = 128;

/// Telemetry snapshot for the inspector panel. All values are
/// measured from the live guest; nothing is synthesized.
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetrySnapshot {
    pub title: String,
    pub source_format: String,
    pub cartridge_path: String,
    pub program_name: String,
    pub flat_size_bytes: usize,
    pub flat_sha256_prefix: String,
    pub asset_name: String,
    pub asset_size_bytes: usize,
    pub cartridge_kind: CartridgeKind,
    pub decode_ms: f64,
    pub ir_lower_ms: f64,
    pub jit_init_ms: f64,
    pub guest_init_ms: f64,
    pub compiled_funcs: usize,
    pub total_funcs: usize,
    pub code_bytes: usize,
    pub tic_count: u64,
    pub gametic: i64,
    pub fps: f64,
    pub tick_ms: f64,
    pub clock_mode: ClockMode,
    pub target_hz: f64,
    pub frame_sha256: String,
    pub fb_width: u32,
    pub fb_height: u32,
    pub is_state_snapshot: bool,
    pub snapshot_magic: String,
    pub snapshot_size_bytes: usize,
    pub snapshot_detail: String,
    /// First bytes of the live guest state record (at most
    /// [`SNAPSHOT_HEAD_BYTES`]) for the inspector hex preview.
    pub snapshot_head: Vec<u8>,
    pub has_keyboard: bool,
    pub has_audio: bool,
    pub has_net_tick: bool,
    pub is_recording: bool,
    pub recorded_tics: u64,
    pub recorded_final_sha256: String,
    pub replay_result: Option<ReplayVerification>,
}

impl Default for TelemetrySnapshot {
    fn default() -> Self {
        Self {
            title: String::new(),
            source_format: String::new(),
            cartridge_path: String::new(),
            program_name: String::new(),
            flat_size_bytes: 0,
            flat_sha256_prefix: String::new(),
            asset_name: String::new(),
            asset_size_bytes: 0,
            cartridge_kind: CartridgeKind::GenericPixel {
                width: 320,
                height: 200,
            },
            decode_ms: 0.0,
            ir_lower_ms: 0.0,
            jit_init_ms: 0.0,
            guest_init_ms: 0.0,
            compiled_funcs: 0,
            total_funcs: 0,
            code_bytes: 0,
            tic_count: 0,
            gametic: 0,
            fps: 0.0,
            tick_ms: 0.0,
            clock_mode: ClockMode::Native,
            target_hz: 0.0,
            frame_sha256: String::new(),
            fb_width: 0,
            fb_height: 0,
            is_state_snapshot: false,
            snapshot_magic: String::new(),
            snapshot_size_bytes: 0,
            snapshot_detail: String::new(),
            snapshot_head: Vec::new(),
            has_keyboard: false,
            has_audio: false,
            has_net_tick: false,
            is_recording: false,
            recorded_tics: 0,
            recorded_final_sha256: String::new(),
            replay_result: None,
        }
    }
}

/// Latest guest framebuffer copy. `generation` increments
/// every tic that produced a new pixel frame, so the GPU only
/// re-uploads when something actually changed. `rgba` is
/// shared zero-copy: cloning a snapshot bumps an `Arc`
/// refcount instead of copying the frame bytes.
#[derive(Debug, Clone)]
pub struct FrameBufferSnapshot {
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

impl Default for FrameBufferSnapshot {
    fn default() -> Self {
        Self {
            generation: 0,
            width: 0,
            height: 0,
            rgba: Arc::from([]),
        }
    }
}

/// When the software frame SHA-256 is (re)computed for a
/// captured frame. Interactive playback skips the 229–256 KB
/// hash on most tics; recording, pause/step, and the final
/// tic of a replay or headless run always refresh it, so the
/// published hash stays bit-exact where it is consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HashPolicy {
    /// Hash whenever the frame bytes changed since the last
    /// computed hash (no-op when unchanged).
    Always,
    /// Never hash on this capture; any previous hash is left
    /// untouched (and stale) until a later refresh.
    Never,
    /// Hash at most once per [`HASH_REFRESH_INTERVAL`] of
    /// wall-clock time, and only when the bytes changed.
    #[default]
    Lazy,
}

/// Live-telemetry hash cadence for interactive playback.
pub const HASH_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// Whether `policy` should recompute the frame hash now:
/// only when the frame changed since `hashed_generation`
/// and the policy (plus, for `Lazy`, the 500 ms cadence)
/// allows it.
fn hash_should_compute(
    policy: HashPolicy,
    hashed_generation: u64,
    fb_generation: u64,
    last_hash_instant: Instant,
) -> bool {
    if hashed_generation == fb_generation {
        return false;
    }
    match policy {
        HashPolicy::Always => true,
        HashPolicy::Never => false,
        HashPolicy::Lazy => last_hash_instant.elapsed() >= HASH_REFRESH_INTERVAL,
    }
}

/// The bytes a frame hash covers: raw pixel RGBA for pixel
/// guests, the raw guest state record (never the diagnostic
/// RGBA) for state-snapshot guests.
fn compute_frame_sha256(is_state_snapshot: bool, pixel: &[u8], snapshot: &[u8]) -> String {
    if is_state_snapshot {
        sha256_hex(snapshot)
    } else {
        sha256_hex(pixel)
    }
}

/// Store a pixel frame zero-copy when it changed: identical
/// dimensions and bytes reuse the existing `Arc` allocation
/// and leave `generation` untouched (zero allocation);
/// otherwise a single new `Arc<[u8]>` is allocated and
/// `generation` increments. Returns whether the frame changed.
fn update_pixel_frame(
    last: &mut Arc<[u8]>,
    last_width: &mut u32,
    last_height: &mut u32,
    generation: &mut u64,
    width: u32,
    height: u32,
    mem: &[u8],
) -> bool {
    if *last_width == width && *last_height == height && &**last == mem {
        return false;
    }
    *last = Arc::<[u8]>::from(mem);
    *last_width = width;
    *last_height = height;
    *generation += 1;
    true
}

/// Store raw state-snapshot record bytes zero-copy when they
/// changed (see [`update_pixel_frame`]). Returns whether the
/// record changed.
fn update_snapshot_frame(last: &mut Arc<[u8]>, generation: &mut u64, raw: &[u8]) -> bool {
    if &**last == raw {
        return false;
    }
    *last = Arc::<[u8]>::from(raw);
    *generation += 1;
    true
}

/// Display info for the single-slot zero-loss shelf: the
/// ejected machine waiting for Resume. The live `Runner` stays
/// on the worker thread; this is only what the idle screen
/// needs to render the inverted Recent cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShelfInfo {
    pub title: String,
    pub path: PathBuf,
    pub tic: u64,
}

/// Everything the UI thread reads from the worker. Cloning
/// this struct is O(1): `telemetry` and the framebuffer bytes
/// are `Arc`s, so a UI snapshot never copies strings or pixels.
#[derive(Debug, Clone)]
pub struct SharedState {
    pub phase: RuntimePhase,
    pub telemetry: Arc<TelemetrySnapshot>,
    pub framebuffer: FrameBufferSnapshot,
    pub shelf: Option<ShelfInfo>,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            phase: RuntimePhase::Empty,
            telemetry: Arc::new(TelemetrySnapshot::default()),
            framebuffer: FrameBufferSnapshot::default(),
            shelf: None,
        }
    }
}

/// Coalescing frame-wake signal from the JIT worker to the GUI
/// event loop. The first `wake()` in a burst flips `pending`
/// and invokes the notifier (which posts a user event to the
/// winit loop); further wakes while `pending` is set are
/// dropped. The GUI clears `pending` when it consumes the
/// event, re-arming the signal for the next burst.
#[derive(Clone)]
pub struct FrameWaker {
    pub frame_wake_pending: Arc<AtomicBool>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl FrameWaker {
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            frame_wake_pending: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(notify),
        }
    }

    /// Signal that a new frame / phase / telemetry is ready.
    /// Coalesced: only the first wake per burst notifies.
    pub fn wake(&self) {
        if !self.frame_wake_pending.swap(true, Ordering::AcqRel) {
            (self.notify)();
        }
    }

    /// Consume the pending signal (GUI thread, on wake event).
    pub fn clear(&self) {
        self.frame_wake_pending.store(false, Ordering::Release);
    }
}

/// Advance a fixed-step schedule by one period from its
/// scheduled start (never from "now" after the tic, which
/// would add the tic's execution time on top of every period
/// and drift slow). If the worker fell behind by more than
/// one whole period, clamp to `now` instead of bursting
/// catch-up tics (no spiral of death).
fn advance_next_due(scheduled: Instant, period: Duration, now: Instant) -> Instant {
    let next = scheduled + period;
    if now > next + period {
        now
    } else {
        next
    }
}

/// How often interactive (non-forced) publishes swap in a
/// fresh telemetry `Arc`. ~15 Hz keeps the inspector/status
/// strip readable while framebuffer publishes stay immediate
/// on every new frame; forced publishes (pause, step, clock
/// change, load, record start/stop, input flushes) always
/// swap immediately.
const TELEMETRY_PUBLISH_INTERVAL: Duration = Duration::from_millis(66);

impl Default for RuntimePhase {
    fn default() -> Self {
        RuntimePhase::Empty
    }
}

/// Commands understood by the JIT worker thread.
#[derive(Debug)]
pub enum RuntimeCommand {
    Load {
        cartridge_path: PathBuf,
        asset_path: Option<PathBuf>,
    },
    AttachAsset(PathBuf),
    SetPaused(bool),
    StepOneTic,
    Reset,
    SetClockMode(ClockMode),
    Input(InputEvent),
    StartRecording,
    StopRecording,
    VerifyReplay,
    /// Zero-loss eject: pause the live machine and move it onto
    /// the single-slot in-memory shelf without destroying state.
    EjectToShelf,
    /// Resume: pop the shelved machine back off, entering Paused
    /// at the exact tic.
    ResumeFromShelf,
    /// Clear the shelf while idle (`Cartridge ▸ Discard`).
    DiscardShelf,
    Shutdown,
}

/// One live guest: a `LazyCompiledProgram`, its context, the
/// entry-pack closures, and all per-run input/audio state.
/// Built identically for interactive runs, recording resets,
/// replay verification, and headless capture.
pub struct Runner {
    lazy: LazyCompiledProgram,
    ctx: RuntimeCtx,
    tick_fn: Val,
    fb_info_fn: Val,
    key_down_fn: Option<Val>,
    key_up_fn: Option<Val>,
    sound_ptr_fn: Option<Val>,
    net_tick_fn: Option<Val>,
    watermark: ArenaWatermark,
    pub resolved: ResolvedCartridge,
    pub kind: CartridgeKind,
    pub decode_ms: f64,
    pub ir_lower_ms: f64,
    pub jit_init_ms: f64,
    pub guest_init_ms: f64,
    pub tic_count: u64,
    pub gametic: i64,
    pub frame_sha256: String,
    /// `fb_generation` value the current `frame_sha256` was
    /// computed for; `u64::MAX` means never hashed (dirty).
    pub hashed_generation: u64,
    /// Bumps only when the captured bytes (or the pixel
    /// dimensions, or the pixel/snapshot kind) actually change.
    pub fb_generation: u64,
    /// When `frame_sha256` was last computed (hash cadence).
    pub last_hash_instant: Instant,
    pub snapshot: Option<SnapshotProbe>,
    /// Last pixel frame (empty for state-snapshot guests).
    /// Shared zero-copy with published snapshots.
    pub last_rgba: Arc<[u8]>,
    /// Last snapshot record bytes (empty for pixel guests).
    pub last_snapshot_bytes: Arc<[u8]>,
    /// Dimensions of `last_rgba` (0x0 before the first frame).
    last_fb_width: u32,
    last_fb_height: u32,
    pad: (u16, u16),
    descent: DescentArenaInput,
    pending_mouse_dx: i32,
    pending_mouse_dy: i32,
    clay: (u32, u32),
    clay_touched: bool,
    audio: Option<AudioShared>,
}

impl Runner {
    /// Decode, lower, lazy-compile, and boot a resolved
    /// cartridge: copy the asset, call `init_fn`, save the
    /// post-init arena watermark, and probe `fb_info` once to
    /// refine the cartridge kind from real guest memory.
    pub fn build(
        resolved: ResolvedCartridge,
        audio: Option<AudioShared>,
        mut on_stage: impl FnMut(LoadStage),
    ) -> Result<Self, String> {
        on_stage(LoadStage::Decoding);
        let t0 = Instant::now();
        let decoded = uplcrane::decode_program(&resolved.program_bytes)
            .map_err(|e| format!("flat decode: {e:?}"))?;
        validate_sandboxed_program(&decoded)?;
        // Fail closed on any memory-layout overflow before a
        // single guest byte is allocated (`load_cartridge`
        // already checked this; re-checking here keeps manually
        // constructed cartridges honest too).
        crate::cartridge::checked_mem_bytes(
            None,
            resolved.asset_addr,
            resolved.asset_bytes.len(),
        )?;
        if resolved.mem_bytes == 0 || resolved.mem_bytes > crate::cartridge::MAX_GUEST_MEM_BYTES {
            return Err(format!(
                "guest memory {} bytes exceeds the {}-byte ceiling",
                resolved.mem_bytes,
                crate::cartridge::MAX_GUEST_MEM_BYTES
            ));
        }
        let decode_ms = t0.elapsed().as_secs_f64() * 1000.0;

        on_stage(LoadStage::Lowering);
        let t1 = Instant::now();
        let ir = uplcrane::lower_program(&decoded)
            .map_err(|e| format!("IR lowering: {e:?}"))?;
        let ir_lower_ms = t1.elapsed().as_secs_f64() * 1000.0;

        on_stage(LoadStage::Compiling);
        let t2 = Instant::now();
        let mut lazy = JitEngine::new()
            .map_err(|e| format!("JIT engine: {e}"))?
            .compile_lazy(
                ir,
                JitConfig {
                    track_budget: false,
                    capture_clif: false,
                    opt_level: OptLevel::Speed,
                },
            )
            .map_err(|e| format!("lazy compile: {e}"))?;
        let mut ctx = lazy.new_ctx(ExBudget::unlimited());
        ctx.resize_linear_mem(resolved.mem_bytes);
        let root = lazy
            .execute_val_in_ctx(&mut ctx)
            .map_err(|e| format!("entry evaluation: {e:?}"))?;
        let (tag, fields) = {
            let (t, f) = ctx
                .raw_constr_fields(root)
                .map_err(|e| format!("root Constr 0: {e:?}"))?;
            (t, f.to_vec())
        };
        if tag != 0 || !(3..=8).contains(&fields.len()) {
            return Err(format!(
                "root: expected Constr 0 [init,tick,fb_info,...], got tag {tag} / {} fields",
                fields.len()
            ));
        }
        let opt = |i: usize| match fields.get(i) {
            Some(&v) if v != 0 => Some(v),
            _ => None,
        };
        let slot = |i: usize| opt(i);
        let init_fn = fields[0];
        let jit_init_ms = t2.elapsed().as_secs_f64() * 1000.0;

        on_stage(LoadStage::Initializing);
        let t3 = Instant::now();
        let asset_addr = resolved.asset_addr;
        let asset_len = resolved.asset_bytes.len();
        let asset_end = asset_addr.checked_add(asset_len).ok_or_else(|| {
            format!("asset_addr {asset_addr} plus asset length {asset_len} overflows")
        })?;
        if asset_end > resolved.mem_bytes {
            return Err(format!(
                "asset ({} bytes) at {asset_addr} exceeds {}-byte linear memory",
                asset_len, resolved.mem_bytes
            ));
        }
        ctx.linear_mem_mut()[asset_addr..asset_addr + asset_len]
            .copy_from_slice(&resolved.asset_bytes);
        let arg = ctx.alloc_constr(
            0,
            &[
                encode_fixnum(asset_addr as i64),
                encode_fixnum(asset_len as i64),
            ],
        );
        lazy.call_closure_in_ctx(init_fn, arg, &mut ctx)
            .map_err(|e| format!("init_fn: {e:?}"))?;
        let watermark = ctx.save_watermark();
        let guest_init_ms = t3.elapsed().as_secs_f64() * 1000.0;

        let mut runner = Runner {
            lazy,
            ctx,
            tick_fn: fields[1],
            fb_info_fn: fields[2],
            key_down_fn: slot(3),
            key_up_fn: slot(4),
            sound_ptr_fn: slot(5),
            net_tick_fn: slot(7),
            watermark,
            resolved,
            kind: CartridgeKind::GenericPixel {
                width: 320,
                height: 200,
            },
            decode_ms,
            ir_lower_ms,
            jit_init_ms,
            guest_init_ms,
            tic_count: 0,
            gametic: 0,
            frame_sha256: String::new(),
            hashed_generation: u64::MAX,
            fb_generation: 0,
            last_hash_instant: Instant::now(),
            snapshot: None,
            last_rgba: Arc::from([]),
            last_snapshot_bytes: Arc::from([]),
            last_fb_width: 0,
            last_fb_height: 0,
            pad: (0, 0),
            descent: DescentArenaInput::default(),
            pending_mouse_dx: 0,
            pending_mouse_dy: 0,
            clay: (0, 0),
            clay_touched: false,
            audio,
        };
        runner.kind = runner.resolved.kind;
        runner.capture_frame()?;
        Ok(runner)
    }

    fn call(&mut self, f: Val, arg: Val) -> Result<Val, String> {
        self.lazy
            .call_closure_in_ctx(f, arg, &mut self.ctx)
            .map_err(|e| format!("{e:?}"))
    }

    /// `(fb_ptr, gametic)` from `fb_info_fn(unit)`.
    pub fn fb_info(&mut self) -> Result<(usize, i64), String> {
        let out = self
            .call(self.fb_info_fn, VAL_UNIT)
            .map_err(|e| format!("fb_info_fn: {e}"))?;
        let fields = {
            let (_, f) = self
                .ctx
                .raw_constr_fields(out)
                .map_err(|e| format!("fb_info Constr 0: {e:?}"))?;
            f.to_vec()
        };
        self.ctx.reset_to_watermark(self.watermark);
        if fields.len() != 2 {
            return Err(format!("fb_info: expected 2 fields, got {}", fields.len()));
        }
        Ok((
            decode_fixnum(fields[0]) as usize,
            decode_fixnum(fields[1]),
        ))
    }

    fn post_key(&mut self, f: Option<Val>, key: i64, what: &str) -> Result<(), String> {
        let Some(f) = f else { return Ok(()) };
        self.call(f, encode_fixnum(key))
            .map_err(|e| format!("{what}({key}): {e}"))?;
        self.ctx.reset_to_watermark(self.watermark);
        Ok(())
    }

    /// Apply one input event through the channel matching
    /// this cartridge kind. Events for other channels are
    /// stored (pad/descent/clay state) or ignored (raw keys
    /// on the SNES net path) by kind, never misrouted.
    pub fn apply_input(&mut self, ev: &InputEvent) -> Result<(), String> {
        match *ev {
            InputEvent::KeyDown(key) => {
                // Descent is arena-driven only: PureDOOM key
                // codes (Tab=9, Enter=13, …) must never reach
                // its key handlers and alias slide/fire inputs.
                if self.kind != CartridgeKind::Snes && self.kind != CartridgeKind::Descent {
                    self.post_key(self.key_down_fn, key, "key_down")?;
                }
            }
            InputEvent::KeyUp(key) => {
                if self.kind != CartridgeKind::Snes && self.kind != CartridgeKind::Descent {
                    self.post_key(self.key_up_fn, key, "key_up")?;
                }
            }
            InputEvent::PadState { p1, p2 } => {
                let old = self.pad;
                self.pad = (p1, p2);
                if self.kind == CartridgeKind::Snes && self.net_tick_fn.is_none() {
                    // Stored-key path: translate pad diffs into
                    // key_down/up(bit index) calls (0..11).
                    for bit in 0..12i64 {
                        let mask = 1u16 << bit;
                        let was = old.0 & mask != 0;
                        let now = p1 & mask != 0;
                        if now && !was {
                            self.post_key(self.key_down_fn, bit, "key_down")?;
                        } else if was && !now {
                            self.post_key(self.key_up_fn, bit, "key_up")?;
                        }
                    }
                }
            }
            InputEvent::DescentArena(input) => {
                self.descent = input;
            }
            InputEvent::ClayPad { p1, p2 } => {
                self.clay = (p1, p2);
                if p1 != 0 || p2 != 0 {
                    self.clay_touched = true;
                }
            }
            InputEvent::MouseDelta { dx, dy } => {
                // Accumulate only: the deltas are merged into
                // the Descent arena for the next tic and then
                // cleared (see `tick_once`), never baked into
                // the held arena state.
                self.pending_mouse_dx = self.pending_mouse_dx.saturating_add(dx);
                self.pending_mouse_dy = self.pending_mouse_dy.saturating_add(dy);
            }
        }
        Ok(())
    }

    fn clay_mode(&self) -> u32 {
        if self.clay_touched {
            crate::input::CLAY_MODE_1P_VS_AI
        } else {
            crate::input::CLAY_MODE_ATTRACT
        }
    }

    fn net_step(&mut self, tic: i64) -> Result<(), String> {
        let f = self.net_tick_fn.expect("net_step requires net_tick_fn");
        let a = self
            .call(f, encode_fixnum(tic))
            .map_err(|e| format!("net_tick_fn({tic}): {e}"))?;
        let b = self
            .call(a, encode_fixnum(self.pad.0 as i64))
            .map_err(|e| format!("net_tick_fn p1: {e}"))?;
        self.call(b, encode_fixnum(self.pad.1 as i64))
            .map_err(|e| format!("net_tick_fn p2: {e}"))?;
        self.ctx.reset_to_watermark(self.watermark);
        Ok(())
    }

    /// Execute exactly one guest tic (absolute tic number
    /// `tic_count + 1`), draining audio and capturing the
    /// resulting frame afterwards, hashing under `policy`.
    pub fn tick_once_with_policy(&mut self, policy: HashPolicy) -> Result<(), String> {
        let tic = (self.tic_count + 1) as i64;
        if self.kind == CartridgeKind::Descent {
            let merged = consume_pending_mouse(
                self.descent,
                &mut self.pending_mouse_dx,
                &mut self.pending_mouse_dy,
            );
            let record = merged.pack12();
            write_descent_arena(self.ctx.linear_mem_mut(), self.descent.slot, &record);
        } else {
            self.pending_mouse_dx = 0;
            self.pending_mouse_dy = 0;
        }
        if self.kind == CartridgeKind::StateSnapshot {
            let (p1, p2, mode) = (self.clay.0, self.clay.1, self.clay_mode());
            write_clay_arena(
                self.ctx.linear_mem_mut(),
                p1,
                p2,
                mode,
                crate::input::CLAY_DEFAULT_SEED,
                0,
            );
        }
        if self.kind == CartridgeKind::Snes && self.net_tick_fn.is_some() {
            self.net_step(tic)?;
        } else {
            self.call(self.tick_fn, encode_fixnum(tic))
                .map_err(|e| format!("tick_fn({tic}): {e}"))?;
            self.ctx.reset_to_watermark(self.watermark);
        }
        self.tic_count += 1;
        self.drain_audio()?;
        self.capture_frame_with_policy(policy)
    }

    /// Execute exactly one guest tic and capture its frame,
    /// always refreshing the frame hash when the bytes changed.
    pub fn tick_once(&mut self) -> Result<(), String> {
        self.tick_once_with_policy(HashPolicy::Always)
    }

    fn drain_audio(&mut self) -> Result<(), String> {
        // Always invoke `sound_ptr_fn` when the guest exports
        // it — muted, headless, and replay-verification runs
        // (no audio sink) included — so the guest-side call and
        // the arena-watermark rewind are byte-identical between
        // live execution and replay. Samples are only pushed
        // when a sink is attached.
        let Some(f) = self.sound_ptr_fn else {
            return Ok(());
        };
        let out = self
            .call(f, VAL_UNIT)
            .map_err(|e| format!("sound_ptr_fn: {e}"))?;
        self.ctx.reset_to_watermark(self.watermark);
        let Some(shared) = self.audio.clone() else {
            return Ok(());
        };
        let (byte_len, rate) = match self.kind {
            CartridgeKind::Doom => (2048usize, 11025u32),
            CartridgeKind::Snes => (534 * 4, 32040u32),
            _ => return Ok(()),
        };
        let ptr = decode_fixnum(out) as usize;
        let mem = self.ctx.linear_mem();
        let Some(bytes) = mem.get(ptr..ptr + byte_len) else {
            return Ok(());
        };
        let samples: Vec<i16> = bytes
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        shared.push_s16_stereo(&samples, rate);
        Ok(())
    }

    /// Whether the current frame bytes differ from the ones
    /// `frame_sha256` was computed over.
    pub fn hash_dirty(&self) -> bool {
        self.hashed_generation != self.fb_generation
    }

    /// Recompute `frame_sha256` from the currently stored
    /// bytes iff they changed since the last computation.
    /// For state-snapshot guests this hashes the raw record
    /// bytes, never the diagnostic RGBA. Bit-exact with
    /// hashing on every tic.
    pub fn ensure_frame_sha256(&mut self) {
        if self.hashed_generation == self.fb_generation {
            return;
        }
        self.frame_sha256 = compute_frame_sha256(
            self.kind == CartridgeKind::StateSnapshot,
            &self.last_rgba,
            &self.last_snapshot_bytes,
        );
        self.hashed_generation = self.fb_generation;
        self.last_hash_instant = Instant::now();
    }

    fn apply_hash_policy(&mut self, policy: HashPolicy) {
        if hash_should_compute(
            policy,
            self.hashed_generation,
            self.fb_generation,
            self.last_hash_instant,
        ) {
            self.ensure_frame_sha256();
        }
    }

    /// Probe `fb_info`, refine the kind from guest memory, and
    /// capture the frame. Unchanged bytes reuse the stored
    /// `Arc<[u8]>` allocation (zero allocation, no generation
    /// bump); the SHA-256 refresh follows `policy`.
    pub fn capture_frame_with_policy(&mut self, policy: HashPolicy) -> Result<(), String> {
        let (fb_ptr, gametic) = self.fb_info()?;
        self.gametic = gametic;
        let mem_len = self.ctx.linear_mem().len();
        if fb_ptr == 0 || fb_ptr >= mem_len {
            return Err(format!(
                "fb_info pointer {fb_ptr} outside linear memory ({mem_len} bytes)"
            ));
        }
        let was_snapshot = self.kind == CartridgeKind::StateSnapshot;
        if let Some(probe) = probe_snapshot(self.ctx.linear_mem(), fb_ptr) {
            self.kind = CartridgeKind::StateSnapshot;
            let raw = snapshot_bytes(self.ctx.linear_mem(), fb_ptr, &probe);
            let stored = update_snapshot_frame(
                &mut self.last_snapshot_bytes,
                &mut self.fb_generation,
                raw,
            );
            if !was_snapshot && !stored {
                // Kind switched to snapshot with record bytes
                // coincidentally equal to the previous record:
                // still a new frame kind, so it must publish.
                self.fb_generation += 1;
            }
            self.last_rgba = Arc::from([]);
            self.last_fb_width = 0;
            self.last_fb_height = 0;
            self.snapshot = Some(probe);
            self.apply_hash_policy(policy);
            return Ok(());
        }
        if matches!(self.kind, CartridgeKind::GenericPixel { .. })
            && has_ra_state(self.ctx.linear_mem(), fb_ptr)
        {
            self.kind = CartridgeKind::RedAlert;
        }
        if self.kind == CartridgeKind::StateSnapshot {
            // Hinted snapshot guest whose record probe missed:
            // hash a bounded record instead of drawing garbage.
            let end = (fb_ptr + 1616).min(mem_len);
            let raw = &self.ctx.linear_mem()[fb_ptr..end];
            let changed = update_snapshot_frame(
                &mut self.last_snapshot_bytes,
                &mut self.fb_generation,
                raw,
            );
            if !changed && !was_snapshot {
                self.fb_generation += 1;
            }
            self.last_rgba = Arc::from([]);
            self.last_fb_width = 0;
            self.last_fb_height = 0;
            self.apply_hash_policy(policy);
            return Ok(());
        }
        let len = self.resolved.frame_bytes();
        let (width, height) = (self.resolved.width, self.resolved.height);
        let mem = self.ctx.linear_mem();
        let fb = mem.get(fb_ptr..fb_ptr + len).ok_or_else(|| {
            format!("framebuffer [{fb_ptr}..{}] outside linear memory", fb_ptr + len)
        })?;
        // Compare-then-allocate: identical dimensions and
        // bytes keep the existing Arc (0 bytes allocated);
        // a kind switch away from snapshot always counts as
        // changed even if the byte slices coincide.
        let stored = update_pixel_frame(
            &mut self.last_rgba,
            &mut self.last_fb_width,
            &mut self.last_fb_height,
            &mut self.fb_generation,
            width,
            height,
            fb,
        );
        if was_snapshot && !stored {
            self.fb_generation += 1;
        }
        self.last_snapshot_bytes = Arc::from([]);
        self.snapshot = None;
        self.apply_hash_policy(policy);
        Ok(())
    }

    /// Capture the current frame, always refreshing the
    /// frame hash when the bytes changed.
    pub fn capture_frame(&mut self) -> Result<(), String> {
        self.capture_frame_with_policy(HashPolicy::Always)
    }

    pub fn stats(&self) -> uplcrane::LazyStats {
        self.lazy.stats()
    }

    pub fn has_keyboard(&self) -> bool {
        self.key_down_fn.is_some()
    }

    pub fn has_audio(&self) -> bool {
        self.sound_ptr_fn.is_some()
    }

    pub fn has_net_tick(&self) -> bool {
        self.net_tick_fn.is_some()
    }
}

fn lock_shared(shared: &Arc<Mutex<SharedState>>) -> std::sync::MutexGuard<'_, SharedState> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// Handle to the JIT worker thread, its shared state, and the
/// audio sink. Cheap to clone the sender side via [`Self::send`].
pub struct RuntimeHandle {
    tx: Sender<RuntimeCommand>,
    pub shared: Arc<Mutex<SharedState>>,
    pub audio: crate::audio::AudioSink,
    /// Set by the worker when a new frame/phase/telemetry is
    /// published; cleared by the GUI when it consumes the wake.
    pub frame_wake_pending: Arc<AtomicBool>,
}

impl RuntimeHandle {
    /// Send a command; returns false when the worker is gone.
    pub fn send(&self, cmd: RuntimeCommand) -> bool {
        self.tx.send(cmd).is_ok()
    }

    /// O(1) zero-allocation snapshot for one UI frame: clones
    /// the telemetry `Arc` and the framebuffer `Arc` only.
    /// The mutex is held just long enough to clone those
    /// pointers — never across JIT execution, hashing, or
    /// GPU calls.
    pub fn snapshot(&self) -> SharedState {
        lock_shared(&self.shared).clone()
    }

    /// Consume a coalesced frame wake (re-arms the signal).
    pub fn clear_frame_wake(&self) {
        self.frame_wake_pending.store(false, Ordering::Release);
    }
}

/// Elevate the calling (JIT worker) thread to interactive
/// QoS on macOS so live gameplay is scheduled ahead of
/// background batch jobs. No-op elsewhere; a nonzero status
/// is not fatal.
#[cfg(target_os = "macos")]
fn elevate_jit_thread_qos() {
    // QOS_CLASS_USER_INTERACTIVE = 0x21 (sys/qos.h on Darwin).
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    // SAFETY: pthread_set_qos_class_self_np operates solely on the calling
    // thread's scheduling QoS class and returns an errno-style status code.
    let _ = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

#[cfg(not(target_os = "macos"))]
fn elevate_jit_thread_qos() {}

/// Spawn the JIT worker thread and the audio sink.
pub fn spawn_runtime() -> RuntimeHandle {
    spawn_runtime_with_waker(FrameWaker::new(|| {}))
}

/// Spawn the JIT worker thread and the audio sink, wiring the
/// worker's publish path to `waker` so new frames wake the
/// GUI event loop immediately (demand-driven redraws).
pub fn spawn_runtime_with_waker(waker: FrameWaker) -> RuntimeHandle {
    let audio = crate::audio::AudioSink::new();
    let audio_shared = audio.shared();
    let shared = Arc::new(Mutex::new(SharedState::default()));
    let (tx, rx) = channel::<RuntimeCommand>();
    let thread_shared = shared.clone();
    let frame_wake_pending = Arc::clone(&waker.frame_wake_pending);
    std::thread::Builder::new()
        .name("uplcrane-player-jit".to_string())
        .spawn(move || {
            elevate_jit_thread_qos();
            worker_loop(rx, thread_shared, Some(audio_shared), Some(waker))
        })
        .expect("failed to spawn JIT worker thread");
    RuntimeHandle {
        tx,
        shared,
        audio,
        frame_wake_pending,
    }
}

/// Physical held-input snapshot kept by the worker across
/// runner rebuilds (`Reset` / `StartRecording`), so keys a
/// player is still holding are re-applied to the rebuilt
/// guest — and recorded at tic 0 when recording (re)starts —
/// instead of being silently dropped with the old runner.
#[derive(Debug, Clone, Default)]
pub struct HeldInputSnapshot {
    keys: Vec<i64>,
    pad: (u16, u16),
    descent: DescentArenaInput,
    clay: (u32, u32),
}

impl HeldInputSnapshot {
    /// Fold one live input event into the held snapshot.
    /// `MouseDelta` is per-tic transient state, not held
    /// state, so it is deliberately not tracked here.
    pub fn track(&mut self, ev: &InputEvent) {
        match *ev {
            InputEvent::KeyDown(key) => {
                if !self.keys.contains(&key) {
                    self.keys.push(key);
                }
            }
            InputEvent::KeyUp(key) => {
                self.keys.retain(|k| *k != key);
            }
            InputEvent::PadState { p1, p2 } => self.pad = (p1, p2),
            InputEvent::DescentArena(input) => self.descent = input,
            InputEvent::ClayPad { p1, p2 } => self.clay = (p1, p2),
            InputEvent::MouseDelta { .. } => {}
        }
    }

    /// Events that reproduce the held state on a fresh runner,
    /// in application order.
    pub fn replay_events(&self) -> Vec<InputEvent> {
        let mut events = Vec::new();
        for &key in &self.keys {
            events.push(InputEvent::KeyDown(key));
        }
        if self.pad != (0, 0) {
            events.push(InputEvent::PadState {
                p1: self.pad.0,
                p2: self.pad.1,
            });
        }
        if self.descent != DescentArenaInput::default() {
            events.push(InputEvent::DescentArena(self.descent));
        }
        if self.clay != (0, 0) {
            events.push(InputEvent::ClayPad {
                p1: self.clay.0,
                p2: self.clay.1,
            });
        }
        events
    }

    /// Apply the held snapshot to a freshly built runner.
    fn apply_to(&self, runner: &mut Runner) -> Result<(), String> {
        for ev in self.replay_events() {
            runner.apply_input(&ev)?;
        }
        Ok(())
    }
}

/// A live machine parked on the zero-loss shelf: the exact
/// `Runner` (state intact, paused at `tic`), plus display info
/// for the idle UI.
struct StoredMachine {
    runner: Runner,
    title: String,
    path: PathBuf,
    tic: u64,
}

struct WorkerState {
    runner: Option<Runner>,
    shelf: Option<StoredMachine>,
    held: HeldInputSnapshot,
    paused: bool,
    clock_mode: ClockMode,
    recording: bool,
    replay_log: ReplayLog,
    recorded_tics: u64,
    recorded_sha: String,
    replay_result: Option<ReplayVerification>,
    waiting_path: Option<PathBuf>,
    generation: u64,
    /// Runner `fb_generation` most recently published to the
    /// shared framebuffer (`u64::MAX` forces a republish).
    last_published_fb_generation: u64,
    fps: f64,
    tick_ms: f64,
    window_start: Instant,
    window_tics: u64,
    next_due: Option<Instant>,
    /// Wakes the GUI event loop when a publish changes what
    /// it should draw. `None` on paths without a GUI loop.
    waker: Option<FrameWaker>,
    /// When the last telemetry `Arc` was swapped in (cadence
    /// for non-forced publishes; see `publish`).
    last_telemetry_at: Option<Instant>,
}

impl Default for WorkerState {
    fn default() -> Self {
        Self {
            runner: None,
            shelf: None,
            held: HeldInputSnapshot::default(),
            paused: false,
            clock_mode: ClockMode::Native,
            recording: false,
            replay_log: ReplayLog::new(),
            recorded_tics: 0,
            recorded_sha: String::new(),
            replay_result: None,
            waiting_path: None,
            generation: 0,
            last_published_fb_generation: u64::MAX,
            fps: 0.0,
            tick_ms: 0.0,
            window_start: Instant::now(),
            window_tics: 0,
            next_due: None,
            waker: None,
            last_telemetry_at: None,
        }
    }
}

impl WorkerState {
    fn wake_frame(&self) {
        if let Some(waker) = &self.waker {
            waker.wake();
        }
    }

    /// Build a fresh telemetry snapshot from the runner. Runs
    /// outside the shared-state mutex; the caller decides how
    /// often it may replace the published `Arc`.
    fn build_telemetry(&self, runner: &Runner) -> TelemetrySnapshot {
            let stats = runner.stats();
            let snap_probe = &runner.snapshot;
            TelemetrySnapshot {
                title: runner.resolved.title.clone(),
                source_format: runner.resolved.source_format.to_string(),
                cartridge_path: runner.resolved.source_path.display().to_string(),
                program_name: runner.resolved.program_name.clone(),
                flat_size_bytes: runner.resolved.program_bytes.len(),
                flat_sha256_prefix: runner
                    .resolved
                    .flat_sha256
                    .chars()
                    .take(16)
                    .collect(),
                asset_name: runner
                    .resolved
                    .asset_name
                    .clone()
                    .unwrap_or_else(|| "-".to_string()),
                asset_size_bytes: runner.resolved.asset_bytes.len(),
                cartridge_kind: runner.kind,
                decode_ms: runner.decode_ms,
                ir_lower_ms: runner.ir_lower_ms,
                jit_init_ms: runner.jit_init_ms,
                guest_init_ms: runner.guest_init_ms,
                compiled_funcs: stats.compiled_funcs,
                total_funcs: stats.total_funcs,
                code_bytes: stats.code_bytes,
                tic_count: runner.tic_count,
                gametic: runner.gametic,
                fps: self.fps,
                tick_ms: self.tick_ms,
                clock_mode: self.clock_mode,
                target_hz: self
                    .clock_mode
                    .target_hz(runner.resolved.clock_hz)
                    .unwrap_or(0.0),
                frame_sha256: runner.frame_sha256.clone(),
                fb_width: runner.resolved.width,
                fb_height: runner.resolved.height,
                is_state_snapshot: runner.kind == CartridgeKind::StateSnapshot,
                snapshot_magic: snap_probe
                    .as_ref()
                    .map(|p| p.magic.clone())
                    .unwrap_or_default(),
                snapshot_size_bytes: runner.last_snapshot_bytes.len(),
                snapshot_detail: snap_probe
                    .as_ref()
                    .map(|p| p.detail.clone())
                    .unwrap_or_default(),
                snapshot_head: runner.last_snapshot_bytes
                    [..runner.last_snapshot_bytes.len().min(SNAPSHOT_HEAD_BYTES)]
                    .to_vec(),
                has_keyboard: runner.has_keyboard(),
                has_audio: runner.has_audio(),
                has_net_tick: runner.has_net_tick(),
                is_recording: self.recording,
                recorded_tics: if self.recording {
                    runner.tic_count
                } else {
                    self.recorded_tics
                },
                recorded_final_sha256: if self.recording {
                    runner.frame_sha256.clone()
                } else {
                    self.recorded_sha.clone()
                },
                replay_result: self.replay_result.clone(),
            }
    }

    /// Publish the latest framebuffer (immediately, on every
    /// new frame) and — subject to `force_telemetry` / the
    /// ~15 Hz cadence — the latest telemetry `Arc`. The mutex
    /// is held only to swap pointers, never across JIT
    /// execution, hashing, or snapshot building.
    fn publish(&mut self, shared: &Arc<Mutex<SharedState>>, force_telemetry: bool) {
        let now = Instant::now();
        let want_telemetry = force_telemetry
            || self
                .last_telemetry_at
                .is_none_or(|t| now.duration_since(t) >= TELEMETRY_PUBLISH_INTERVAL);
        let telemetry = if want_telemetry {
            self.runner
                .as_ref()
                .map(|runner| Arc::new(self.build_telemetry(runner)))
        } else {
            None
        };
        let shelf_info = self.shelf.as_ref().map(|m| ShelfInfo {
            title: m.title.clone(),
            path: m.path.clone(),
            tic: m.tic,
        });
        let mut frame_changed = false;
        let mut telemetry_changed = false;
        {
            let mut state = lock_shared(shared);
            if state.shelf != shelf_info {
                state.shelf = shelf_info;
                telemetry_changed = true;
            }
            if let Some(telemetry) = telemetry {
                if *state.telemetry != *telemetry {
                    state.telemetry = telemetry;
                    telemetry_changed = true;
                }
            }
            if let Some(runner) = &self.runner {
                if runner.kind != CartridgeKind::StateSnapshot && !runner.last_rgba.is_empty() {
                    if runner.fb_generation != self.last_published_fb_generation {
                        self.last_published_fb_generation = runner.fb_generation;
                        self.generation += 1;
                        state.framebuffer = FrameBufferSnapshot {
                            generation: self.generation,
                            width: runner.resolved.width,
                            height: runner.resolved.height,
                            // O(1) Arc refcount bump, no frame copy.
                            rgba: Arc::clone(&runner.last_rgba),
                        };
                        frame_changed = true;
                    }
                    // Unchanged frame: keep the published snapshot
                    // (and its generation) as-is.
                } else {
                    self.last_published_fb_generation = runner.fb_generation;
                    if state.framebuffer.width != runner.resolved.width
                        || state.framebuffer.height != runner.resolved.height
                        || !state.framebuffer.rgba.is_empty()
                    {
                        state.framebuffer = FrameBufferSnapshot {
                            generation: self.generation,
                            width: runner.resolved.width,
                            height: runner.resolved.height,
                            rgba: Arc::from([]),
                        };
                    }
                }
            }
        }
        if telemetry_changed {
            self.last_telemetry_at = Some(now);
        }
        if frame_changed || telemetry_changed {
            self.wake_frame();
        }
    }

    fn set_phase(&self, shared: &Arc<Mutex<SharedState>>, phase: RuntimePhase) {
        let changed = {
            let mut state = lock_shared(shared);
            if state.phase == phase {
                false
            } else {
                state.phase = phase;
                true
            }
        };
        if changed {
            self.wake_frame();
        }
    }

    fn fail(&self, shared: &Arc<Mutex<SharedState>>, msg: String) {
        self.set_phase(shared, RuntimePhase::Error(msg));
    }

    fn load(
        &mut self,
        shared: &Arc<Mutex<SharedState>>,
        audio: &Option<AudioShared>,
        cartridge_path: &Path,
        asset_path: Option<&Path>,
    ) {
        self.set_phase(shared, RuntimePhase::Loading(LoadStage::Reading));
        let resolved = match load_cartridge(cartridge_path, asset_path) {
            Ok(r) => r,
            Err(LoadError::AssetRequired {
                kind,
                expected_extensions,
            }) => {
                self.waiting_path = Some(cartridge_path.to_path_buf());
                self.runner = None;
                self.set_phase(
                    shared,
                    RuntimePhase::AssetRequired {
                        kind,
                        expected_extensions,
                    },
                );
                self.publish(shared, true);
                return;
            }
            Err(LoadError::Invalid(msg)) => {
                self.fail(shared, msg);
                return;
            }
        };
        self.build_runner(shared, audio, resolved);
    }

    fn build_runner(
        &mut self,
        shared: &Arc<Mutex<SharedState>>,
        audio: &Option<AudioShared>,
        resolved: ResolvedCartridge,
    ) {
        self.waiting_path = None;
        let stage_shared = shared.clone();
        let stage_waker = self.waker.clone();
        let built = Runner::build(resolved, audio.clone(), |stage| {
            lock_shared(&stage_shared).phase = RuntimePhase::Loading(stage);
            if let Some(waker) = &stage_waker {
                waker.wake();
            }
        });
        match built {
            Ok(mut runner) => {
                // Preserve physically held inputs across the
                // rebuild (Reset / StartRecording / reload):
                // re-apply the live snapshot to the new guest.
                if let Err(msg) = self.held.apply_to(&mut runner) {
                    self.fail(shared, format!("held input restore: {msg}"));
                    return;
                }
                // Inserting another cartridge drops the old shelf:
                // the slot holds one machine only.
                self.shelf = None;
                self.generation += 1;
                // Fresh runner: force its first frame to publish.
                self.last_published_fb_generation = u64::MAX;
                self.runner = Some(runner);
                self.recording = false;
                self.replay_log.clear();
                self.recorded_tics = 0;
                self.recorded_sha = String::new();
                self.replay_result = None;
                self.fps = 0.0;
                self.tick_ms = 0.0;
                self.window_start = Instant::now();
                self.window_tics = 0;
                self.next_due = None;
                self.set_phase(
                    shared,
                    if self.paused {
                        RuntimePhase::Paused
                    } else {
                        RuntimePhase::Running
                    },
                );
                self.publish(shared, true);
            }
            Err(msg) => self.fail(shared, msg),
        }
    }

    fn rebuild_current(
        &mut self,
        shared: &Arc<Mutex<SharedState>>,
        audio: &Option<AudioShared>,
    ) -> bool {
        let Some(runner) = self.runner.take() else {
            return false;
        };
        let resolved = runner.resolved.clone();
        // Keep the old runner slot empty during rebuild; on
        // failure the phase reports the error honestly.
        self.build_runner(shared, audio, resolved);
        self.runner.is_some()
    }

    fn do_tic(&mut self, shared: &Arc<Mutex<SharedState>>, policy: HashPolicy) {
        let Some(runner) = self.runner.as_mut() else {
            return;
        };
        let t0 = Instant::now();
        match runner.tick_once_with_policy(policy) {
            Ok(()) => {
                self.tick_ms = t0.elapsed().as_secs_f64() * 1000.0;
                self.window_tics += 1;
                let secs = self.window_start.elapsed().as_secs_f64();
                if secs >= 0.5 {
                    self.fps = self.window_tics as f64 / secs;
                    self.window_tics = 0;
                    self.window_start = Instant::now();
                }
                // Interactive tics publish telemetry on the
                // ~15 Hz cadence; a paused step is a one-off
                // publish and must land immediately.
                self.publish(shared, self.paused);
            }
            Err(msg) => {
                let msg = format!("guest tic {}: {msg}", runner.tic_count + 1);
                self.fail(shared, msg);
            }
        }
    }

    fn verify_replay(&mut self, shared: &Arc<Mutex<SharedState>>) {
        // The expected hash must be exact for the live state,
        // even if interactive tics skipped hashing.
        if let Some(runner) = self.runner.as_mut() {
            runner.ensure_frame_sha256();
        }
        let Some(runner) = self.runner.as_ref() else {
            return;
        };
        if self.recorded_tics == 0 && !self.recording {
            return;
        }
        let total = if self.recording {
            runner.tic_count
        } else {
            self.recorded_tics
        };
        let expected = if self.recording {
            runner.frame_sha256.clone()
        } else {
            self.recorded_sha.clone()
        };
        let resolved = runner.resolved.clone();
        let log = self.replay_log.clone();
        self.set_phase(
            shared,
            RuntimePhase::VerifyingReplay {
                current: 0,
                total,
            },
        );
        let t0 = Instant::now();
        let result = (|| -> Result<String, String> {
            let mut fresh =
                Runner::build(resolved, None, |_| {}).map_err(|e| format!("rebuild: {e}"))?;
            for tic in 1..=total {
                for ev in log.events_at(tic - 1) {
                    fresh.apply_input(ev)?;
                }
                // Only the final tic needs its hash; hashing
                // just there is bit-identical to every tic.
                let policy = if tic == total {
                    HashPolicy::Always
                } else {
                    HashPolicy::Never
                };
                fresh.tick_once_with_policy(policy)?;
                if tic % 256 == 0 {
                    self.set_phase(
                        shared,
                        RuntimePhase::VerifyingReplay {
                            current: tic,
                            total,
                        },
                    );
                }
            }
            Ok(fresh.frame_sha256.clone())
        })();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.replay_result = Some(match result {
            Ok(actual) if actual == expected => ReplayVerification::Match {
                tics: total,
                sha256: actual,
                elapsed_ms,
            },
            Ok(actual) => ReplayVerification::Mismatch {
                tics: total,
                expected,
                actual,
            },
            Err(msg) => ReplayVerification::Mismatch {
                tics: total,
                expected,
                actual: format!("error: {msg}"),
            },
        });
        self.set_phase(
            shared,
            if self.paused {
                RuntimePhase::Paused
            } else {
                RuntimePhase::Running
            },
        );
        self.publish(shared, true);
    }
}

/// How long the worker may sleep waiting for the next
/// command before it must tic: `None` blocks indefinitely
/// (idle/paused/loading — a command wakes it), `Some(0)`
/// polls without sleeping (uncapped, or a tic is due now),
/// and `Some(d)` sleeps until the next tic is due or a
/// command arrives, whichever comes first.
fn pacing_timeout(st: &WorkerState, shared: &Arc<Mutex<SharedState>>) -> Option<Duration> {
    if st.runner.is_none() || st.paused {
        return None;
    }
    if !matches!(lock_shared(shared).phase, RuntimePhase::Running) {
        return None;
    }
    let native_hz = st
        .runner
        .as_ref()
        .map(|r| r.resolved.clock_hz)
        .unwrap_or(35);
    match st.clock_mode.target_hz(native_hz) {
        None => Some(Duration::ZERO),
        Some(_hz) => {
            let now = Instant::now();
            Some(
                st.next_due
                    .map_or(Duration::ZERO, |due| due.saturating_duration_since(now)),
            )
        }
    }
}

fn worker_loop(
    rx: Receiver<RuntimeCommand>,
    shared: Arc<Mutex<SharedState>>,
    audio: Option<AudioShared>,
    waker: Option<FrameWaker>,
) {
    let mut st = WorkerState::default();
    st.waker = waker;
    loop {
        let cmd = match pacing_timeout(&st, &shared) {
            None => match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            },
            Some(Duration::ZERO) => match rx.try_recv() {
                Ok(cmd) => Some(cmd),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            },
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(cmd) => Some(cmd),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };
        match cmd {
            Some(RuntimeCommand::Shutdown) | None => {
                if matches!(cmd, Some(RuntimeCommand::Shutdown)) {
                    break;
                }
            }
            Some(RuntimeCommand::Load {
                cartridge_path,
                asset_path,
            }) => {
                st.paused = false;
                st.load(&shared, &audio, &cartridge_path, asset_path.as_deref());
            }
            Some(RuntimeCommand::AttachAsset(asset_path)) => {
                if let Some(waiting) = st.waiting_path.clone() {
                    st.load(&shared, &audio, &waiting, Some(&asset_path));
                } else if let Some(current) = st.runner.take() {
                    let cartridge = current.resolved.source_path.clone();
                    st.load(&shared, &audio, &cartridge, Some(&asset_path));
                }
            }
            Some(RuntimeCommand::SetPaused(paused)) => {
                st.paused = paused;
                st.next_due = None;
                if paused {
                    // Entering Paused publishes an exact hash.
                    if let Some(runner) = st.runner.as_mut() {
                        runner.ensure_frame_sha256();
                    }
                }
                if st.runner.is_some() {
                    st.set_phase(
                        &shared,
                        if paused {
                            RuntimePhase::Paused
                        } else {
                            RuntimePhase::Running
                        },
                    );
                    st.publish(&shared, true);
                }
            }
            Some(RuntimeCommand::StepOneTic) => {
                if st.runner.is_some() {
                    st.do_tic(&shared, HashPolicy::Always);
                }
            }
            Some(RuntimeCommand::Reset) => {
                st.recording = false;
                st.rebuild_current(&shared, &audio);
            }
            Some(RuntimeCommand::SetClockMode(mode)) => {
                st.clock_mode = mode;
                st.next_due = None;
                st.publish(&shared, true);
            }
            Some(RuntimeCommand::Input(ev)) => {
                st.held.track(&ev);
                if let Some(runner) = st.runner.as_mut() {
                    let at = runner.tic_count;
                    match runner.apply_input(&ev) {
                        Ok(()) => {
                            if st.recording {
                                st.replay_log.record(at, ev);
                            }
                            // Inputs arrive in bursts (gamepad
                            // poll, key repeats); telemetry
                            // follows on the ~15 Hz cadence.
                            st.publish(&shared, false);
                        }
                        Err(msg) => st.fail(&shared, format!("input: {msg}")),
                    }
                }
            }
            Some(RuntimeCommand::StartRecording) => {
                if st.runner.is_some() {
                    st.rebuild_current(&shared, &audio);
                    if st.runner.is_some() {
                        st.recording = true;
                        st.replay_log.clear();
                        // Held-at-restart inputs were just
                        // re-applied to the rebuilt runner by
                        // `build_runner`; record them at tic 0
                        // so replay reproduces the same start.
                        for ev in st.held.replay_events() {
                            st.replay_log.record(0, ev);
                        }
                        st.recorded_tics = 0;
                        st.recorded_sha = String::new();
                        st.replay_result = None;
                        st.publish(&shared, true);
                    }
                }
            }
            Some(RuntimeCommand::StopRecording) => {
                st.recording = false;
                if let Some(runner) = st.runner.as_mut() {
                    // Exact even when 0 tics elapsed since
                    // StartRecording or hashing was skipped.
                    runner.ensure_frame_sha256();
                    st.recorded_tics = runner.tic_count;
                    st.recorded_sha = runner.frame_sha256.clone();
                }
                st.publish(&shared, true);
            }
            Some(RuntimeCommand::EjectToShelf) => {
                // Pause the live machine and move it onto the
                // single-slot shelf without destroying state.
                if let Some(mut runner) = st.runner.take() {
                    // Exact hash at the eject tic.
                    runner.ensure_frame_sha256();
                    let tic = runner.tic_count;
                    let title = runner.resolved.title.clone();
                    let path = runner.resolved.source_path.clone();
                    st.shelf = Some(StoredMachine {
                        runner,
                        title,
                        path,
                        tic,
                    });
                    st.paused = false;
                    st.recording = false;
                    st.replay_log.clear();
                    st.set_phase(&shared, RuntimePhase::Empty);
                    st.publish(&shared, true);
                }
            }
            Some(RuntimeCommand::ResumeFromShelf) => {
                // Pop the shelved machine back off, entering
                // Paused at the exact tic.
                if st.runner.is_none() {
                    if let Some(stored) = st.shelf.take() {
                        let mut runner = stored.runner;
                        runner.ensure_frame_sha256();
                        if let Err(msg) = st.held.apply_to(&mut runner) {
                            st.fail(&shared, format!("held input restore: {msg}"));
                        } else {
                            st.last_published_fb_generation = u64::MAX;
                            st.runner = Some(runner);
                            st.paused = true;
                            st.next_due = None;
                            st.set_phase(&shared, RuntimePhase::Paused);
                            st.publish(&shared, true);
                        }
                    }
                }
            }
            Some(RuntimeCommand::DiscardShelf) => {
                st.shelf = None;
                st.publish(&shared, true);
            }
            Some(RuntimeCommand::VerifyReplay) => {
                if !st.recording {
                    st.verify_replay(&shared);
                } else {
                    // Verify the recording so far without
                    // stopping it: snapshot counters first.
                    if let Some(runner) = st.runner.as_mut() {
                        runner.ensure_frame_sha256();
                        st.recorded_tics = runner.tic_count;
                        st.recorded_sha = runner.frame_sha256.clone();
                    }
                    st.verify_replay(&shared);
                    st.recording = true;
                    st.publish(&shared, true);
                }
            }
        }

        // Tic pacing for the running guest.
        let running = st.runner.is_some()
            && !st.paused
            && matches!(lock_shared(&shared).phase, RuntimePhase::Running);
        if running {
            let native_hz = st
                .runner
                .as_ref()
                .map(|r| r.resolved.clock_hz)
                .unwrap_or(35);
            // Recording hashes every tic; interactive play
            // hashes lazily (500 ms cadence, changed frames only).
            let tic_policy = if st.recording {
                HashPolicy::Always
            } else {
                HashPolicy::Lazy
            };
            match st.clock_mode.target_hz(native_hz) {
                None => {
                    st.do_tic(&shared, tic_policy);
                }
                Some(hz) => {
                    let period = Duration::from_secs_f64(1.0 / hz);
                    let now = Instant::now();
                    // First tic is due immediately; afterwards
                    // the schedule advances from the scheduled
                    // start by exactly one period (drift-free),
                    // clamped when behind by > 1 period.
                    let due = st.next_due.unwrap_or(now);
                    if now >= due {
                        st.do_tic(&shared, tic_policy);
                        st.next_due = Some(advance_next_due(due, period, Instant::now()));
                    }
                }
            }
        }
    }
}

/// Diagnostic RGBA rendering of a snapshot record for
/// headless PNG export: the real record bytes drawn as a
/// grayscale tile grid on a dark field. This is telemetry
/// visualization, never presented as a game frame.
pub fn diagnostic_rgba(snapshot: &[u8], width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width.max(1) as usize, height.max(1) as usize);
    let mut rgba = vec![0u8; w * h * 4];
    for px in rgba.chunks_exact_mut(4) {
        px[0] = 24;
        px[1] = 24;
        px[2] = 28;
        px[3] = 255;
    }
    let cols = 80usize;
    let cell = 4usize;
    for (i, byte) in snapshot.iter().enumerate() {
        let cx = (i % cols) * cell;
        let cy = (i / cols) * cell;
        if cy + cell > h {
            break;
        }
        for y in cy..(cy + cell).min(h) {
            for x in cx..(cx + cell).min(w) {
                let idx = (y * w + x) * 4;
                rgba[idx] = *byte;
                rgba[idx + 1] = byte.wrapping_mul(7).wrapping_add(31);
                rgba[idx + 2] = byte.wrapping_mul(13).wrapping_add(71);
                rgba[idx + 3] = 255;
            }
        }
    }
    rgba
}

/// Count distinct RGB colours in an RGBA buffer.
pub fn distinct_colors(rgba: &[u8]) -> usize {
    let mut seen = std::collections::HashSet::new();
    for px in rgba.chunks_exact(4) {
        seen.insert([px[0], px[1], px[2]]);
    }
    seen.len()
}

/// Write an RGBA frame to `path` as a PNG.
pub fn write_png(rgba: &[u8], width: u32, height: u32, path: &Path) -> Result<usize, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create '{}': {e}", parent.display()))?;
        }
    }
    let file = std::fs::File::create(path)
        .map_err(|e| format!("failed to create '{}': {e}", path.display()))?;
    let writer = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder
        .write_header()
        .map_err(|e| format!("PNG header for '{}': {e}", path.display()))?;
    png_writer
        .write_image_data(rgba)
        .map_err(|e| format!("PNG data for '{}': {e}", path.display()))?;
    drop(png_writer);
    std::fs::metadata(path)
        .map(|m| m.len() as usize)
        .map_err(|e| format!("failed to stat '{}': {e}", path.display()))
}

/// Summary of one synchronous headless run.
#[derive(Debug, Clone)]
pub struct HeadlessReport {
    pub cartridge_path: PathBuf,
    pub source_format: String,
    pub title: String,
    pub kind: CartridgeKind,
    pub is_state_snapshot: bool,
    pub width: u32,
    pub height: u32,
    pub tics: u64,
    pub gametic: i64,
    pub frame_sha256: String,
    pub png_path: Option<PathBuf>,
    pub png_bytes: usize,
    pub distinct_colors: usize,
    pub decode_ms: f64,
    pub ir_lower_ms: f64,
    pub jit_init_ms: f64,
    pub guest_init_ms: f64,
    pub compiled_funcs: usize,
    pub total_funcs: usize,
    pub code_bytes: usize,
    pub verify: Option<ReplayVerification>,
}

/// Run a cartridge synchronously through the exact same
/// loader, JIT, tic stepper, and hasher as the GUI. With
/// `verify_replay`, a brand-new guest is booted from tic 0
/// and re-run for the same tic count; the report carries the
/// bit-exact comparison result.
pub fn run_headless(
    cartridge_path: &Path,
    asset_override: Option<&Path>,
    tics: u64,
    png_out: Option<&Path>,
    verify_replay: bool,
) -> Result<HeadlessReport, String> {
    let resolved = load_cartridge(cartridge_path, asset_override).map_err(|e| e.to_string())?;
    let title = resolved.title.clone();
    let source_format = resolved.source_format.to_string();
    let (width, height) = (resolved.width, resolved.height);
    let mut runner = Runner::build(resolved.clone(), None, |_| {})?;
    for tic in 0..tics {
        let policy = if tic + 1 == tics {
            HashPolicy::Always
        } else {
            HashPolicy::Never
        };
        runner.tick_once_with_policy(policy)?;
    }
    let kind = runner.kind;
    let is_snapshot = kind == CartridgeKind::StateSnapshot;
    runner.ensure_frame_sha256();
    let frame_sha256 = runner.frame_sha256.clone();
    let gametic = runner.gametic;

    let (png_path, png_bytes, colors) = if let Some(out) = png_out {
        if is_snapshot {
            let rgba = diagnostic_rgba(&runner.last_snapshot_bytes[..], width, height);
            let bytes = write_png(&rgba, width, height, out)?;
            (Some(out.to_path_buf()), bytes, distinct_colors(&rgba))
        } else {
            let bytes = write_png(&runner.last_rgba[..], width, height, out)?;
            (Some(out.to_path_buf()), bytes, distinct_colors(&runner.last_rgba[..]))
        }
    } else {
        (None, 0, distinct_colors(&runner.last_rgba[..]))
    };

    let verify = if verify_replay {
        let t0 = Instant::now();
        let mut fresh = Runner::build(resolved, None, |_| {})?;
        for tic in 0..tics {
            // Final tic only: bit-identical hash, less hashing.
            let policy = if tic + 1 == tics {
                HashPolicy::Always
            } else {
                HashPolicy::Never
            };
            fresh.tick_once_with_policy(policy)?;
        }
        fresh.ensure_frame_sha256();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let actual = fresh.frame_sha256.clone();
        Some(if actual == frame_sha256 {
            ReplayVerification::Match {
                tics,
                sha256: actual,
                elapsed_ms,
            }
        } else {
            ReplayVerification::Mismatch {
                tics,
                expected: frame_sha256.clone(),
                actual,
            }
        })
    } else {
        None
    };

    let stats = runner.stats();
    Ok(HeadlessReport {
        cartridge_path: cartridge_path.to_path_buf(),
        source_format,
        title,
        kind,
        is_state_snapshot: is_snapshot,
        width,
        height,
        tics,
        gametic,
        frame_sha256,
        png_path,
        png_bytes,
        distinct_colors: colors,
        decode_ms: runner.decode_ms,
        ir_lower_ms: runner.ir_lower_ms,
        jit_init_ms: runner.jit_init_ms,
        guest_init_ms: runner.guest_init_ms,
        compiled_funcs: stats.compiled_funcs,
        total_funcs: stats.total_funcs,
        code_bytes: stats.code_bytes,
        verify,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_validator_rejects_host_ffi_builtins() {
        use uplcrane::{Builtin, Program, Term, Version};
        for bad in [
            Builtin::FfiOpen,
            Builtin::FfiCall,
            Builtin::FfiAlloc,
            Builtin::FfiRead,
            Builtin::FfiWrite,
            Builtin::FfiLoad64,
            Builtin::FfiStore64,
        ] {
            // Forbidden builtin nested deep inside Apply/Lam/Constr.
            let term = Term::Lam {
                param: "x".to_string(),
                body: Box::new(Term::Apply(
                    Box::new(Term::Constr {
                        tag: 0,
                        fields: vec![Term::Builtin(bad)],
                    }),
                    Box::new(Term::Var(uplcrane::ast::Name::named("x"))),
                )),
            };
            let program = Program {
                version: Version(1, 0, 0),
                term,
            };
            let err = validate_sandboxed_program(&program).unwrap_err();
            assert!(err.contains("forbidden"), "builtin {bad:?} err: {err}");
            assert!(err.contains(bad.name()), "err should name builtin: {err}");
        }
        // Standard and bounded guest-memory builtins stay allowed.
        for good in [
            Builtin::AddInteger,
            Builtin::MemLoadI32,
            Builtin::MemStore8,
            Builtin::MemCopy,
            Builtin::MemMove,
            Builtin::MemSet,
            Builtin::MemCmp,
            Builtin::MemInit,
            Builtin::I32Add,
            Builtin::FixedMul16,
        ] {
            let program = Program {
                version: Version(1, 0, 0),
                term: Term::Builtin(good),
            };
            assert!(
                validate_sandboxed_program(&program).is_ok(),
                "builtin {good:?} must stay allowed"
            );
        }
    }

    #[test]
    fn held_inputs_preserved_and_recorded_at_tic_zero() {
        let mut held = HeldInputSnapshot::default();
        held.track(&InputEvent::KeyDown(13));
        held.track(&InputEvent::KeyDown(32));
        held.track(&InputEvent::PadState { p1: 0x0101, p2: 0 });
        let descent = DescentArenaInput {
            throttle: 90,
            ..Default::default()
        };
        held.track(&InputEvent::DescentArena(descent));
        held.track(&InputEvent::KeyUp(32));
        // Recording restart: snapshot events land at bucket 0.
        let mut log = ReplayLog::new();
        for ev in held.replay_events() {
            log.record(0, ev);
        }
        let at_zero = log.events_at(0);
        assert!(at_zero.contains(&InputEvent::KeyDown(13)), "{at_zero:?}");
        assert!(!at_zero.contains(&InputEvent::KeyDown(32)), "{at_zero:?}");
        assert!(at_zero.contains(&InputEvent::PadState { p1: 0x0101, p2: 0 }));
        assert!(at_zero.contains(&InputEvent::DescentArena(descent)));
    }

    #[test]
    fn mouse_deltas_apply_to_one_tic_then_clear() {
        let base = DescentArenaInput {
            yaw: 100,
            pitch: -100,
            ..Default::default()
        };
        let (mut dx, mut dy) = (10i32, -5i32);
        let merged = consume_pending_mouse(base, &mut dx, &mut dy);
        assert_eq!((merged.yaw, merged.pitch), (180, -140));
        assert_eq!((dx, dy), (0, 0));
        // Next tic with no new movement: arena unchanged.
        let next = consume_pending_mouse(base, &mut dx, &mut dy);
        assert_eq!(next, base);
        // Saturation at the i16 edges, never wrap.
        let (mut dx, mut dy) = (i32::MAX, i32::MIN);
        let wild = consume_pending_mouse(base, &mut dx, &mut dy);
        assert_eq!((wild.yaw, wild.pitch), (i16::MAX, i16::MIN));
    }

    #[test]
    fn clock_mode_targets() {
        assert_eq!(ClockMode::Native.target_hz(35), Some(35.0));
        assert_eq!(ClockMode::Native.target_hz(60), Some(60.0));
        assert_eq!(ClockMode::Hz35.target_hz(60), Some(35.0));
        assert_eq!(ClockMode::Hz60.target_hz(35), Some(60.0));
        assert_eq!(ClockMode::Uncapped.target_hz(35), None);
    }

    #[test]
    fn diagnostic_rgba_encodes_snapshot_bytes() {
        let snap: Vec<u8> = (0..=255u8).collect();
        let rgba = diagnostic_rgba(&snap, 320, 200);
        assert_eq!(rgba.len(), 320 * 200 * 4);
        // First tile is byte 0 scaled; second tile is byte 1.
        assert_eq!(rgba[(2 * 320 + 4) * 4], 1);
        assert!(distinct_colors(&rgba) > 10);
    }

    #[test]
    fn frame_sha256_is_full_hex() {
        use sha2::{Digest, Sha256};
        // Well-known SHA-256 of the empty input.
        assert_eq!(
            sha256_hex(&[]),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut hasher = Sha256::new();
        hasher.update([1u8, 2, 3]);
        assert_eq!(sha256_hex(&[1, 2, 3]).len(), 64);
    }

    #[test]
    fn arc_framebuffer_sharing_is_zero_copy_when_unchanged() {
        let mut last: Arc<[u8]> = Arc::from([]);
        let (mut w, mut h, mut generation) = (0u32, 0u32, 0u64);
        let frame_a = [1u8, 2, 3, 4, 5, 6, 7, 8];
        assert!(update_pixel_frame(
            &mut last, &mut w, &mut h, &mut generation, 2, 1, &frame_a
        ));
        assert_eq!(generation, 1);
        let first = Arc::clone(&last);

        // Identical dimensions and bytes: same allocation, no bump.
        assert!(!update_pixel_frame(
            &mut last, &mut w, &mut h, &mut generation, 2, 1, &frame_a
        ));
        assert!(Arc::ptr_eq(&first, &last));
        assert_eq!(generation, 1);

        // Cloning a published snapshot shares the allocation.
        let snap = FrameBufferSnapshot {
            generation,
            width: w,
            height: h,
            rgba: Arc::clone(&last),
        };
        let snap_clone = snap.clone();
        assert!(Arc::ptr_eq(&snap.rgba, &snap_clone.rgba));

        // Changed bytes: new allocation, generation increments.
        let frame_b = [9u8, 2, 3, 4, 5, 6, 7, 8];
        assert!(update_pixel_frame(
            &mut last, &mut w, &mut h, &mut generation, 2, 1, &frame_b
        ));
        assert!(!Arc::ptr_eq(&first, &last));
        assert_eq!(generation, 2);
        assert_eq!(&*last, &frame_b[..]);

        // Same bytes under new dimensions also counts as changed.
        assert!(update_pixel_frame(
            &mut last, &mut w, &mut h, &mut generation, 1, 2, &frame_b
        ));
        assert_eq!(generation, 3);
        assert_eq!((w, h), (1, 2));

        // Snapshot records follow the same rule.
        let mut snap_bytes: Arc<[u8]> = Arc::from([]);
        let mut snap_generation = 0u64;
        assert!(update_snapshot_frame(
            &mut snap_bytes,
            &mut snap_generation,
            b"CFSN-record-v1"
        ));
        let snap_first = Arc::clone(&snap_bytes);
        assert!(!update_snapshot_frame(
            &mut snap_bytes,
            &mut snap_generation,
            b"CFSN-record-v1"
        ));
        assert!(Arc::ptr_eq(&snap_first, &snap_bytes));
        assert_eq!(snap_generation, 1);
        assert!(update_snapshot_frame(
            &mut snap_bytes,
            &mut snap_generation,
            b"CFSN-record-v2"
        ));
        assert!(!Arc::ptr_eq(&snap_first, &snap_bytes));
        assert_eq!(snap_generation, 2);

        // Empty default snapshot: no bytes, generation zero.
        let empty = FrameBufferSnapshot::default();
        assert!(empty.rgba.is_empty());
        assert_eq!(empty.generation, 0);
    }

    #[test]
    fn lazy_sha256_skipping_is_bit_exact() {
        use sha2::{Digest, Sha256};
        // Independent oracle: digest straight from sha2.
        let independent = |bytes: &[u8]| -> String {
            let digest = Sha256::digest(bytes);
            digest.iter().map(|b| format!("{b:02x}")).collect()
        };
        assert_eq!(HASH_REFRESH_INTERVAL, Duration::from_millis(500));

        let mut last: Arc<[u8]> = Arc::from([]);
        let (mut w, mut h, mut generation) = (0u32, 0u32, 0u64);
        let mut hashed_generation = u64::MAX;
        let mut last_hash_instant = Instant::now();

        // First frame hashed (initial load).
        let frame1 = [1u8, 2, 3, 4];
        assert!(update_pixel_frame(
            &mut last, &mut w, &mut h, &mut generation, 1, 1, &frame1
        ));
        assert!(hash_should_compute(
            HashPolicy::Always,
            hashed_generation,
            generation,
            last_hash_instant
        ));
        let mut frame_sha256 = compute_frame_sha256(false, &last, &[]);
        hashed_generation = generation;
        last_hash_instant = Instant::now();
        assert_eq!(frame_sha256, independent(&frame1));
        // Clean: Always does not recompute.
        assert!(!hash_should_compute(
            HashPolicy::Always,
            hashed_generation,
            generation,
            last_hash_instant
        ));

        // Changed frame under Never: hash stays stale, not wrong.
        let frame2 = [5u8, 6, 7, 8];
        assert!(update_pixel_frame(
            &mut last, &mut w, &mut h, &mut generation, 1, 1, &frame2
        ));
        assert!(!hash_should_compute(
            HashPolicy::Never,
            hashed_generation,
            generation,
            last_hash_instant
        ));
        // Lazy inside the 500 ms cadence also skips.
        assert!(!hash_should_compute(
            HashPolicy::Lazy,
            hashed_generation,
            generation,
            last_hash_instant
        ));
        assert_eq!(frame_sha256, independent(&frame1));
        assert_ne!(frame_sha256, independent(&frame2));
        // Lazy once the cadence has elapsed computes.
        let long_ago = Instant::now() - Duration::from_millis(600);
        assert!(hash_should_compute(
            HashPolicy::Lazy,
            hashed_generation,
            generation,
            long_ago
        ));
        // On-demand refresh (pause / stop-recording / final tic)
        // lands bit-exact on the current bytes.
        frame_sha256 = compute_frame_sha256(false, &last, &[]);
        hashed_generation = generation;
        assert_eq!(frame_sha256, independent(&frame2));
        assert_eq!(frame_sha256, sha256_hex(&frame2));

        // Unchanged frame: no generation bump, hash already exact.
        assert!(!update_pixel_frame(
            &mut last, &mut w, &mut h, &mut generation, 1, 1, &frame2
        ));
        assert_eq!(hashed_generation, generation);
        assert_eq!(frame_sha256, independent(&frame2));

        // Snapshot guests hash the raw record, never RGBA bytes.
        let record = b"CFSN-state-record-bytes";
        let pixel = [0xAAu8, 0xBB, 0xCC, 0xDD];
        assert_eq!(
            compute_frame_sha256(true, &pixel, record),
            independent(record)
        );
        assert_ne!(
            compute_frame_sha256(true, &pixel, record),
            independent(&pixel)
        );
    }

    #[test]
    fn shared_state_snapshot_shares_telemetry_arc_when_unchanged() {
        let shared = Arc::new(Mutex::new(SharedState {
            phase: RuntimePhase::Running,
            telemetry: Arc::new(TelemetrySnapshot {
                title: "DOOM".to_string(),
                tic_count: 7,
                ..TelemetrySnapshot::default()
            }),
            framebuffer: FrameBufferSnapshot {
                generation: 3,
                width: 2,
                height: 1,
                rgba: Arc::from([1u8, 2, 3, 4, 5, 6, 7, 8]),
            },
            shelf: None,
        }));

        // Repeated snapshots share the telemetry (and pixel)
        // allocation: zero string/byte copies on the GUI thread.
        let first = lock_shared(&shared).clone();
        let second = lock_shared(&shared).clone();
        assert!(Arc::ptr_eq(&first.telemetry, &second.telemetry));
        assert!(Arc::ptr_eq(&first.framebuffer.rgba, &second.framebuffer.rgba));
        assert_eq!(first.telemetry.title, "DOOM");
        assert_eq!(first.telemetry.tic_count, 7);

        // Publishing identical telemetry keeps the same Arc;
        // changed telemetry swaps in a fresh one.
        let same = Arc::clone(&first.telemetry);
        {
            let mut guard = lock_shared(&shared);
            if *guard.telemetry != *same {
                guard.telemetry = same;
            }
        }
        assert!(Arc::ptr_eq(&lock_shared(&shared).telemetry, &first.telemetry));
        let changed = Arc::new(TelemetrySnapshot {
            tic_count: 8,
            ..TelemetrySnapshot::default()
        });
        lock_shared(&shared).telemetry = Arc::clone(&changed);
        assert!(Arc::ptr_eq(&lock_shared(&shared).telemetry, &changed));
        assert!(!Arc::ptr_eq(&lock_shared(&shared).telemetry, &first.telemetry));
    }

    #[test]
    fn advance_next_due_is_drift_free_and_clamps_overruns() {
        let period = Duration::from_millis(16);
        let t0 = Instant::now();
        // Tic scheduled at t0 finishes at t0+5ms: next due is
        // t0+period exactly, NOT finish+period (which would
        // drift slow by the tic's execution time every tic).
        assert_eq!(
            advance_next_due(t0, period, t0 + Duration::from_millis(5)),
            t0 + period
        );
        // Slight overrun into the next period: schedule is
        // preserved (next due already past -> tic immediately).
        assert_eq!(
            advance_next_due(t0, period, t0 + Duration::from_millis(20)),
            t0 + period
        );
        // Exactly one period behind (now == next + period):
        // not yet clamped.
        assert_eq!(
            advance_next_due(t0, period, t0 + 2 * period),
            t0 + period
        );
        // Behind by more than one period: clamped to now, no
        // spiral-of-death catch-up burst.
        let late = t0 + Duration::from_millis(100);
        assert_eq!(advance_next_due(t0, period, late), late);
    }

    #[test]
    fn frame_waker_coalesces_burst_and_rearms_after_clear() {
        use std::sync::atomic::AtomicUsize;
        let notified = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&notified);
        let waker = FrameWaker::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        assert!(!waker.frame_wake_pending.load(Ordering::SeqCst));

        // A burst of publishes notifies exactly once.
        waker.wake();
        waker.wake();
        waker.wake();
        assert_eq!(notified.load(Ordering::SeqCst), 1);
        assert!(waker.frame_wake_pending.load(Ordering::SeqCst));

        // Consuming the wake (GUI side) re-arms the signal:
        // the next burst notifies again, exactly once.
        waker.clear();
        assert!(!waker.frame_wake_pending.load(Ordering::SeqCst));
        waker.wake();
        waker.wake();
        assert_eq!(notified.load(Ordering::SeqCst), 2);
        assert!(waker.frame_wake_pending.load(Ordering::SeqCst));
    }
}
