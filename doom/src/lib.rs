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

pub struct Host {
    lazy: LazyCompiledProgram,
    ctx: RuntimeCtx,
    tick_fn: Val,
    fb_info_fn: Val,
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
            sound_ptr_fn,
            watermark,
            startup_ms,
            init_ms,
            tic_count: 0,
        })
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
