//! Keyboard, mouse, and gamepad input translation for every
//! guest ABI, plus the deterministic per-tic replay log.
//!
//! Wire layouts are copied from the real guest hosts:
//! - SNES joypad bits (uplcrane-snes `snes_guest.c` / host
//!   `scheduled_inputs`): bit0 B, 1 Y, 2 Select, 3 Start,
//!   4 Up, 5 Down, 6 Left, 7 Right, 8 A, 9 X, 10 L, 11 R.
//! - Descent arena (uplc-descent `descent_abi.h`): 12-byte
//!   little-endian `descent_input_t` in 16-byte slots at
//!   `INPUT_ARENA_PTR`: pitch i16, heading i16, bank i16,
//!   forward i8, sideways i8, vertical i8, buttons u8
//!   (bit0 primary fire … bit6 automap), weapon_select u8.
//! - Clay Fighter arena (uplc-clayfighter `clay_abi.h`):
//!   8 x u32 at `INPUT_ARENA_PTR`: magic `CFIN`, p1 buttons,
//!   p2 buttons, control mode, seed, reset request, reserved.
//!   Buttons: Left, Right, Up, Down, LP, HP, LK, HK, SP1,
//!   SP2, SP3, SUPER.

use winit::keyboard::KeyCode;

/// PureDOOM `doom_key_t` values (mirrors `doom/src/lib.rs`).
pub mod doom_key {
    pub const TAB: i64 = 9;
    pub const ENTER: i64 = 13;
    pub const ESCAPE: i64 = 27;
    pub const SPACE: i64 = 32;
    pub const BACKSPACE: i64 = 127;
    pub const CTRL: i64 = 0x80 + 0x1d;
    pub const SHIFT: i64 = 0x80 + 0x36;
    pub const ALT: i64 = 0x80 + 0x38;
    pub const LEFT_ARROW: i64 = 0xac;
    pub const UP_ARROW: i64 = 0xad;
    pub const RIGHT_ARROW: i64 = 0xae;
    pub const DOWN_ARROW: i64 = 0xaf;
    pub const PAUSE: i64 = 0xff;
    pub const fn f_key(n: i64) -> i64 {
        match n {
            11 => 0x80 + 0x57,
            12 => 0x80 + 0x58,
            _ => 0x80 + 0x3b + (n - 1),
        }
    }
}

/// SNES joypad bits (LakeSnes serial order).
pub mod snes_bit {
    pub const B: u16 = 1 << 0;
    pub const Y: u16 = 1 << 1;
    pub const SELECT: u16 = 1 << 2;
    pub const START: u16 = 1 << 3;
    pub const UP: u16 = 1 << 4;
    pub const DOWN: u16 = 1 << 5;
    pub const LEFT: u16 = 1 << 6;
    pub const RIGHT: u16 = 1 << 7;
    pub const A: u16 = 1 << 8;
    pub const X: u16 = 1 << 9;
    pub const L: u16 = 1 << 10;
    pub const R: u16 = 1 << 11;
}

/// Descent arena button bits (byte 9 of `descent_input_t`).
pub mod descent_btn {
    pub const PRIMARY_FIRE: u8 = 1 << 0;
    pub const SECONDARY_FIRE: u8 = 1 << 1;
    pub const AFTERBURNER: u8 = 1 << 2;
    pub const HEADLIGHT: u8 = 1 << 3;
    pub const FLARE: u8 = 1 << 4;
    pub const REAR_VIEW: u8 = 1 << 5;
    pub const AUTOMAP: u8 = 1 << 6;
}

/// Clay Fighter input-arena button bits.
pub mod clay_btn {
    pub const LEFT: u32 = 1 << 0;
    pub const RIGHT: u32 = 1 << 1;
    pub const UP: u32 = 1 << 2;
    pub const DOWN: u32 = 1 << 3;
    pub const LP: u32 = 1 << 4;
    pub const HP: u32 = 1 << 5;
    pub const LK: u32 = 1 << 6;
    pub const HK: u32 = 1 << 7;
    pub const SP1: u32 = 1 << 8;
    pub const SP2: u32 = 1 << 9;
    pub const SP3: u32 = 1 << 10;
    pub const SUPER: u32 = 1 << 11;
}

/// Clay Fighter control mode: attract (CPU vs CPU showcase).
pub const CLAY_MODE_ATTRACT: u32 = 3;
/// Clay Fighter control mode: 1P vs AI.
pub const CLAY_MODE_1P_VS_AI: u32 = 1;
/// Clay Fighter default PRNG seed (`CF_DEFAULT_SEED`).
pub const CLAY_DEFAULT_SEED: u32 = 0xC1A7_F167;
/// Clay Fighter input-arena magic (`CFIN`).
pub const CLAY_INPUT_MAGIC: u32 = 0x4346_494E;

/// One Descent player input, mapped onto the packed 12-byte
/// `descent_input_t` wire record. Field aliases follow the
/// player spec vocabulary: `yaw` is the wire `heading`,
/// `roll` is the wire `bank`, `throttle` is wire `forward`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescentArenaInput {
    pub slot: u8,
    pub buttons: u32,
    pub pitch: i16,
    pub yaw: i16,
    pub roll: i16,
    pub throttle: i16,
    pub sideways: i16,
    pub vertical: i16,
    pub weapon_select: u8,
}

impl Default for DescentArenaInput {
    fn default() -> Self {
        Self {
            slot: 0,
            buttons: 0,
            pitch: 0,
            yaw: 0,
            roll: 0,
            throttle: 0,
            sideways: 0,
            vertical: 0,
            weapon_select: 0,
        }
    }
}

fn clamp_i8(v: i16) -> i8 {
    v.clamp(-127, 127) as i8
}

/// Saturating `i32` → `i16` conversion for combined
/// keyboard + gamepad axes: full gamepad deflection plus a
/// same-direction keyboard axis pins at the `i16` edge
/// instead of overflowing/wrapping.
pub fn clamp_i16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

impl DescentArenaInput {
    /// Pack into the 12-byte little-endian wire record
    /// (offsets: pitch 0, heading 2, bank 4, forward 6,
    /// sideways 7, vertical 8, buttons 9, weapon 10).
    /// Movement fields clamp to the legal -127..=127 band.
    pub fn pack12(&self) -> [u8; 12] {
        let mut r = [0u8; 12];
        r[0..2].copy_from_slice(&self.pitch.to_le_bytes());
        r[2..4].copy_from_slice(&self.yaw.to_le_bytes());
        r[4..6].copy_from_slice(&self.roll.to_le_bytes());
        r[6] = clamp_i8(self.throttle) as u8;
        r[7] = clamp_i8(self.sideways) as u8;
        r[8] = clamp_i8(self.vertical) as u8;
        r[9] = (self.buttons & 0x7f) as u8;
        r[10] = self.weapon_select & 0x0f;
        r
    }
}

/// Write one packed Descent record into arena `slot`
/// (16-byte stride at `INPUT_ARENA_PTR`).
pub fn write_descent_arena(mem: &mut [u8], slot: u8, record: &[u8; 12]) -> bool {
    let at = crate::cartridge::INPUT_ARENA_PTR + slot as usize * 16;
    match mem.get_mut(at..at + 12) {
        Some(dst) => {
            dst.copy_from_slice(record);
            true
        }
        None => false,
    }
}

/// Write the 32-byte Clay Fighter `cf_input_arena_t`.
pub fn write_clay_arena(
    mem: &mut [u8],
    p1_buttons: u32,
    p2_buttons: u32,
    control_mode: u32,
    seed: u32,
    reset_req: u32,
) -> bool {
    let at = crate::cartridge::INPUT_ARENA_PTR;
    let words = [
        CLAY_INPUT_MAGIC,
        p1_buttons,
        p2_buttons,
        control_mode,
        seed,
        reset_req,
        0,
        0,
    ];
    match mem.get_mut(at..at + 32) {
        Some(dst) => {
            for (i, w) in words.iter().enumerate() {
                dst[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            true
        }
        None => false,
    }
}

/// One input event delivered to the runtime worker. The
/// runtime applies each event through the channel matching
/// the loaded cartridge kind and ignores the rest, so a
/// single merged stream can drive any guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    KeyDown(i64),
    KeyUp(i64),
    PadState { p1: u16, p2: u16 },
    DescentArena(DescentArenaInput),
    ClayPad { p1: u32, p2: u32 },
    MouseDelta { dx: i32, dy: i32 },
}

/// Map a winit key to a PureDOOM `doom_key_t` value.
pub fn doom_key_for(code: KeyCode) -> Option<i64> {
    use doom_key::*;
    Some(match code {
        KeyCode::KeyA => b'a' as i64,
        KeyCode::KeyB => b'b' as i64,
        KeyCode::KeyC => b'c' as i64,
        KeyCode::KeyD => b'd' as i64,
        KeyCode::KeyE => b'e' as i64,
        KeyCode::KeyF => b'f' as i64,
        KeyCode::KeyG => b'g' as i64,
        KeyCode::KeyH => b'h' as i64,
        KeyCode::KeyI => b'i' as i64,
        KeyCode::KeyJ => b'j' as i64,
        KeyCode::KeyK => b'k' as i64,
        KeyCode::KeyL => b'l' as i64,
        KeyCode::KeyM => b'm' as i64,
        KeyCode::KeyN => b'n' as i64,
        KeyCode::KeyO => b'o' as i64,
        KeyCode::KeyP => b'p' as i64,
        KeyCode::KeyQ => b'q' as i64,
        KeyCode::KeyR => b'r' as i64,
        KeyCode::KeyS => b's' as i64,
        KeyCode::KeyT => b't' as i64,
        KeyCode::KeyU => b'u' as i64,
        KeyCode::KeyV => b'v' as i64,
        KeyCode::KeyW => b'w' as i64,
        KeyCode::KeyX => b'x' as i64,
        KeyCode::KeyY => b'y' as i64,
        KeyCode::KeyZ => b'z' as i64,
        KeyCode::Digit0 => b'0' as i64,
        KeyCode::Digit1 => b'1' as i64,
        KeyCode::Digit2 => b'2' as i64,
        KeyCode::Digit3 => b'3' as i64,
        KeyCode::Digit4 => b'4' as i64,
        KeyCode::Digit5 => b'5' as i64,
        KeyCode::Digit6 => b'6' as i64,
        KeyCode::Digit7 => b'7' as i64,
        KeyCode::Digit8 => b'8' as i64,
        KeyCode::Digit9 => b'9' as i64,
        KeyCode::ArrowUp => UP_ARROW,
        KeyCode::ArrowDown => DOWN_ARROW,
        KeyCode::ArrowLeft => LEFT_ARROW,
        KeyCode::ArrowRight => RIGHT_ARROW,
        KeyCode::Enter | KeyCode::NumpadEnter => ENTER,
        KeyCode::Escape => ESCAPE,
        KeyCode::Tab => TAB,
        KeyCode::Space => SPACE,
        KeyCode::Backspace => BACKSPACE,
        KeyCode::ShiftLeft | KeyCode::ShiftRight => SHIFT,
        KeyCode::ControlLeft | KeyCode::ControlRight => CTRL,
        KeyCode::AltLeft | KeyCode::AltRight => ALT,
        KeyCode::F1 => f_key(1),
        KeyCode::F2 => f_key(2),
        KeyCode::F3 => f_key(3),
        KeyCode::F4 => f_key(4),
        KeyCode::F5 => f_key(5),
        KeyCode::F6 => f_key(6),
        KeyCode::F7 => f_key(7),
        KeyCode::F8 => f_key(8),
        KeyCode::F9 => f_key(9),
        KeyCode::F10 => f_key(10),
        KeyCode::F11 => f_key(11),
        KeyCode::F12 => f_key(12),
        KeyCode::Comma => b',' as i64,
        KeyCode::Period | KeyCode::NumpadDecimal => b'.' as i64,
        KeyCode::Minus | KeyCode::NumpadSubtract => b'-' as i64,
        KeyCode::Equal => b'=' as i64,
        KeyCode::Semicolon => b';' as i64,
        KeyCode::Quote => b'\'' as i64,
        KeyCode::Slash | KeyCode::NumpadDivide => b'/' as i64,
        KeyCode::BracketLeft => b'[' as i64,
        KeyCode::BracketRight => b']' as i64,
        KeyCode::NumpadMultiply => b'*' as i64,
        KeyCode::Pause => PAUSE,
        _ => return None,
    })
}

/// Map a winit key to a SNES joypad bit.
/// Arrows drive the D-pad; Z=B, X=A, A=Y, S=X, Q=L, W=R,
/// Enter=Start, right Shift=Select.
pub fn snes_bit_for(code: KeyCode) -> Option<u16> {
    use snes_bit::*;
    Some(match code {
        KeyCode::ArrowUp => UP,
        KeyCode::ArrowDown => DOWN,
        KeyCode::ArrowLeft => LEFT,
        KeyCode::ArrowRight => RIGHT,
        KeyCode::KeyZ => B,
        KeyCode::KeyX => A,
        KeyCode::KeyA => Y,
        KeyCode::KeyS => X,
        KeyCode::KeyQ => L,
        KeyCode::KeyW => R,
        KeyCode::Enter | KeyCode::NumpadEnter => START,
        KeyCode::ShiftRight => SELECT,
        _ => return None,
    })
}

/// Map a winit key to a Clay Fighter P1 button bit.
/// Arrows/WASD move; J=LP, K=HP, U=LK, I=HK, H=SP1,
/// ; (Semicolon)=SP2, Enter=SUPER.
pub fn clay_bit_for(code: KeyCode) -> Option<u32> {
    use clay_btn::*;
    Some(match code {
        KeyCode::ArrowLeft | KeyCode::KeyA => LEFT,
        KeyCode::ArrowRight | KeyCode::KeyD => RIGHT,
        KeyCode::ArrowUp | KeyCode::KeyW => UP,
        KeyCode::ArrowDown | KeyCode::KeyS => DOWN,
        KeyCode::KeyJ => LP,
        KeyCode::KeyK => HP,
        KeyCode::KeyU => LK,
        KeyCode::KeyI => HK,
        KeyCode::KeyH => SP1,
        KeyCode::Semicolon => SP2,
        KeyCode::Enter | KeyCode::NumpadEnter => SUPER,
        _ => return None,
    })
}

/// Per-tic recorded input buckets. Index `n` holds the events
/// delivered after `n` tics completed (i.e. applied before tic
/// `n + 1` during replay).
pub type RecordedTicEvents = Vec<Vec<InputEvent>>;

/// Deterministic replay log recorded from `StartRecording`.
#[derive(Debug, Clone, Default)]
pub struct ReplayLog {
    pub buckets: RecordedTicEvents,
}

impl ReplayLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.buckets.clear();
    }

    /// Record `ev` against the number of completed tics.
    pub fn record(&mut self, completed_tics: u64, ev: InputEvent) {
        let idx = completed_tics as usize;
        if self.buckets.len() <= idx {
            self.buckets.resize_with(idx + 1, Vec::new);
        }
        self.buckets[idx].push(ev);
    }

    /// Events to apply before tic `completed_tics + 1`.
    pub fn events_at(&self, completed_tics: u64) -> &[InputEvent] {
        self.buckets
            .get(completed_tics as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Number of tic buckets covered (last recorded tic + 1).
    pub fn tic_len(&self) -> u64 {
        self.buckets.len() as u64
    }

    pub fn total_events(&self) -> usize {
        self.buckets.iter().map(Vec::len).sum()
    }
}

/// Merged live input state derived from the currently held
/// keys plus the latest gamepad poll. `on_key` and
/// `apply_gamepad` return only the events that changed, so
/// the UI can forward them straight to the runtime worker.
#[derive(Debug, Clone, Default)]
pub struct LiveInput {
    held: Vec<KeyCode>,
    pad: (u16, u16),
    clay: (u32, u32),
    descent: DescentArenaInput,
    gp_pad: u16,
    gp_pitch: i16,
    gp_yaw: i16,
}

impl LiveInput {
    pub fn new() -> Self {
        Self::default()
    }

    fn set_held(&mut self, code: KeyCode, pressed: bool) {
        if pressed {
            if !self.held.contains(&code) {
                self.held.push(code);
            }
        } else {
            self.held.retain(|k| *k != code);
        }
    }

    fn recompute_descent(&mut self) -> DescentArenaInput {
        let held = |c: KeyCode| self.held.contains(&c);
        let mut d = DescentArenaInput::default();
        d.pitch = clamp_i16(
            (if held(KeyCode::ArrowDown) { 12000 } else { 0 })
                + (if held(KeyCode::ArrowUp) { -12000 } else { 0 })
                + self.gp_pitch as i32,
        );
        d.yaw = clamp_i16(
            (if held(KeyCode::ArrowRight) { 6000 } else { 0 })
                + (if held(KeyCode::ArrowLeft) { -6000 } else { 0 })
                + self.gp_yaw as i32,
        );
        d.roll = clamp_i16(
            (if held(KeyCode::KeyE) { 6000 } else { 0 })
                + (if held(KeyCode::KeyQ) { -6000 } else { 0 }),
        );
        d.throttle = clamp_i16(
            (if held(KeyCode::KeyW) { 90 } else { 0 })
                + (if held(KeyCode::KeyS) { -90 } else { 0 }),
        );
        d.sideways = clamp_i16(
            (if held(KeyCode::KeyD) { 80 } else { 0 })
                + (if held(KeyCode::KeyA) { -80 } else { 0 }),
        );
        d.vertical = clamp_i16(
            (if held(KeyCode::KeyR) { 60 } else { 0 })
                + (if held(KeyCode::KeyF) { -60 } else { 0 }),
        );
        let mut buttons = 0u32;
        if held(KeyCode::Space) {
            buttons |= descent_btn::PRIMARY_FIRE as u32;
        }
        if held(KeyCode::KeyC) {
            buttons |= descent_btn::SECONDARY_FIRE as u32;
        }
        if held(KeyCode::ShiftLeft) || held(KeyCode::ShiftRight) {
            buttons |= descent_btn::AFTERBURNER as u32;
        }
        if held(KeyCode::KeyL) {
            buttons |= descent_btn::HEADLIGHT as u32;
        }
        if held(KeyCode::Tab) {
            buttons |= descent_btn::AUTOMAP as u32;
        }
        d.buttons = buttons;
        d
    }

    fn sync_states(&mut self, events: &mut Vec<InputEvent>) {
        let mut pad = self.gp_pad;
        let mut clay = 0u32;
        for code in &self.held {
            if let Some(bit) = snes_bit_for(*code) {
                pad |= bit;
            }
            if let Some(bit) = clay_bit_for(*code) {
                clay |= bit;
            }
        }
        // Gamepad SNES bits double as Clay Fighter buttons.
        if self.gp_pad & snes_bit::LEFT != 0 {
            clay |= clay_btn::LEFT;
        }
        if self.gp_pad & snes_bit::RIGHT != 0 {
            clay |= clay_btn::RIGHT;
        }
        if self.gp_pad & snes_bit::UP != 0 {
            clay |= clay_btn::UP;
        }
        if self.gp_pad & snes_bit::DOWN != 0 {
            clay |= clay_btn::DOWN;
        }
        if self.gp_pad & snes_bit::B != 0 {
            clay |= clay_btn::LP;
        }
        if self.gp_pad & snes_bit::A != 0 {
            clay |= clay_btn::HP;
        }
        if self.gp_pad & snes_bit::Y != 0 {
            clay |= clay_btn::LK;
        }
        if self.gp_pad & snes_bit::X != 0 {
            clay |= clay_btn::HK;
        }
        if self.gp_pad & snes_bit::L != 0 {
            clay |= clay_btn::SP1;
        }
        if self.gp_pad & snes_bit::R != 0 {
            clay |= clay_btn::SP2;
        }
        if self.gp_pad & snes_bit::START != 0 {
            clay |= clay_btn::SUPER;
        }
        if (pad, 0u16) != self.pad {
            self.pad = (pad, 0);
            events.push(InputEvent::PadState { p1: pad, p2: 0 });
        }
        if (clay, 0u32) != self.clay {
            self.clay = (clay, 0);
            events.push(InputEvent::ClayPad { p1: clay, p2: 0 });
        }
        let descent = self.recompute_descent();
        if descent != self.descent {
            self.descent = descent;
            events.push(InputEvent::DescentArena(descent));
        }
    }

    /// Feed one keyboard press/release; returns changed events.
    pub fn on_key(&mut self, code: KeyCode, pressed: bool) -> Vec<InputEvent> {
        let mut events = Vec::new();
        if let Some(key) = doom_key_for(code) {
            events.push(if pressed {
                InputEvent::KeyDown(key)
            } else {
                InputEvent::KeyUp(key)
            });
        }
        self.set_held(code, pressed);
        self.sync_states(&mut events);
        events
    }

    /// Release every held keyboard key (window focus loss):
    /// emits a `KeyUp` per held key plus the resulting
    /// zeroed pad / clay / Descent-arena states, and clears
    /// the held set so no key can stick after refocus.
    pub fn release_all_keys(&mut self) -> Vec<InputEvent> {
        let mut events = Vec::new();
        let held = std::mem::take(&mut self.held);
        for code in &held {
            if let Some(key) = doom_key_for(*code) {
                events.push(InputEvent::KeyUp(key));
            }
        }
        self.sync_states(&mut events);
        events
    }

    /// Merge one gamepad poll; returns changed events.
    pub fn apply_gamepad(&mut self, gp: &GamepadState) -> Vec<InputEvent> {
        self.gp_pad = gp.p1;
        self.gp_pitch = gp.pitch;
        self.gp_yaw = gp.yaw;
        let mut events = Vec::new();
        self.sync_states(&mut events);
        events
    }

    pub fn pad(&self) -> (u16, u16) {
        self.pad
    }

    pub fn descent(&self) -> DescentArenaInput {
        self.descent
    }
}

/// One gamepad poll snapshot, pre-translated to SNES pad bits
/// (player 1) plus Descent stick axes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GamepadState {
    pub p1: u16,
    pub p2: u16,
    /// Left stick X as Descent yaw (-32768..=32767).
    pub yaw: i16,
    /// Left stick Y as Descent pitch (up is negative).
    pub pitch: i16,
}

/// `gilrs` gamepad wrapper. Degrades to a permanent no-op when
/// no gamepad backend is available (headless/sandbox), exactly
/// like the keyboard path degrades without a window.
pub struct GamepadPoller {
    gilrs: Option<gilrs::Gilrs>,
}

impl GamepadPoller {
    pub fn new() -> Self {
        Self {
            gilrs: gilrs::Gilrs::new().ok(),
        }
    }

    /// Whether a gamepad backend initialized successfully.
    pub fn is_available(&self) -> bool {
        self.gilrs.is_some()
    }

    /// Poll the first connected gamepad (player 1).
    pub fn poll(&mut self) -> GamepadState {
        let Some(gilrs) = self.gilrs.as_mut() else {
            return GamepadState::default();
        };
        while gilrs.next_event().is_some() {}
        let mut state = GamepadState::default();
        for (_id, gamepad) in gilrs.gamepads() {
            if !gamepad.is_connected() {
                continue;
            }
            use gilrs::{Axis, Button};
            let mut p1 = 0u16;
            let pressed = |b: Button| gamepad.is_pressed(b);
            if pressed(Button::East) {
                p1 |= snes_bit::A;
            }
            if pressed(Button::South) {
                p1 |= snes_bit::B;
            }
            if pressed(Button::North) {
                p1 |= snes_bit::X;
            }
            if pressed(Button::West) {
                p1 |= snes_bit::Y;
            }
            if pressed(Button::LeftTrigger2) {
                p1 |= snes_bit::L;
            }
            if pressed(Button::RightTrigger2) {
                p1 |= snes_bit::R;
            }
            if pressed(Button::Select) {
                p1 |= snes_bit::SELECT;
            }
            if pressed(Button::Start) {
                p1 |= snes_bit::START;
            }
            if pressed(Button::DPadUp) {
                p1 |= snes_bit::UP;
            }
            if pressed(Button::DPadDown) {
                p1 |= snes_bit::DOWN;
            }
            if pressed(Button::DPadLeft) {
                p1 |= snes_bit::LEFT;
            }
            if pressed(Button::DPadRight) {
                p1 |= snes_bit::RIGHT;
            }
            state.p1 = p1;
            state.yaw = axis_to_i16(gamepad.value(Axis::LeftStickX));
            state.pitch = axis_to_i16(gamepad.value(Axis::LeftStickY)).saturating_neg();
            break;
        }
        state
    }
}

fn axis_to_i16(v: f32) -> i16 {
    if v.abs() < 0.15 {
        return 0;
    }
    (v.clamp(-1.0, 1.0) * 32767.0) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doom_key_mapping_values() {
        assert_eq!(doom_key_for(KeyCode::ArrowUp), Some(0xad));
        assert_eq!(doom_key_for(KeyCode::ArrowLeft), Some(0xac));
        assert_eq!(doom_key_for(KeyCode::Escape), Some(27));
        assert_eq!(doom_key_for(KeyCode::Enter), Some(13));
        assert_eq!(doom_key_for(KeyCode::KeyA), Some(b'a' as i64));
        assert_eq!(doom_key_for(KeyCode::Digit5), Some(b'5' as i64));
        assert_eq!(doom_key_for(KeyCode::ControlLeft), Some(doom_key::CTRL));
        assert_eq!(doom_key_for(KeyCode::F5), Some(doom_key::f_key(5)));
        assert_eq!(doom_key_for(KeyCode::F11), Some(doom_key::f_key(11)));
        assert_eq!(doom_key_for(KeyCode::CapsLock), None);
    }

    #[test]
    fn snes_bit_order_is_lakesnes_serial() {
        assert_eq!(snes_bit_for(KeyCode::KeyZ), Some(1 << 0)); // B
        assert_eq!(snes_bit_for(KeyCode::KeyA), Some(1 << 1)); // Y
        assert_eq!(snes_bit_for(KeyCode::ShiftRight), Some(1 << 2)); // Select
        assert_eq!(snes_bit_for(KeyCode::Enter), Some(1 << 3)); // Start
        assert_eq!(snes_bit_for(KeyCode::ArrowUp), Some(1 << 4));
        assert_eq!(snes_bit_for(KeyCode::ArrowDown), Some(1 << 5));
        assert_eq!(snes_bit_for(KeyCode::ArrowLeft), Some(1 << 6));
        assert_eq!(snes_bit_for(KeyCode::ArrowRight), Some(1 << 7));
        assert_eq!(snes_bit_for(KeyCode::KeyX), Some(1 << 8)); // A
        assert_eq!(snes_bit_for(KeyCode::KeyS), Some(1 << 9)); // X
        assert_eq!(snes_bit_for(KeyCode::KeyQ), Some(1 << 10)); // L
        assert_eq!(snes_bit_for(KeyCode::KeyW), Some(1 << 11)); // R
    }

    #[test]
    fn descent_pack12_wire_layout() {
        let input = DescentArenaInput {
            slot: 1,
            buttons: descent_btn::PRIMARY_FIRE as u32,
            pitch: -8000,
            yaw: 300,
            roll: -1,
            throttle: 90,
            sideways: -80,
            vertical: 60,
            weapon_select: 10,
        };
        let packed = input.pack12();
        assert_eq!(
            packed,
            [
                (-8000i16).to_le_bytes()[0],
                (-8000i16).to_le_bytes()[1],
                300i16.to_le_bytes()[0],
                300i16.to_le_bytes()[1],
                0xFF,
                0xFF,
                90,
                (-80i8) as u8,
                60,
                1,
                10,
                0
            ]
        );
        // Slot stride in the arena is 16 bytes.
        let mut mem = vec![0u8; crate::cartridge::INPUT_ARENA_PTR + 64];
        assert!(write_descent_arena(&mut mem, 1, &packed));
        let at = crate::cartridge::INPUT_ARENA_PTR + 16;
        assert_eq!(&mem[at..at + 12], &packed[..]);
        // Out-of-band movement clamps to -127..=127.
        let wild = DescentArenaInput {
            throttle: 5000,
            sideways: -5000,
            ..Default::default()
        };
        let p = wild.pack12();
        assert_eq!((p[6] as i8, p[7] as i8), (127, -127));
    }

    #[test]
    fn clay_arena_wire_layout() {
        let mut mem = vec![0u8; crate::cartridge::INPUT_ARENA_PTR + 64];
        assert!(write_clay_arena(
            &mut mem,
            clay_btn::LP | clay_btn::RIGHT,
            0,
            CLAY_MODE_ATTRACT,
            CLAY_DEFAULT_SEED,
            0
        ));
        let at = crate::cartridge::INPUT_ARENA_PTR;
        let word = |i: usize| u32::from_le_bytes(mem[at + i * 4..at + i * 4 + 4].try_into().unwrap());
        assert_eq!(word(0), 0x4346_494E);
        assert_eq!(word(1), clay_btn::LP | clay_btn::RIGHT);
        assert_eq!(word(3), 3);
        assert_eq!(word(4), CLAY_DEFAULT_SEED);
    }

    #[test]
    fn live_input_tracks_snes_and_descent() {
        let mut live = LiveInput::new();
        let evs = live.on_key(KeyCode::ArrowRight, true);
        assert!(evs.contains(&InputEvent::PadState {
            p1: snes_bit::RIGHT,
            p2: 0
        }));
        let evs = live.on_key(KeyCode::KeyZ, true);
        assert!(evs.contains(&InputEvent::PadState {
            p1: snes_bit::RIGHT | snes_bit::B,
            p2: 0
        }));
        let evs = live.on_key(KeyCode::ArrowRight, false);
        assert!(evs.contains(&InputEvent::PadState {
            p1: snes_bit::B,
            p2: 0
        }));
        let evs = live.on_key(KeyCode::ArrowUp, true);
        assert!(evs.iter().any(|e| matches!(
            e,
            InputEvent::DescentArena(d) if d.pitch == -12000
        )));
    }

    #[test]
    fn descent_axes_saturate_without_i16_overflow() {
        // Full-deflection gamepad + same-direction keyboard:
        // in debug builds the old i16 addition would panic.
        let mut live = LiveInput::new();
        live.apply_gamepad(&GamepadState {
            p1: 0,
            p2: 0,
            yaw: i16::MAX,
            pitch: i16::MAX,
        });
        live.on_key(KeyCode::ArrowDown, true);
        assert_eq!(live.descent().pitch, i16::MAX);
        live.on_key(KeyCode::ArrowRight, true);
        assert_eq!(live.descent().yaw, i16::MAX);
        // Negative edge.
        let mut live = LiveInput::new();
        live.apply_gamepad(&GamepadState {
            p1: 0,
            p2: 0,
            yaw: i16::MIN,
            pitch: i16::MIN,
        });
        live.on_key(KeyCode::ArrowUp, true);
        assert_eq!(live.descent().pitch, i16::MIN);
        live.on_key(KeyCode::ArrowLeft, true);
        assert_eq!(live.descent().yaw, i16::MIN);
        assert_eq!(clamp_i16(i16::MAX as i32 + 12000), i16::MAX);
        assert_eq!(clamp_i16(i16::MIN as i32 - 12000), i16::MIN);
    }

    #[test]
    fn release_all_keys_clears_held_state() {
        let mut live = LiveInput::new();
        live.on_key(KeyCode::ArrowRight, true);
        live.on_key(KeyCode::KeyZ, true);
        let evs = live.release_all_keys();
        assert!(evs.contains(&InputEvent::KeyUp(0xae)), "{evs:?}");
        assert!(evs.contains(&InputEvent::KeyUp(b'z' as i64)), "{evs:?}");
        assert!(evs.contains(&InputEvent::PadState { p1: 0, p2: 0 }), "{evs:?}");
        assert_eq!(live.pad(), (0, 0));
        assert_eq!(live.descent(), DescentArenaInput::default());
        // Releasing again is a no-op.
        assert!(live.release_all_keys().is_empty());
    }

    #[test]
    fn replay_log_buckets_by_completed_tics() {
        let mut log = ReplayLog::new();
        log.record(0, InputEvent::KeyDown(13));
        log.record(0, InputEvent::PadState { p1: 1, p2: 0 });
        log.record(2, InputEvent::KeyUp(13));
        assert_eq!(log.events_at(0).len(), 2);
        assert!(log.events_at(1).is_empty());
        assert_eq!(log.events_at(2), &[InputEvent::KeyUp(13)]);
        assert_eq!(log.tic_len(), 3);
        assert_eq!(log.total_events(), 3);
    }
}
