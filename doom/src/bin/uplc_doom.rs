//! `uplc-doom` — friendly zero-config unzip-and-run DOOM binary.
//!
//! Running `./uplc-doom` with no arguments finds `doom_guest.flat`
//! and a WAD (`DOOM1.WAD` / `doom.wad` drop-ins win over the bundled
//! `freedoom1.wad`) next to the executable or in the current
//! directory, then opens a resizable nearest-neighbor window at a
//! locked 35 Hz (or uncapped with `--uncapped`).
//!
//! The window backend is `minifb`, which links only OS system
//! frameworks/libraries (Cocoa/AppKit, Win32, libX11) — never
//! Homebrew/Nix/SDL2 dylibs — so the release zips run anywhere.
//!
//! `--demo1`/`--benchmark` run the headless 2,000-tic DEMO1 parity
//! check (no window is opened) and exit non-zero on any mismatch.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use doom_host::doom_key;
use doom_host::{
    FLAT_NAMES, Host, REF_FB_SHA256, REF_GAMETIC, REF_TICS, WAD_NAMES, find_asset,
};
use minifb::{Key, KeyRepeat, Window, WindowOptions};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const FB_W: usize = 320;
const FB_H: usize = 200;
const TIC_HZ: f64 = 35.0;

const USAGE: &str = "\
uplc-doom — UPLC DOOM (PureDOOM guest on uplcrane JIT), zero-config runner

Usage:
  uplc-doom [OPTIONS]

With no options, searches next to the executable and in the current
directory (./, ./build/, ./assets/) for doom_guest.flat and a WAD
(DOOM1.WAD / doom.wad you drop in yourself wins over freedoom1.wad),
then opens a window. Double-clicking the binary works too.

Options:
  --demo1, --benchmark   Headless 2,000-tic DEMO1 parity check
                         (verifies framebuffer SHA-256 + gametic),
                         prints FPS, exits 0 on PASS / 1 on FAIL.
  --uncapped             Run the window uncapped (flex the JIT FPS)
                         instead of locked 35 Hz.
  --wad <PATH>           WAD file (default: auto-discovered).
  --flat <PATH>          Guest .flat file (default: auto-discovered).
  --scale <N>            Window integer scale, default 3 (960x600).
  -h, --help             Show this help.
  -V, --version          Show version.

Controls: Arrow keys move/turn, Ctrl = fire, Shift = run,
Space/Enter = use/confirm, Esc = menu, Tab = automap.
Close the window (or press Ctrl+Q in it) to quit.";

struct Args {
    demo1: bool,
    uncapped: bool,
    wad: Option<PathBuf>,
    flat: Option<PathBuf>,
    scale: usize,
}

enum Parsed {
    Run(Args),
    /// Print to stdout, exit 0.
    Info(String),
}

fn parse_args() -> Result<Parsed, String> {
    let mut a = Args { demo1: false, uncapped: false, wad: None, flat: None, scale: 3 };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "-h" | "--help" => return Ok(Parsed::Info(USAGE.to_string())),
            "-V" | "--version" => return Ok(Parsed::Info(format!("uplc-doom {VERSION}"))),
            "--demo1" | "--benchmark" => a.demo1 = true,
            "--uncapped" => a.uncapped = true,
            "--wad" | "--flat" | "--scale" => {
                let v = it.next().ok_or_else(|| format!("{flag} requires a value"))?;
                match flag.as_str() {
                    "--wad" => a.wad = Some(PathBuf::from(v)),
                    "--flat" => a.flat = Some(PathBuf::from(v)),
                    _ => {
                        a.scale = v.parse::<usize>().map_err(|_| format!("invalid --scale '{v}' (expected a positive integer)"))?;
                        if a.scale == 0 {
                            return Err("--scale must be >= 1".to_string());
                        }
                    }
                }
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }
    Ok(Parsed::Run(a))
}

fn resolve_assets(args: &Args) -> Result<(PathBuf, PathBuf), String> {
    let flat = find_asset(args.flat.as_deref(), FLAT_NAMES).ok_or_else(|| {
        "could not find doom_guest.flat next to the executable or in \
         ./, ./build/, ./assets/ (pass --flat <PATH>)"
            .to_string()
    })?;
    let wad = find_asset(args.wad.as_deref(), WAD_NAMES).ok_or_else(|| {
        "could not find a WAD (DOOM1.WAD / doom.wad / freedoom1.wad) next to \
         the executable or in ./, ./build/, ./assets/ (pass --wad <PATH>)"
            .to_string()
    })?;
    Ok((flat, wad))
}

fn main() {
    match parse_args() {
        Ok(Parsed::Info(text)) => println!("{text}"),
        Ok(Parsed::Run(args)) => {
            let code = match run(&args) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("uplc-doom: error: {e}");
                    1
                }
            };
            std::process::exit(code);
        }
        Err(e) => {
            eprintln!("uplc-doom: error: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    }
}

fn run(args: &Args) -> Result<(), String> {
    let (flat, wad) = resolve_assets(args)?;
    if args.demo1 {
        return run_demo1(&flat, &wad);
    }
    run_window(args, &flat, &wad)
}

/// Headless 2,000-tic DEMO1 parity check (mirrors `doom-host --verify-ref`).
fn run_demo1(flat: &PathBuf, wad: &PathBuf) -> Result<(), String> {
    eprintln!("uplc-doom: flat={} wad={}", flat.display(), wad.display());
    let mut host = Host::new(flat, wad)?;
    let t0 = Instant::now();
    host.run_to(REF_TICS)?;
    let elapsed = t0.elapsed().as_secs_f64();
    let (_ptr, gametic, sha, _blake) = host.framebuffer_digest()?;
    let fps = REF_TICS as f64 / elapsed.max(1e-9);
    println!("uplc-doom {VERSION} — DEMO1 parity check ({REF_TICS} tics)");
    println!("startup: {:.1} ms, guest init: {:.1} ms", host.startup_ms, host.init_ms);
    println!("{REF_TICS} tics in {elapsed:.2} s ({fps:.2} FPS sustained, uplcrane JIT)");
    println!("final gametic: {gametic} (ref {REF_GAMETIC})");
    println!("framebuffer SHA-256: {sha}");
    let gametic_ok = gametic == REF_GAMETIC;
    let sha_ok = sha == REF_FB_SHA256;
    println!("gametic: {}", if gametic_ok { "PASS" } else { "FAIL" });
    println!("SHA-256: {} (bit-identical to native clang -O2 oracle)", if sha_ok { "PASS" } else { "FAIL" });
    if gametic_ok && sha_ok {
        println!("DEMO1: PASS");
        Ok(())
    } else {
        println!("DEMO1: FAIL");
        Err("DEMO1 parity mismatch vs native doom_ref".to_string())
    }
}

/// Map a minifb `Key` to its PureDOOM `doom_key_t` value.
/// `None` for keys Doom does not use.
fn map_key(k: Key) -> Option<i64> {
    use doom_key::*;
    Some(match k {
        Key::A => b'a' as i64,
        Key::B => b'b' as i64,
        Key::C => b'c' as i64,
        Key::D => b'd' as i64,
        Key::E => b'e' as i64,
        Key::F => b'f' as i64,
        Key::G => b'g' as i64,
        Key::H => b'h' as i64,
        Key::I => b'i' as i64,
        Key::J => b'j' as i64,
        Key::K => b'k' as i64,
        Key::L => b'l' as i64,
        Key::M => b'm' as i64,
        Key::N => b'n' as i64,
        Key::O => b'o' as i64,
        Key::P => b'p' as i64,
        Key::Q => b'q' as i64,
        Key::R => b'r' as i64,
        Key::S => b's' as i64,
        Key::T => b't' as i64,
        Key::U => b'u' as i64,
        Key::V => b'v' as i64,
        Key::W => b'w' as i64,
        Key::X => b'x' as i64,
        Key::Y => b'y' as i64,
        Key::Z => b'z' as i64,
        Key::Key0 => b'0' as i64,
        Key::Key1 => b'1' as i64,
        Key::Key2 => b'2' as i64,
        Key::Key3 => b'3' as i64,
        Key::Key4 => b'4' as i64,
        Key::Key5 => b'5' as i64,
        Key::Key6 => b'6' as i64,
        Key::Key7 => b'7' as i64,
        Key::Key8 => b'8' as i64,
        Key::Key9 => b'9' as i64,
        Key::Up => UP_ARROW,
        Key::Down => DOWN_ARROW,
        Key::Left => LEFT_ARROW,
        Key::Right => RIGHT_ARROW,
        Key::Enter | Key::NumPadEnter => ENTER,
        Key::Escape => ESCAPE,
        Key::Tab => TAB,
        Key::Space => SPACE,
        Key::Backspace => BACKSPACE,
        Key::LeftShift | Key::RightShift => SHIFT,
        Key::LeftCtrl | Key::RightCtrl => CTRL,
        Key::LeftAlt | Key::RightAlt => ALT,
        Key::F1 => f_key(1),
        Key::F2 => f_key(2),
        Key::F3 => f_key(3),
        Key::F4 => f_key(4),
        Key::F5 => f_key(5),
        Key::F6 => f_key(6),
        Key::F7 => f_key(7),
        Key::F8 => f_key(8),
        Key::F9 => f_key(9),
        Key::F10 => f_key(10),
        Key::F11 => f_key(11),
        Key::F12 => f_key(12),
        Key::Comma => b',' as i64,
        Key::Period | Key::NumPadDot => b'.' as i64,
        Key::Minus | Key::NumPadMinus => b'-' as i64,
        Key::Equal => b'=' as i64,
        Key::Semicolon => b';' as i64,
        Key::Apostrophe => b'\'' as i64,
        Key::Slash | Key::NumPadSlash => b'/' as i64,
        Key::LeftBracket => b'[' as i64,
        Key::RightBracket => b']' as i64,
        Key::NumPadAsterisk => b'*' as i64,
        Key::Pause => PAUSE,
        _ => return None,
    })
}

/// Scale the 320x200 RGBA framebuffer into packed `0x00RRGGBB`
/// pixels at integer `scale` with nearest-neighbor sampling
/// (crisp pixels, no smoothing).
fn scale_framebuffer(rgba: &[u8], scale: usize, out: &mut [u32]) {
    let (w, h) = (FB_W * scale, FB_H * scale);
    debug_assert_eq!(out.len(), w * h);
    debug_assert!(rgba.len() >= FB_W * FB_H * 4);
    for dy in 0..h {
        let sy = dy / scale;
        let src_row = sy * FB_W * 4;
        let dst_row = dy * w;
        for dx in 0..w {
            let sx = dx / scale;
            let i = src_row + sx * 4;
            out[dst_row + dx] =
                ((rgba[i] as u32) << 16) | ((rgba[i + 1] as u32) << 8) | rgba[i + 2] as u32;
        }
    }
}

fn run_window(args: &Args, flat: &PathBuf, wad: &PathBuf) -> Result<(), String> {
    eprintln!("uplc-doom: flat={} wad={}", flat.display(), wad.display());
    let mut host = Host::new(flat, wad)?;
    if !host.has_keyboard() {
        eprintln!(
            "uplc-doom: warning: this doom_guest.flat has no keyboard export; \
             running the attract demo only (rebuild the guest for keyboard play)"
        );
    }
    let (w, h) = (FB_W * args.scale, FB_H * args.scale);
    let title = format!("UPLC DOOM (uplcrane JIT) — {:.0} Hz | … FPS | tic 0", TIC_HZ);
    let mut window = Window::new(
        &title,
        w,
        h,
        WindowOptions {
            resize: true,
            scale: minifb::Scale::X1,
            ..WindowOptions::default()
        },
    )
    .map_err(|e| format!("could not open window: {e}"))?;
    window.set_target_fps(0); // pacing is ours (35 Hz lock / uncapped)

    let mut pixels = vec![0u32; w * h];
    let period = Duration::from_secs_f64(1.0 / TIC_HZ);
    let mut next_tic = Instant::now() + period;
    let mut fps_window_start = Instant::now();
    let mut fps_tics: u64 = 0;
    let mut title_at = Instant::now();

    while window.is_open() {
        // Pump events + present the previous frame, then read edges.
        if window.update_with_buffer(&pixels, w, h).is_err() {
            break;
        }
        // Ctrl+Q quits (Esc stays Doom's menu key). Level-triggered
        // on purpose: the edge-triggered is_key_pressed(Q) raced
        // against the uncapped loop and could miss the chord.
        if (window.is_key_down(Key::LeftCtrl) || window.is_key_down(Key::RightCtrl))
            && window.is_key_down(Key::Q)
        {
            break;
        }
        for k in window.get_keys_pressed(KeyRepeat::No) {
            if let Some(code) = map_key(k) {
                host.key_down(code)?;
            }
        }
        for k in window.get_keys_released() {
            if let Some(code) = map_key(k) {
                host.key_up(code)?;
            }
        }

        let mut ticked = false;
        if args.uncapped {
            host.tick((host.tic_count + 1) as i64)?;
            ticked = true;
        } else {
            let now = Instant::now();
            if now >= next_tic {
                // One tic per 35 Hz slot; drop backlog rather than
                // spiraling if a frame overran.
                host.tick((host.tic_count + 1) as i64)?;
                ticked = true;
                next_tic += period;
                if next_tic <= now {
                    next_tic = now + period;
                }
            }
        }
        if ticked {
            fps_tics += 1;
            let (fb_ptr, _gametic) = host.fb_info()?;
            if let Some(rgba) = host.framebuffer_at(fb_ptr) {
                scale_framebuffer(&rgba, args.scale, &mut pixels);
            }
        }

        let now = Instant::now();
        if now >= title_at {
            let secs = now.duration_since(fps_window_start).as_secs_f64();
            let fps = if secs > 0.0 { fps_tics as f64 / secs } else { 0.0 };
            let mode = if args.uncapped { "uncapped" } else { "35 Hz" };
            window.set_title(&format!(
                "UPLC DOOM (uplcrane JIT) — {mode} | {fps:.0} FPS | tic {}",
                host.tic_count
            ));
            fps_window_start = now;
            fps_tics = 0;
            title_at = now + Duration::from_millis(500);
        }
        if !args.uncapped && !ticked {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_mapping_matches_puredoom_values() {
        assert_eq!(map_key(Key::Up), Some(doom_key::UP_ARROW));
        assert_eq!(map_key(Key::Down), Some(doom_key::DOWN_ARROW));
        assert_eq!(map_key(Key::Left), Some(doom_key::LEFT_ARROW));
        assert_eq!(map_key(Key::Right), Some(doom_key::RIGHT_ARROW));
        assert_eq!(map_key(Key::Escape), Some(27));
        assert_eq!(map_key(Key::Enter), Some(13));
        assert_eq!(map_key(Key::Space), Some(32));
        assert_eq!(map_key(Key::A), Some(b'a' as i64));
        assert_eq!(map_key(Key::Key5), Some(b'5' as i64));
        assert_eq!(map_key(Key::LeftCtrl), Some(doom_key::CTRL));
        assert_eq!(map_key(Key::RightShift), Some(doom_key::SHIFT));
        assert_eq!(map_key(Key::LeftAlt), Some(doom_key::ALT));
        assert_eq!(map_key(Key::F5), Some(doom_key::f_key(5)));
        assert_eq!(map_key(Key::F12), Some(doom_key::f_key(12)));
        assert_eq!(map_key(Key::Unknown), None);
    }

    #[test]
    fn scaling_is_nearest_neighbor() {
        // 2x scale of a 320x200 frame: dst(2,2) == src(1,1), dst(3,0) == src(1,0).
        let mut rgba = vec![0u8; FB_W * FB_H * 4];
        let put = |rgba: &mut [u8], x: usize, y: usize, r: u8| {
            let i = (y * FB_W + x) * 4;
            rgba[i] = r;
        };
        put(&mut rgba, 1, 0, 0x11);
        put(&mut rgba, 1, 1, 0x22);
        let mut out = vec![0u32; (FB_W * 2) * (FB_H * 2)];
        scale_framebuffer(&rgba, 2, &mut out);
        assert_eq!(out[0], 0, "dst(0,0) = src(0,0) = black");
        assert_eq!(out[2] >> 16, 0x11, "dst(2,0) = src(1,0)");
        assert_eq!(out[3] >> 16, 0x11, "dst(3,0) = src(1,0) (replicated)");
        assert_eq!(out[2 * FB_W * 2 + 2] >> 16, 0x22, "dst(2,2) = src(1,1)");
    }
}
