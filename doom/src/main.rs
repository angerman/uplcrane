//! `doom-host` CLI: runs the lowered PureDOOM guest for N tics
//! (default 2,000 `DEMO1` tics) or a soak run, reporting startup time,
//! elapsed time / FPS, final `gametic`, framebuffer hashes, and RSS.

use std::path::PathBuf;
use std::time::Instant;

use doom_host::{Host, REF_FB_BLAKE2B256, REF_FB_SHA256, REF_GAMETIC, REF_TICS, rss_bytes};

const USAGE: &str = "\
doom-host — PureDOOM guest on uplcrane (wasm2uplc .flat, Lazy Tier-2)

Usage:
  doom-host [--tics N] [--soak N] [--wad PATH] [--flat PATH] [--verify-ref]

Defaults: --tics 2000, --wad doom/assets/freedoom1.wad,
--flat doom/build/doom_guest.flat. --soak N runs N tics and samples RSS
at tic 500 and at tic N. --verify-ref compares gametic/hashes against
the native doom_ref oracle (meaningful at --tics 2000).";

struct Args {
    tics: u64,
    soak: Option<u64>,
    wad: PathBuf,
    flat: PathBuf,
    verify_ref: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        tics: REF_TICS,
        soak: None,
        wad: PathBuf::from("doom/assets/freedoom1.wad"),
        flat: PathBuf::from("doom/build/doom_guest.flat"),
        verify_ref: false,
    };
    let mut it = std::env::args().skip(1).peekable();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "-h" | "--help" => return Err(USAGE.to_string()),
            "--verify-ref" => a.verify_ref = true,
            "--tics" | "--soak" | "--wad" | "--flat" => {
                let v = it
                    .next()
                    .ok_or_else(|| format!("{flag} requires a value"))?;
                match flag.as_str() {
                    "--tics" => {
                        a.tics = v.parse().map_err(|_| format!("invalid --tics '{v}'"))?;
                        a.soak = None;
                    }
                    "--soak" => {
                        a.soak = Some(
                            v.parse().map_err(|_| format!("invalid --soak '{v}'"))?,
                        );
                    }
                    "--wad" => a.wad = PathBuf::from(v),
                    _ => a.flat = PathBuf::from(v),
                }
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }
    Ok(a)
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    if let Err(e) = run(&args) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run(args: &Args) -> Result<(), String> {
    let mut host = Host::new(&args.flat, &args.wad)?;
    let st = host.stats();
    println!(
        "startup: {:.1} ms (lazy init codegen {:.1} ms + link {:.1} ms; {} funcs total)",
        host.startup_ms,
        st.init_codegen.as_secs_f64() * 1000.0,
        st.init_link.as_secs_f64() * 1000.0,
        st.total_funcs,
    );
    println!("guest init: {:.1} ms", host.init_ms);

    let total = args.soak.unwrap_or(args.tics);
    let t0 = Instant::now();
    let mut rss500: Option<u64> = None;
    // Run in chunks with progress so long runs are observable; sample
    // RSS right after tic 500 on soak runs.
    let verbose = std::env::var_os("DOOM_HOST_PROGRESS").is_some();
    while host.tic_count < total {
        let step = if verbose { 1 } else { 100 };
        let next = (host.tic_count + step).min(total);
        let chunk_t0 = Instant::now();
        host.run_to(next)?;
        if args.soak.is_some() && next == 500 {
            rss500 = Some(rss_bytes());
        }
        if verbose || next % 500 == 0 || next == total {
            eprintln!(
                "progress: tic {next}/{total} elapsed {:.2} s (chunk {:.1} ms)",
                t0.elapsed().as_secs_f64(),
                chunk_t0.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let (fb_ptr, gametic, sha, blake) = host.framebuffer_digest()?;
    let fps = total as f64 / elapsed.max(1e-9);
    println!(
        "{total} tics in {:.2} s ({:.2} FPS sustained)",
        elapsed, fps
    );
    println!("final gametic: {gametic}");
    println!("framebuffer ptr: {fb_ptr} ({} bytes)", doom_host::FB_LEN);
    println!("framebuffer SHA-256: {sha}");
    println!("framebuffer BLAKE2b-256: {blake}");
    let st = host.stats();
    println!(
        "lazy Tier-2: {}/{} funcs compiled, {:.1} ms lazy compile, {} code bytes",
        st.compiled_funcs,
        st.total_funcs,
        st.lazy_compile.as_secs_f64() * 1000.0,
        st.code_bytes,
    );

    if let Some(soak) = args.soak {
        let rss_end = rss_bytes();
        let rss500 = rss500.unwrap_or_else(|| rss_bytes());
        let delta = rss_end as i64 - rss500 as i64;
        println!("RSS at tic 500: {rss500} bytes");
        println!("RSS at tic {soak}: {rss_end} bytes");
        println!("RSS delta (tic {soak} - tic 500): {delta} bytes");
    }

    if args.verify_ref {
        let mut ok = true;
        if total != REF_TICS {
            println!(
                "verify-ref: WARNING --tics {total} != {REF_TICS}; oracle values are for {REF_TICS} tics"
            );
        }
        if gametic == REF_GAMETIC {
            println!("verify-ref gametic: PASS ({gametic} == {REF_GAMETIC})");
        } else {
            println!("verify-ref gametic: FAIL ({gametic} != {REF_GAMETIC})");
            ok = false;
        }
        if sha == REF_FB_SHA256 {
            println!("verify-ref SHA-256: PASS (bit-identical)");
        } else {
            println!("verify-ref SHA-256: FAIL ({sha} != {REF_FB_SHA256})");
            ok = false;
        }
        if blake == REF_FB_BLAKE2B256 {
            println!("verify-ref BLAKE2b-256: PASS (bit-identical)");
        } else {
            println!("verify-ref BLAKE2b-256: FAIL ({blake} != {REF_FB_BLAKE2B256})");
            ok = false;
        }
        if !ok {
            return Err("verify-ref mismatch vs native doom_ref".to_string());
        }
        println!("verify-ref: PASS");
    }
    Ok(())
}
