//! `doom-host` — runs the `wasm2uplc`-lowered PureDOOM guest
//! (`Constr 0 [init_fn, tick_fn, fb_info_fn, key_down?, key_up?,
//! sound_ptr?, init_net?, net_tick?]`) on uplcrane's
//! `LazyCompiledProgram` with a 64 MiB linear memory.
//!
//! The WAD is copied into linear memory at [`WAD_PTR`] before
//! `init_fn` runs; after init the host saves an arena watermark and
//! resets to it after every tic, so per-tic UPLC allocations are
//! rewound while guest linear memory persists.

pub mod hydra_head;
pub mod match2p;
pub mod offchain;
pub mod sdl_window;

use std::path::Path;
use std::time::Instant;

use sha2::{Digest, Sha256};
use uplcrane::runtime::{ArenaWatermark, RuntimeCtx, VAL_UNIT, Val, encode_fixnum};
use uplcrane::{ExBudget, JitConfig, JitEngine, LazyCompiledProgram, OptLevel, lower_program};

pub const MEM_BYTES: usize = 64 * 1024 * 1024;
pub const WAD_PTR: usize = 16 * 1024 * 1024;
pub const FB_LEN: usize = 320 * 200 * 4;

/// Native `doom_ref` (clang -O2) oracle after 2,000 `DEMO1` tics.
pub const REF_TICS: u64 = 2000;
pub const REF_GAMETIC: i64 = 1958;
pub const REF_FB_SHA256: &str =
    "e1763d711afedc0d47f327a7dd7094eaf210f64d2355d4add5d688477004d82e";
pub const REF_FB_BLAKE2B256: &str =
    "8770d0ca863ad59b957211786fa6a3ac1f39f34dd641c6374d7d04d06d69184a";

/// PureDOOM `doom_key_t` values accepted by [`Host::key_down`] /
/// [`Host::key_up`] (mirrors `doom/third_party/PureDOOM.h`).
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
    /// `F1..=F12` -> `f_key(n)` (F11/F12 use the 0x57/0x58 row).
    pub const fn f_key(n: i64) -> i64 {
        match n {
            11 => 0x80 + 0x57,
            12 => 0x80 + 0x58,
            _ => 0x80 + 0x3b + (n - 1),
        }
    }
}

pub struct Host {
    lazy: LazyCompiledProgram,
    ctx: RuntimeCtx,
    tick_fn: Val,
    fb_info_fn: Val,
    /// Keyboard closures from the optional 5/6-field pack shape
    /// (`doom_guest_key_down`/`up`); `None` on legacy 3-field flats.
    key_down_fn: Option<Val>,
    key_up_fn: Option<Val>,
    sound_ptr_fn: Option<Val>,
    watermark: ArenaWatermark,
    pub startup_ms: f64,
    pub init_ms: f64,
    pub tic_count: u64,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_fixnum(v: Val) -> i64 {
    (v as i64) >> 1
}

/// Current resident set size in bytes (best effort per platform).
#[allow(deprecated)]
pub fn rss_bytes() -> u64 {
    #[cfg(target_os = "macos")]
    {
        unsafe {
            let mut info: libc::mach_task_basic_info = std::mem::zeroed();
            let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
            let rc = libc::task_info(
                libc::mach_task_self(),
                libc::MACH_TASK_BASIC_INFO,
                (&raw mut info as *mut i32).cast(),
                &mut count,
            );
            if rc == 0 {
                return info.resident_size as u64;
            }
        }
        0
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
            for line in s.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    let kb: u64 = rest
                        .split_whitespace()
                        .next()
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(0);
                    return kb * 1024;
                }
            }
        }
        0
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        0
    }
}

impl Host {
    /// Load `flat_path`, copy the WAD from `wad_path` at [`WAD_PTR`],
    /// run `init_fn`, and save the post-init arena watermark.
    pub fn new(flat_path: &Path, wad_path: &Path) -> Result<Self, String> {
        let t0 = Instant::now();
        let flat = std::fs::read(flat_path)
            .map_err(|e| format!("failed to read '{}': {e}", flat_path.display()))?;
        let decoded =
            uplcrane::decode_program(&flat).map_err(|e| format!("flat decode: {e:?}"))?;
        let ir = lower_program(&decoded).map_err(|e| format!("IR lowering: {e:?}"))?;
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
        // `new_ctx` seeds the constant table the Tier-2 code indexes;
        // grow linear memory to 64 MiB (zero-extended prefix) so the
        // full WAD fits at WAD_PTR.
        let mut ctx = lazy.new_ctx(ExBudget::unlimited());
        ctx.resize_linear_mem(MEM_BYTES);
        let root = lazy
            .execute_val_in_ctx(&mut ctx)
            .map_err(|e| format!("entry evaluation: {e:?}"))?;
        let (tag, fields) = {
            let (t, f) = ctx
                .raw_constr_fields(root)
                .map_err(|e| format!("root Constr 0: {e:?}"))?;
            (t, f.to_vec())
        };
        // Entry shape: [init, tick, fb_info] plus the optional
        // [key_down, key_up, sound_ptr, init_net, net_tick] slots
        // (0 = absent). Accept every prefix length in 3..=8 so
        // legacy flats keep loading.
        if tag != 0 || !(3..=8).contains(&fields.len()) {
            return Err(format!("root: expected Constr 0 [init,tick,fb_info,...], got tag {tag} / {} fields", fields.len()));
        }
        let (init_fn, tick_fn, fb_info_fn) = (fields[0], fields[1], fields[2]);
        let key_down_fn = match fields.get(3) {
            Some(&v) if v != 0 => Some(v),
            _ => None,
        };
        let key_up_fn = match fields.get(4) {
            Some(&v) if v != 0 => Some(v),
            _ => None,
        };
        let sound_ptr_fn = match fields.get(5) {
            Some(&v) if v != 0 => Some(v),
            _ => None,
        };
        // Lazy Tier-2 startup: decode + IR lower + lazy compile +
        // entry evaluation (pack construction), before guest init.
        let startup_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t_init = Instant::now();

        let wad = std::fs::read(wad_path)
            .map_err(|e| format!("failed to read '{}': {e}", wad_path.display()))?;
        if WAD_PTR + wad.len() > MEM_BYTES {
            return Err(format!(
                "WAD ({} bytes) at {WAD_PTR} exceeds {MEM_BYTES}-byte linear memory",
                wad.len()
            ));
        }
        ctx.linear_mem_mut()[WAD_PTR..WAD_PTR + wad.len()].copy_from_slice(&wad);
        let arg = ctx.alloc_constr(
            0,
            &[encode_fixnum(WAD_PTR as i64), encode_fixnum(wad.len() as i64)],
        );
        lazy.call_closure_in_ctx(init_fn, arg, &mut ctx)
            .map_err(|e| format!("init_fn: {e:?}"))?;
        let watermark = ctx.save_watermark();
        let init_ms = t_init.elapsed().as_secs_f64() * 1000.0;
        Ok(Self {
            lazy,
            ctx,
            tick_fn,
            fb_info_fn,
            key_down_fn,
            key_up_fn,
            sound_ptr_fn,
            watermark,
            startup_ms,
            init_ms,
            tic_count: 0,
        })
    }

    /// Whether the guest flat carries keyboard closures (5-field
    /// pack). Legacy 3-field flats run keyless (attract mode only).
    pub fn has_keyboard(&self) -> bool {
        self.key_down_fn.is_some()
    }

    /// Inject a PureDOOM key-down event (`doom_key_t` value, see
    /// [`doom_key`]). Returns `Ok(false)` (no-op) when the guest has
    /// no keyboard export, `Ok(true)` when the event was posted.
    pub fn key_down(&mut self, key: i64) -> Result<bool, String> {
        self.post_key(self.key_down_fn, key, "key_down")
    }

    /// Inject a PureDOOM key-up event; see [`Self::key_down`].
    pub fn key_up(&mut self, key: i64) -> Result<bool, String> {
        self.post_key(self.key_up_fn, key, "key_up")
    }

    fn post_key(&mut self, f: Option<Val>, key: i64, what: &str) -> Result<bool, String> {
        let Some(f) = f else { return Ok(false) };
        self.lazy
            .call_closure_in_ctx(f, encode_fixnum(key), &mut self.ctx)
            .map_err(|e| format!("{what}({key}): {e:?}"))?;
        self.ctx.reset_to_watermark(self.watermark);
        Ok(true)
    }

    pub fn tick(&mut self, tic_num: i64) -> Result<(), String> {
        self.lazy
            .call_closure_in_ctx(self.tick_fn, encode_fixnum(tic_num), &mut self.ctx)
            .map(|_| ())
            .map_err(|e| format!("tick_fn({tic_num}): {e:?}"))?;
        self.ctx.reset_to_watermark(self.watermark);
        self.tic_count += 1;
        Ok(())
    }

    /// Run tics `current+1 ..= upto` (absolute tic numbers, matching the
    /// native reference host loop) with a watermark reset after each.
    pub fn run_to(&mut self, upto: u64) -> Result<(), String> {
        while self.tic_count < upto {
            let n = (self.tic_count + 1) as i64;
            self.tick(n)?;
        }
        Ok(())
    }

    /// `(fb_ptr, gametic)` from `fb_info_fn(unit)`.
    pub fn fb_info(&mut self) -> Result<(usize, i64), String> {
        let out = self
            .lazy
            .call_closure_in_ctx(self.fb_info_fn, VAL_UNIT, &mut self.ctx)
            .map_err(|e| format!("fb_info_fn: {e:?}"))?;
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

    /// Guest linear-memory offset of the 2048-byte s16 stereo
    /// 11025 Hz mix buffer, or 0 when the entry has no sound field.
    pub fn sound_ptr(&mut self) -> Result<usize, String> {
        let Some(f) = self.sound_ptr_fn else {
            return Ok(0);
        };
        let out = self
            .lazy
            .call_closure_in_ctx(f, VAL_UNIT, &mut self.ctx)
            .map_err(|e| format!("sound_ptr_fn: {e:?}"))?;
        self.ctx.reset_to_watermark(self.watermark);
        Ok(decode_fixnum(out) as usize)
    }

    /// `(fb_ptr, gametic, sha256_hex, blake2b256_hex)` for the framebuffer.
    pub fn framebuffer_digest(&mut self) -> Result<(usize, i64, String, String), String> {
        let (fb_ptr, gametic) = self.fb_info()?;
        let fb = self.ctx.linear_mem().get(fb_ptr..fb_ptr + FB_LEN).ok_or_else(|| {
            format!("framebuffer [{fb_ptr}..{}] outside linear memory", fb_ptr + FB_LEN)
        })?;
        let sha = hex(&Sha256::digest(fb));
        let blake = hex(&uplcrane::builtins::blake2b_256(fb));
        Ok((fb_ptr, gametic, sha, blake))
    }

    /// Copy of the 320x200 RGBA framebuffer at `fb_ptr`.
    pub fn linear_mem_snapshot(&self) -> Vec<u8> { self.ctx.linear_mem().to_vec() }

    pub fn framebuffer_at(&self, fb_ptr: usize) -> Option<Vec<u8>> {
        self.ctx
            .linear_mem()
            .get(fb_ptr..fb_ptr + FB_LEN)
            .map(|s| s.to_vec())
    }

    pub fn stats(&self) -> uplcrane::LazyStats {
        self.lazy.stats()
    }
}

/// Candidate guest-flat file names for zero-config discovery.
pub const FLAT_NAMES: &[&str] = &["doom_guest.flat"];
/// Candidate WAD file names, in priority order: a user-dropped
/// `DOOM1.WAD`/`doom.wad` next to the binary wins over the bundled
/// `freedoom1.wad`. Matching is case-insensitive.
pub const WAD_NAMES: &[&str] = &["DOOM1.WAD", "doom.wad", "freedoom1.wad", "DOOM.WAD", "doom2.wad"];

/// Search `dirs` (in order) for any of `names` (in order,
/// case-insensitively). Returns the first existing file.
pub fn find_asset_in(dirs: &[std::path::PathBuf], names: &[&str]) -> Option<std::path::PathBuf> {
    for dir in dirs {
        // Exact-case fast path first (all names, in priority order),
        // then a case-insensitive directory scan per name.
        for name in names {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            let entries: Vec<_> = entries.flatten().collect();
            for name in names {
                for e in &entries {
                    if e.file_name().to_string_lossy().eq_ignore_ascii_case(name)
                        && e.path().is_file()
                    {
                        return Some(e.path());
                    }
                }
            }
        }
    }
    None
}

/// Directories searched for assets when no `--flat`/`--wad` path is
/// given: next to the executable (and its `build/`/`assets/`
/// subdirs), then the current directory (and `build/`/`assets/`,
/// plus the `doom/`-prefixed dev layout when run from the repo root).
pub fn asset_search_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push(parent.to_path_buf());
            dirs.push(parent.join("build"));
            dirs.push(parent.join("assets"));
        }
    }
    for rel in [".", "build", "assets", "doom/build", "doom/assets"] {
        dirs.push(std::path::PathBuf::from(rel));
    }
    dirs
}

/// Zero-config asset lookup: an explicit path wins, otherwise
/// [`find_asset_in`] over [`asset_search_dirs`].
pub fn find_asset(explicit: Option<&Path>, names: &[&str]) -> Option<std::path::PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    find_asset_in(&asset_search_dirs(), names)
}

#[cfg(test)]
mod asset_tests {
    use super::*;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("uplc-doom-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn user_wad_wins_over_bundled_and_case_insensitive() {
        let d = tmpdir("wad");
        std::fs::write(d.join("freedoom1.wad"), b"x").unwrap();
        std::fs::write(d.join("DOOM1.WAD"), b"x").unwrap();
        let hit = find_asset_in(&[d.clone()], WAD_NAMES).unwrap();
        assert!(hit.ends_with("DOOM1.WAD"), "hit {hit:?}");
        // Lowercase drop-in also found.
        std::fs::remove_file(d.join("DOOM1.WAD")).unwrap();
        std::fs::write(d.join("doom.wad"), b"x").unwrap();
        let hit = find_asset_in(&[d.clone()], WAD_NAMES).unwrap();
        assert!(hit.ends_with("doom.wad"), "hit {hit:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn earlier_dir_wins() {
        let a = tmpdir("a");
        let b = tmpdir("b");
        std::fs::write(a.join("doom_guest.flat"), b"x").unwrap();
        std::fs::write(b.join("doom_guest.flat"), b"x").unwrap();
        let hit = find_asset_in(&[b.clone(), a.clone()], FLAT_NAMES).unwrap();
        assert!(hit.starts_with(&b), "hit {hit:?}");
        assert!(find_asset_in(&[a.join("nope")], FLAT_NAMES).is_none());
        std::fs::remove_dir_all(&a).unwrap();
        std::fs::remove_dir_all(&b).unwrap();
    }
}
