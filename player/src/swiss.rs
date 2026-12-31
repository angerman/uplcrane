//! Pure `03 · COBALT SWISS` geometry (`swiss_grid`) and the
//! auto-hiding bottom-bar state machine (`bar_visible`).
//!
//! Both are pure functions of their inputs so the web build
//! can share them verbatim: no egui, no winit, no clock reads
//! inside — callers pass `now_ms`.

/// 12-column Swiss grid laid out over `rect`.
///
/// `rect`: `(x, y, w, h)` in points. `ppp`: physical pixels
/// per point (for 1 px rule snapping).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SwissGrid {
    /// Outer margin actually used: `clamp(24, 3.33% w, 48)`.
    pub margin: f32,
    /// Fixed 24 pt gutter.
    pub gutter: f32,
    /// Bleed = gutter / 2.
    pub bleed: f32,
    /// Width of one column (all 12 equal).
    pub col: f32,
    /// Left edges of the 12 columns, in points.
    pub col_x: [f32; 12],
    /// Right edge of the content area (`x + w - margin`).
    pub right: f32,
    /// 1 logical px rule snapped to physical pixels.
    pub rule_px: f32,
}

impl SwissGrid {
    /// Left edge of column `i` (0-based, clamped to 0..=12).
    /// `col_left(12)` is the content right edge.
    pub fn col_left(&self, i: usize) -> f32 {
        let i = i.min(12);
        if i == 12 {
            return self.right;
        }
        self.col_x[i]
    }

    /// Span of columns `start..end` (exclusive end, clamped):
    /// `(x, width)` in points. The width covers the columns plus
    /// the gutters *between* them (no trailing gutter), so
    /// neighbouring spans tile exactly.
    pub fn span(&self, start: usize, end: usize) -> (f32, f32) {
        let s = start.min(12);
        let e = end.min(12).max(s);
        if e <= s || s >= 12 {
            return (self.col_left(s), 0.0);
        }
        let e = e.min(12);
        (self.col_left(s), self.col_left(e - 1) + self.col - self.col_left(s))
    }
}

/// Pure 12-column Swiss grid.
///
/// - 12 columns, 24 pt gutter
/// - outer margin `clamp(24, 3.33% w, 48)`
/// - 12 pt bleed (`gutter / 2`)
/// - 1 logical px white rule snapped to physical pixels
pub fn swiss_grid(x: f32, y: f32, w: f32, h: f32, ppp: f32) -> SwissGrid {
    let _ = (y, h);
    let margin = (w * 0.0333).clamp(24.0, 48.0);
    let gutter = 24.0;
    let bleed = gutter / 2.0;
    let content = (w - 2.0 * margin).max(0.0);
    let col = if content > 0.0 {
        (content - 11.0 * gutter) / 12.0
    } else {
        0.0
    };
    let mut col_x = [0.0f32; 12];
    for (i, slot) in col_x.iter_mut().enumerate() {
        *slot = x + margin + i as f32 * (col + gutter);
    }
    let rule_px = 1.0 / ppp.max(1.0);
    SwissGrid {
        margin,
        gutter,
        bleed,
        col,
        col_x,
        right: x + w - margin,
        rule_px,
    }
}

/// What the bottom bar is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarState {
    Hidden,
    Shown,
}

/// Inputs to the bar state machine. All time in ms, all
/// positions in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarInput {
    /// App state.
    pub paused: bool,
    /// Game is playing (running phase with a frame).
    pub playing: bool,
    /// Pointer inside the framebuffer rect.
    pub pointer_in_frame: bool,
    /// Pointer inside the bar zone (bar + 24 pt above it).
    pub pointer_in_bar_zone: bool,
    /// Pointer inside the bottom 8 pt dwell strip.
    pub pointer_in_bottom_strip: bool,
    /// Esc held continuously (ms). `>= 1000` releases the
    /// pointer lock and reveals the bar.
    pub esc_held_ms: u64,
    /// Bottom-strip dwell time (ms).
    pub bottom_dwell_ms: u64,
    /// Ms since the pointer left the bar zone.
    pub since_bar_leave_ms: u64,
    /// Focus inside the bar (keyboard Tab reached it).
    pub focus_in_bar: bool,
    /// Pointer currently over the bar itself.
    pub pointer_over_bar: bool,
}

impl Default for BarInput {
    fn default() -> Self {
        Self {
            paused: false,
            playing: false,
            pointer_in_frame: false,
            pointer_in_bar_zone: false,
            pointer_in_bottom_strip: false,
            esc_held_ms: 0,
            bottom_dwell_ms: 0,
            since_bar_leave_ms: u64::MAX,
            focus_in_bar: false,
            pointer_over_bar: false,
        }
    }
}

/// Pure bar state machine (`§3.1` of the refined spec).
///
/// Shown when: paused, pointer left the framebuffer rect,
/// bottom-8 px dwell ≥ 250 ms, or Esc held ≥ 1 s. Normal mouse
/// motion inside the game never reveals it — merely entering
/// the bar zone does not reveal either; it only *keeps* a
/// shown bar. Hides 2 s after the pointer leaves the bar zone
/// (never while paused, while the pointer is over it, or
/// while focus is inside it).
pub fn bar_visible(current: BarState, input: &BarInput) -> BarState {
    if input.paused {
        return BarState::Shown;
    }
    if input.focus_in_bar || input.pointer_over_bar {
        return BarState::Shown;
    }
    let trigger = if input.playing {
        !input.pointer_in_frame
            || (input.pointer_in_bottom_strip && input.bottom_dwell_ms >= 250)
            || input.esc_held_ms >= 1000
    } else {
        input.esc_held_ms >= 1000
    };
    if trigger {
        return BarState::Shown;
    }
    match current {
        BarState::Shown => {
            if input.pointer_in_bar_zone {
                return BarState::Shown;
            }
            if input.since_bar_leave_ms < 2000 {
                return BarState::Shown;
            }
            BarState::Hidden
        }
        BarState::Hidden => BarState::Hidden,
    }
}

/// Display surround preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Surround {
    /// Cobalt → black 1.5 s after first frame (600 ms ease).
    #[default]
    DarkRoom,
    /// Cobalt surround always.
    Cobalt,
}

/// Window title for each player state.
pub fn window_title(state: &WindowState) -> String {
    match state {
        WindowState::Idle => "uplcrane player".to_string(),
        WindowState::Loading { file } => format!("Loading {file} — uplcrane player"),
        WindowState::Playing { title, hz } => format!("{title} · {hz} Hz — uplcrane player"),
        WindowState::Paused { title, tic } => {
            format!("{title} · Paused · tic {tic} — uplcrane player")
        }
        WindowState::Recording { title } => format!("● {title} — uplcrane player"),
    }
}

/// Player states that drive the window title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowState {
    Idle,
    Loading { file: String },
    Playing { title: String, hz: u32 },
    Paused { title: String, tic: u64 },
    Recording { title: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn grid_720x480_margins_and_columns() {
        // m = clamp(24, 3.33% of 720 = 23.976, 48) = 24.
        let g = swiss_grid(0.0, 0.0, 720.0, 480.0, 2.0);
        assert!(approx(g.margin, 24.0), "margin {}", g.margin);
        assert!(approx(g.gutter, 24.0));
        assert!(approx(g.bleed, 12.0));
        let content = 720.0 - 48.0;
        assert!(approx(g.col, (content - 11.0 * 24.0) / 12.0), "col {}", g.col);
        assert!(approx(g.col_x[0], 24.0));
        assert!(approx(g.col_left(12), 720.0 - 24.0));
        assert!(approx(g.rule_px, 0.5));
        // Columns tile the content width exactly.
        let tiled = 12.0 * g.col + 11.0 * g.gutter;
        assert!(approx(tiled, content), "tiled {tiled} vs {content}");
    }

    #[test]
    fn grid_1440x900_spec_values() {
        // m = 3.33% of 1440 = 47.95 → 47.952 (under the 48 cap).
        let g = swiss_grid(0.0, 0.0, 1440.0, 900.0, 2.0);
        assert!(approx(g.margin, 1440.0 * 0.0333), "margin {}", g.margin);
        assert!(g.margin <= 48.0 && g.margin >= 24.0);
        let content = 1440.0 - 2.0 * g.margin;
        let tiled = 12.0 * g.col + 11.0 * g.gutter;
        assert!(approx(tiled, content), "tiled {tiled} vs {content}");
        // c9 starts at the same x the lockup/cell/bar labels rhyme on.
        let (x9, _) = g.span(8, 12);
        assert!(approx(x9, g.col_left(8)));
        // c1–c2 eject cell.
        let (xe, we) = g.span(0, 2);
        assert!(approx(xe, g.col_left(0)));
        assert!(approx(we, 2.0 * g.col + g.gutter));
    }

    #[test]
    fn grid_2560x1440_margin_caps_at_48() {
        let g = swiss_grid(0.0, 0.0, 2560.0, 1440.0, 2.0);
        assert!(approx(g.margin, 48.0), "margin {}", g.margin);
        assert!(approx(g.rule_px, 0.5));
        let content = 2560.0 - 96.0;
        let tiled = 12.0 * g.col + 11.0 * g.gutter;
        assert!(approx(tiled, content));
    }

    #[test]
    fn grid_rule_snaps_to_physical_pixels() {
        assert!(approx(swiss_grid(0.0, 0.0, 800.0, 600.0, 1.0).rule_px, 1.0));
        assert!(approx(swiss_grid(0.0, 0.0, 800.0, 600.0, 2.0).rule_px, 0.5));
        assert!(approx(swiss_grid(0.0, 0.0, 800.0, 600.0, 3.0).rule_px, 1.0 / 3.0));
    }

    #[test]
    fn paused_pins_the_bar() {
        let input = BarInput {
            paused: true,
            playing: false,
            ..BarInput::default()
        };
        assert_eq!(bar_visible(BarState::Hidden, &input), BarState::Shown);
        assert_eq!(bar_visible(BarState::Shown, &input), BarState::Shown);
    }

    #[test]
    fn pointer_leaving_frame_reveals_immediately() {
        let input = BarInput {
            paused: false,
            playing: true,
            pointer_in_frame: false,
            ..BarInput::default()
        };
        assert_eq!(bar_visible(BarState::Hidden, &input), BarState::Shown);
    }

    #[test]
    fn normal_motion_inside_game_never_reveals() {
        let input = BarInput {
            paused: false,
            playing: true,
            pointer_in_frame: true,
            since_bar_leave_ms: 5000,
            ..BarInput::default()
        };
        assert_eq!(bar_visible(BarState::Hidden, &input), BarState::Hidden);
        assert_eq!(bar_visible(BarState::Shown, &input), BarState::Hidden);
    }

    #[test]
    fn bottom_dwell_250ms_reveals() {
        let build = |dwell| BarInput {
            paused: false,
            playing: true,
            pointer_in_frame: true,
            pointer_in_bottom_strip: true,
            bottom_dwell_ms: dwell,
            since_bar_leave_ms: u64::MAX,
            ..BarInput::default()
        };
        // Below the 250 ms dwell the bar stays hidden: entering
        // the strip alone is not intent.
        assert_eq!(bar_visible(BarState::Hidden, &build(249)), BarState::Hidden);
        assert_eq!(bar_visible(BarState::Hidden, &build(250)), BarState::Shown);
        // Merely sitting in the bar zone never reveals on its own.
        let zone_only = BarInput {
            paused: false,
            playing: true,
            pointer_in_frame: true,
            pointer_in_bar_zone: true,
            since_bar_leave_ms: u64::MAX,
            ..BarInput::default()
        };
        assert_eq!(bar_visible(BarState::Hidden, &zone_only), BarState::Hidden);
        // But the zone keeps a shown bar up.
        assert_eq!(bar_visible(BarState::Shown, &zone_only), BarState::Shown);
    }

    #[test]
    fn esc_hold_1s_reveals() {
        let input = BarInput {
            paused: false,
            playing: true,
            pointer_in_frame: true,
            esc_held_ms: 1000,
            ..BarInput::default()
        };
        assert_eq!(bar_visible(BarState::Hidden, &input), BarState::Shown);
        let short = BarInput {
            esc_held_ms: 999,
            ..input
        };
        assert_eq!(bar_visible(BarState::Hidden, &short), BarState::Hidden);
    }

    #[test]
    fn bar_hides_2s_after_leaving_zone() {
        // Not playing and not paused: the leave-frame trigger is
        // inert, so the hide path is driven by the grace timer.
        let mk2 = |since| BarInput {
            paused: false,
            playing: false,
            pointer_in_frame: false,
            pointer_in_bar_zone: false,
            pointer_in_bottom_strip: false,
            since_bar_leave_ms: since,
            ..BarInput::default()
        };
        assert_eq!(bar_visible(BarState::Shown, &mk2(1999)), BarState::Shown);
        // At exactly 2000 ms the bar drops.
        assert_eq!(bar_visible(BarState::Shown, &mk2(2000)), BarState::Hidden);
        // Never hides while focus is inside.
        let mut focus = mk2(10_000);
        focus.focus_in_bar = true;
        assert_eq!(bar_visible(BarState::Shown, &focus), BarState::Shown);
        // Never hides while the pointer is over the bar.
        let mut over = mk2(10_000);
        over.pointer_over_bar = true;
        assert_eq!(bar_visible(BarState::Shown, &over), BarState::Shown);
    }

    #[test]
    fn window_titles_follow_state() {
        assert_eq!(window_title(&WindowState::Idle), "uplcrane player");
        assert_eq!(
            window_title(&WindowState::Loading {
                file: "doom.zflat".into()
            }),
            "Loading doom.zflat — uplcrane player"
        );
        assert_eq!(
            window_title(&WindowState::Playing {
                title: "DOOM".into(),
                hz: 35
            }),
            "DOOM · 35 Hz — uplcrane player"
        );
        assert_eq!(
            window_title(&WindowState::Paused {
                title: "DOOM".into(),
                tic: 12
            }),
            "DOOM · Paused · tic 12 — uplcrane player"
        );
        assert_eq!(
            window_title(&WindowState::Recording {
                title: "DOOM".into()
            }),
            "● DOOM — uplcrane player"
        );
    }
}
