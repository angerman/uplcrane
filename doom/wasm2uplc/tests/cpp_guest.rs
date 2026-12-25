//! End-to-end `uplccxx` regression: build the C++17 stress guest
//! (`uplcxx/tests/cpp_stress.cpp`) through `uplcxx/uplccxx`
//! (clang++ wasm32 -> wasm2uplc .flat), execute it on uplcrane
//! Lazy Tier-2 for 100 tics, and assert the exact deterministic
//! checksum / gametic / framebuffer hash produced by the native
//! oracle (`uplcxx/tests/cpp_stress_main.cpp`).
//!
//! Expected values (native clang++ -O2, verified bit-identical):
//!   gametic=100 checksum=1097168893 fb_fnv=1649054609
//!
//! A second test drives the productized `uplccxx` CLI (mixed C99 +
//! C++17 TUs, standard freestanding headers, custom `--export` set,
//! `--gc-sections`, `-Os`, `--emit-stats`) and a third checks
//! `--wasm-only` emission. Productized oracle (native):
//!   gametic=100 checksum=376507546 fb_fnv=1201570757

use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use uplcrane::runtime::{RuntimeCtx, VAL_UNIT, encode_fixnum};
use uplcrane::{ExBudget, JitConfig, JitEngine, OptLevel, lower_program};

const MEM_BYTES: usize = 33554432;
const FB_LEN: usize = 320 * 200;
const EXPECTED_CHECKSUM: i64 = 1097168893;
const EXPECTED_FB_FNV: u32 = 1649054609;
const PRODUCTIZED_CHECKSUM: i64 = 376507546;
const PRODUCTIZED_FB_FNV: u32 = 1201570757;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn cpp17_stress_guest_matches_native_oracle() {
    let root = repo_root();
    let driver = root.join("uplcxx/uplccxx");
    let src = root.join("uplcxx/tests/cpp_stress.cpp");
    assert!(driver.exists(), "driver missing: {}", driver.display());
    assert!(src.exists(), "stress src missing: {}", src.display());

    let out = std::env::temp_dir().join(format!(
        "uplccxx-cpp-guest-{}.flat",
        std::process::id()
    ));
    let mut cmd = Command::new("sh");
    cmd.arg(&driver)
        .arg(&src)
        .arg("-o")
        .arg(&out)
        .arg("--mem-size")
        .arg(MEM_BYTES.to_string())
        .current_dir(&root);
    // Reuse the wasm2uplc binary this cargo run already built, so the
    // driver does not nest a second cargo build under `cargo test`.
    for cand in [
        root.join("target/debug/wasm2uplc"),
        root.join("target/release/wasm2uplc"),
    ] {
        if cand.exists() {
            cmd.env("WASM2UPLC", &cand);
            break;
        }
    }
    let status = cmd.status().expect("run uplccxx driver");
    assert!(status.success(), "uplccxx driver failed: {status}");
    let flat = std::fs::read(&out).expect("read built flat");
    assert!(!flat.is_empty(), "built flat is empty");

    // Execute on Lazy Tier-2 through the Constr 0 [init,tick,fb_info]
    // protocol, watermark reset after every tic (as in doom-host).
    let t0 = Instant::now();
    let decoded = uplcrane::decode_program(&flat).expect("decode flat");
    let ir = lower_program(&decoded).expect("ir lower");
    let mut lazy = JitEngine::new()
        .expect("engine")
        .compile_lazy(
            ir,
            JitConfig {
                track_budget: false,
                capture_clif: false,
                opt_level: OptLevel::Speed,
            },
        )
        .expect("lazy compile");
    let mut ctx: RuntimeCtx = lazy.new_ctx(ExBudget::unlimited());
    ctx.resize_linear_mem(MEM_BYTES);
    let entry = lazy.execute_val_in_ctx(&mut ctx).expect("entry");
    let (tag, fields) = ctx.raw_constr_fields(entry).expect("root Constr 0");
    assert_eq!(tag, 0);
    assert_eq!(fields.len(), 3);
    let (init_fn, tick_fn, fb_info_fn) = (fields[0], fields[1], fields[2]);

    let arg = ctx.alloc_constr(0, &[encode_fixnum(0), encode_fixnum(0)]);
    lazy.call_closure_in_ctx(init_fn, arg, &mut ctx)
        .expect("init_fn");
    let watermark = ctx.save_watermark();

    let mut checksum: i64 = 0;
    for tic in 1..=100i64 {
        let outv = lazy
            .call_closure_in_ctx(tick_fn, encode_fixnum(tic), &mut ctx)
            .expect("tick_fn");
        checksum = (outv as i64) >> 1;
        ctx.reset_to_watermark(watermark);
    }

    let outv = lazy
        .call_closure_in_ctx(fb_info_fn, VAL_UNIT, &mut ctx)
        .expect("fb_info_fn");
    let fb_fields = ctx
        .raw_constr_fields(outv)
        .expect("fb_info Constr 0")
        .1
        .to_vec();
    ctx.reset_to_watermark(watermark);
    let fb_ptr = ((fb_fields[0] as i64) >> 1) as usize;
    let gametic = (fb_fields[1] as i64) >> 1;
    let mut h: u32 = 2166136261;
    for b in &ctx.linear_mem()[fb_ptr..fb_ptr + FB_LEN] {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }

    assert_eq!(gametic, 100, "gametic after 100 tics");
    assert_eq!(checksum, EXPECTED_CHECKSUM, "C++ stress checksum");
    assert_eq!(h, EXPECTED_FB_FNV, "framebuffer FNV-1a hash");
    eprintln!(
        "cpp_guest: {} flat bytes in {:?} (build+run), checksum={} fb_fnv={}",
        flat.len(),
        t0.elapsed(),
        checksum,
        h
    );
    let _ = std::fs::remove_file(&out);
}

/// `uplccxx` invocation preconfigured like the stress test above:
/// run from the repo root, reusing the wasm2uplc binary this cargo
/// run already built (no nested cargo build under `cargo test`).
fn driver_command(root: &std::path::Path) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg(root.join("uplcxx/uplccxx")).current_dir(root);
    for cand in [
        root.join("target/debug/wasm2uplc"),
        root.join("target/release/wasm2uplc"),
    ] {
        if cand.exists() {
            cmd.env("WASM2UPLC", &cand);
            break;
        }
    }
    cmd
}

/// Execute a guest `.flat` on Lazy Tier-2 through the Constr 0
/// [init,tick,fb_info] protocol (100 tics, watermark reset per tic);
/// returns (checksum, gametic, fb_fnv1a over the 320x200 palette fb).
fn execute_flat(flat: &[u8]) -> (i64, i64, u32) {
    let decoded = uplcrane::decode_program(flat).expect("decode flat");
    let ir = lower_program(&decoded).expect("ir lower");
    let mut lazy = JitEngine::new()
        .expect("engine")
        .compile_lazy(
            ir,
            JitConfig {
                track_budget: false,
                capture_clif: false,
                opt_level: OptLevel::Speed,
            },
        )
        .expect("lazy compile");
    let mut ctx: RuntimeCtx = lazy.new_ctx(ExBudget::unlimited());
    ctx.resize_linear_mem(MEM_BYTES);
    let entry = lazy.execute_val_in_ctx(&mut ctx).expect("entry");
    let (tag, fields) = ctx.raw_constr_fields(entry).expect("root Constr 0");
    assert_eq!(tag, 0);
    assert_eq!(fields.len(), 3);
    let (init_fn, tick_fn, fb_info_fn) = (fields[0], fields[1], fields[2]);
    let arg = ctx.alloc_constr(0, &[encode_fixnum(0), encode_fixnum(0)]);
    lazy.call_closure_in_ctx(init_fn, arg, &mut ctx)
        .expect("init_fn");
    let watermark = ctx.save_watermark();
    let mut checksum: i64 = 0;
    for tic in 1..=100i64 {
        let outv = lazy
            .call_closure_in_ctx(tick_fn, encode_fixnum(tic), &mut ctx)
            .expect("tick_fn");
        checksum = (outv as i64) >> 1;
        ctx.reset_to_watermark(watermark);
    }
    let outv = lazy
        .call_closure_in_ctx(fb_info_fn, VAL_UNIT, &mut ctx)
        .expect("fb_info_fn");
    let fb_fields = ctx
        .raw_constr_fields(outv)
        .expect("fb_info Constr 0")
        .1
        .to_vec();
    ctx.reset_to_watermark(watermark);
    let fb_ptr = ((fb_fields[0] as i64) >> 1) as usize;
    let gametic = (fb_fields[1] as i64) >> 1;
    let mut h: u32 = 2166136261;
    for b in &ctx.linear_mem()[fb_ptr..fb_ptr + FB_LEN] {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    (checksum, gametic, h)
}

#[test]
fn uplccxx_productized_mixed_c_cpp_matches_oracle() {
    let root = repo_root();
    let csrc = root.join("uplcxx/tests/productized_c.c");
    let cppsrc = root.join("uplcxx/tests/cpp_productized.cpp");
    assert!(csrc.exists(), "C src missing: {}", csrc.display());
    assert!(cppsrc.exists(), "C++ src missing: {}", cppsrc.display());

    let out = std::env::temp_dir().join(format!(
        "uplccxx-productized-{}.flat",
        std::process::id()
    ));
    let output = driver_command(&root)
        .arg(&csrc)
        .arg(&cppsrc)
        .arg("-o")
        .arg(&out)
        .arg("-I")
        .arg(root.join("uplcxx/include"))
        .arg("-DUPLCXX_PRODUCTIZED=1")
        .arg("-Os")
        .arg("--gc-sections")
        .arg("--export")
        .arg("doom_guest_init")
        .arg("--export")
        .arg("doom_guest_tick")
        .arg("--export")
        .arg("doom_guest_fb_ptr")
        .arg("--export")
        .arg("doom_guest_gametic")
        .arg("--export")
        .arg("uplc_extra_probe")
        .arg("--mem-size")
        .arg("32M")
        .arg("--emit-stats")
        .output()
        .expect("run uplccxx driver (productized)");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "uplccxx productized build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("uplccxx-stats:") && stdout.contains("flat_bytes="),
        "--emit-stats line missing from stdout: {stdout}"
    );
    let flat = std::fs::read(&out).expect("read built flat");
    assert!(!flat.is_empty(), "built flat is empty");

    let (checksum, gametic, fb_fnv) = execute_flat(&flat);
    assert_eq!(gametic, 100, "gametic after 100 tics");
    assert_eq!(checksum, PRODUCTIZED_CHECKSUM, "productized checksum");
    assert_eq!(fb_fnv, PRODUCTIZED_FB_FNV, "productized fb FNV-1a");
    let _ = std::fs::remove_file(&out);
}

#[test]
fn uplccxx_wasm_only_emits_wasm_without_flat() {
    let root = repo_root();
    let src = root.join("uplcxx/tests/cpp_stress.cpp");
    assert!(src.exists(), "stress src missing: {}", src.display());
    let dir = std::env::temp_dir().join(format!(
        "uplccxx-wasm-only-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let out_flat = dir.join("only.flat");
    let out_wasm = dir.join("only.wasm");
    let output = driver_command(&root)
        .arg(&src)
        .arg("-o")
        .arg(&out_flat)
        .arg("--wasm-only")
        .output()
        .expect("run uplccxx driver (wasm-only)");
    assert!(
        output.status.success(),
        "uplccxx --wasm-only failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!out_flat.exists(), "wasm-only must not emit .flat");
    let wasm = std::fs::read(&out_wasm).expect("read emitted wasm");
    assert!(
        wasm.len() > 8 && &wasm[..4] == b"\0asm",
        "emitted wasm has bad magic/length ({})",
        wasm.len()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
