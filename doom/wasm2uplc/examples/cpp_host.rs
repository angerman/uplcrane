//! `cpp_host <flat> [tics] [mem_bytes]` — run a wasm2uplc guest
//! (the `uplccxx` C++ stress guest by default protocol: init takes
//! `Constr 0 [ptr,len]`, tick returns an i32 checksum, fb_info
//! returns `Constr 0 [fb_ptr, gametic]`) on uplcrane Lazy Tier-2.
//!
//! Prints startup/init timings, final checksum, gametic, an FNV-1a
//! hash of the 320x200 palette framebuffer, and sustained FPS.
//! The arena watermark is reset after every tic (as in doom-host)
//! so per-tic UPLC allocations are rewound while guest linear
//! memory persists.

use std::path::PathBuf;
use std::time::Instant;

use uplcrane::runtime::{RuntimeCtx, VAL_UNIT, encode_fixnum};
use uplcrane::{ExBudget, JitConfig, JitEngine, OptLevel, lower_program};

const FB_LEN: usize = 320 * 200;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flat_path = PathBuf::from(
        args.first()
            .map(String::as_str)
            .unwrap_or("uplcxx/build/cpp_stress.flat"),
    );
    let tics: i64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100);
    let mem_bytes: usize = args
        .get(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(33554432);

    let t0 = Instant::now();
    let flat = std::fs::read(&flat_path).expect("read flat");
    let flat_len = flat.len();
    let decoded = uplcrane::decode_program(&flat).expect("decode");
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
    ctx.resize_linear_mem(mem_bytes);
    let root = lazy.execute_val_in_ctx(&mut ctx).expect("entry");
    let (tag, fields) = ctx.raw_constr_fields(root).expect("root Constr 0");
    assert_eq!(tag, 0);
    assert_eq!(fields.len(), 3);
    let (init_fn, tick_fn, fb_info_fn) = (fields[0], fields[1], fields[2]);
    let startup_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t_init = Instant::now();
    let arg = ctx.alloc_constr(0, &[encode_fixnum(0), encode_fixnum(0)]);
    lazy.call_closure_in_ctx(init_fn, arg, &mut ctx)
        .expect("init_fn");
    let watermark = ctx.save_watermark();
    let init_ms = t_init.elapsed().as_secs_f64() * 1000.0;

    let t_run = Instant::now();
    let mut checksum: i64 = 0;
    for tic in 1..=tics {
        let out = lazy
            .call_closure_in_ctx(tick_fn, encode_fixnum(tic), &mut ctx)
            .expect("tick_fn");
        checksum = (out as i64) >> 1;
        ctx.reset_to_watermark(watermark);
    }
    let elapsed = t_run.elapsed().as_secs_f64();

    let out = lazy
        .call_closure_in_ctx(fb_info_fn, VAL_UNIT, &mut ctx)
        .expect("fb_info_fn");
    let fields = ctx.raw_constr_fields(out).expect("fb_info Constr 0").1.to_vec();
    ctx.reset_to_watermark(watermark);
    let fb_ptr = ((fields[0] as i64) >> 1) as usize;
    let gametic = (fields[1] as i64) >> 1;
    let fb = &ctx.linear_mem()[fb_ptr..fb_ptr + FB_LEN];
    let mut h: u32 = 2166136261;
    for b in fb {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    let st = lazy.stats();
    println!(
        "flat={} bytes startup={:.1}ms init={:.1}ms",
        flat_len, startup_ms, init_ms
    );
    println!("tics={} elapsed={:.3}s fps={:.1}", tics, elapsed, tics as f64 / elapsed.max(1e-9));
    println!("gametic={} checksum={} fb_fnv={}", gametic, checksum, h);
    println!(
        "lazy Tier-2: {}/{} funcs compiled, {:.1}ms lazy compile, {} code bytes",
        st.compiled_funcs,
        st.total_funcs,
        st.lazy_compile.as_secs_f64() * 1000.0,
        st.code_bytes
    );
}
