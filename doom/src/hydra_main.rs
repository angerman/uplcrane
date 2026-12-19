//! `hydra-doom-host` CLI: superset of `doom-host` — all legacy flags
//! (`--tics`, `--soak`, `--wad`, `--flat`, `--verify-ref`, `--out-fb`)
//! plus the M4 `--match-2p` polyglot match gate, `--batch-k`,
//! `--checkpoint-interval`, `--modules-dir`, `--pluc`, and `--sdl`.

use std::path::PathBuf;
use std::time::Instant;

use doom_host::match2p::{MatchConfig, run_match};
use doom_host::{Host, REF_FB_BLAKE2B256, REF_FB_SHA256, REF_GAMETIC, REF_TICS, rss_bytes};

const USAGE: &str = "\
hydra-doom-host — 7-language polyglot Hydra DOOM host (v0.9.0 M4)

Usage:
  hydra-doom-host [--tics N] [--soak N] [--wad PATH] [--flat PATH]
                  [--verify-ref] [--out-fb PATH] [--sdl]
  hydra-doom-host --match-2p [--tics N] [--batch-k K]
                  [--checkpoint-interval N] [--modules-dir PATH]
                  [--pluc PATH] [--wad PATH] [--flat PATH] [--sdl]

Defaults: --tics 2000 (single) / 6300 (match), --batch-k 5,
--checkpoint-interval 35, --wad doom/assets/freedoom1.wad,
--flat doom/build/doom_guest.flat,
--modules-dir doom/build/hydra_modules. pluc is auto-discovered
(--pluc > $PLUC_BIN > PATH > known Nix store path).";

#[derive(Clone)]
struct Args {
    tics: u64,
    soak: Option<u64>,
    wad: PathBuf,
    flat: PathBuf,
    verify_ref: bool,
    out_fb: Option<PathBuf>,
    match_2p: bool,
    batch_k: usize,
    checkpoint_interval: u64,
    modules_dir: PathBuf,
    pluc: Option<PathBuf>,
    sdl: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        tics: REF_TICS,
        soak: None,
        wad: PathBuf::from("doom/assets/freedoom1.wad"),
        flat: PathBuf::from("doom/build/doom_guest.flat"),
        verify_ref: false,
        out_fb: None,
        match_2p: false,
        batch_k: 5,
        checkpoint_interval: 35,
        modules_dir: PathBuf::from("doom/build/hydra_modules"),
        pluc: None,
        sdl: false,
    };
    let mut it = std::env::args().skip(1).peekable();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "-h" | "--help" => return Err(USAGE.to_string()),
            "--verify-ref" => a.verify_ref = true,
            "--match-2p" => a.match_2p = true,
            "--sdl" => a.sdl = true,
            "--tics" | "--soak" | "--wad" | "--flat" | "--out-fb" | "--batch-k"
            | "--checkpoint-interval" | "--modules-dir" | "--pluc" => {
                let v = it.next().ok_or_else(|| format!("{flag} requires a value"))?;
                let parse_u64 = |s: &str| s.parse::<u64>().map_err(|_| format!("invalid value '{s}' for {flag}"));
                match flag.as_str() {
                    "--tics" => {
                        a.tics = parse_u64(&v)?;
                        a.soak = None;
                    }
                    "--soak" => a.soak = Some(parse_u64(&v)?),
                    "--wad" => a.wad = PathBuf::from(&v),
                    "--flat" => a.flat = PathBuf::from(&v),
                    "--out-fb" => a.out_fb = Some(PathBuf::from(&v)),
                    "--batch-k" => a.batch_k = parse_u64(&v)? as usize,
                    "--checkpoint-interval" => a.checkpoint_interval = parse_u64(&v)?,
                    "--modules-dir" => a.modules_dir = PathBuf::from(&v),
                    _ => a.pluc = Some(PathBuf::from(&v)),
                }
            }
            "--encode-flat" => {
                // Utility used by scripts/build_hydra_modules.sh:
                // convert a .uplc text program to flat bytes.
                let inp = it.next().ok_or("--encode-flat requires IN.uplc OUT.flat")?;
                let out = it.next().ok_or("--encode-flat requires IN.uplc OUT.flat")?;
                let text = std::fs::read_to_string(&inp).map_err(|e| format!("read {inp}: {e}"))?;
                let prog = uplcrane::parse_program(&text).map_err(|e| format!("parse {inp}: {e:?}"))?;
                let flat = uplcrane::encode_program(&prog);
                std::fs::write(&out, &flat).map_err(|e| format!("write {out}: {e}"))?;
                println!("{} -> {} ({} flat bytes)", inp, out, flat.len());
                std::process::exit(0);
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
    let r = if args.match_2p { run_match_cli(&args) } else { run_single_cli(&args) };
    if let Err(e) = r {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run_single_cli(args: &Args) -> Result<(), String> {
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
    while host.tic_count < total {
        let next = (host.tic_count + 100).min(total);
        host.run_to(next)?;
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let (fb_ptr, gametic, sha, blake) = host.framebuffer_digest()?;
    println!("{total} tics in {elapsed:.2} s ({:.2} FPS sustained)", total as f64 / elapsed.max(1e-9));
    println!("final gametic: {gametic}");
    println!("framebuffer ptr: {fb_ptr} ({} bytes)", doom_host::FB_LEN);
    println!("framebuffer SHA-256: {sha}");
    println!("framebuffer BLAKE2b-256: {blake}");
    if let Some(out) = &args.out_fb {
        if let Some(fb) = host.framebuffer_at(fb_ptr) {
            std::fs::write(out, &fb).map_err(|e| format!("write {}: {e}", out.display()))?;
            println!("framebuffer written: {} ({} bytes)", out.display(), fb.len());
        }
    }
    if let Some(soak) = args.soak {
        println!("RSS at tic {soak}: {} bytes", rss_bytes());
    }
    if args.verify_ref {
        let mut ok = true;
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
    if args.sdl {
        match host.framebuffer_at(fb_ptr) {
            Some(fb) => match doom_host::sdl_window::show_framebuffer(&fb) {
                Ok(()) => {}
                Err(e) => println!("--sdl: {e}"),
            },
            None => println!("--sdl: no framebuffer to display"),
        }
    }
    Ok(())
}

fn run_match_cli(args: &Args) -> Result<(), String> {
    let total = if args.tics != REF_TICS || args.soak.is_some() {
        args.soak.unwrap_or(args.tics)
    } else {
        6300
    };
    let mut sdl_win: Option<doom_host::sdl_window::SdlWindow> = None;
    let mut sdl_warned = false;
    let hook: Option<Box<dyn FnMut(u64, Vec<u8>) + Send>> = if args.sdl {
        // Window is created lazily inside the hook's first call via a
        // captured cell; simpler: create here on the main thread and
        // move it into the hook (hook runs on the coordinator thread).
        match doom_host::sdl_window::SdlWindow::new("hydra-doom-host -- Hydra DOOM M4 match") {
            Ok(w) => {
                sdl_win = Some(w);
                None
            }
            Err(e) => {
                println!("--sdl: {e}");
                sdl_warned = true;
                None
            }
        }
    } else {
        None
    };
    let _ = (hook, sdl_warned);
    // SDL display is driven from the checkpoint hook when a window
    // exists; SdlWindow is not Sync-shared, so we thread it through
    // the hook ownership instead:
    let mut cfg = MatchConfig {
        total_tics: total,
        batch_k: args.batch_k.clamp(1, 5),
        checkpoint_interval: args.checkpoint_interval.max(1),
        flat: args.flat.clone(),
        wad: args.wad.clone(),
        modules_dir: args.modules_dir.clone(),
        pluc: args.pluc.clone(),
        pluc_checkpoint_samples: 3,
        hook: sdl_win.map(|mut w| {
            Box::new(move |_tic: u64, fb: Vec<u8>| {
                let _ = w.present(&fb);
            }) as Box<dyn FnMut(u64, Vec<u8>) + Send>
        }),
    };
    println!(
        "hydra-doom match-2p: {} tics, batch-k {}, checkpoint {} tics, modules {}",
        cfg.total_tics,
        cfg.batch_k,
        cfg.checkpoint_interval,
        cfg.modules_dir.display()
    );
    let report = run_match(&mut cfg)?;
    println!("=== Hydra DOOM M4 match summary ===");
    println!(
        "tics: {} per player (2 independent players, deterministic stepped lockstep)",
        report.total_tics
    );
    println!(
        "wall: {:.2} s total; per-player {:.2} s / {:.2} s",
        report.wall_secs, report.player_wall_secs[0], report.player_wall_secs[1]
    );
    println!(
        "FPS per player: {:.2} / {:.2} (gate >= 35)",
        report.fps_per_player[0], report.fps_per_player[1]
    );
    println!(
        "checkpoints: {} ({} snapshots confirmed on Hydra Head)",
        report.checkpoints.len(),
        report.snapshots_confirmed
    );
    println!("desyncs: {} (gate 0)", report.desyncs);
    println!("final gametic: {}", report.final_gametic);
    println!("final framebuffer SHA-256: {}", report.final_sha256);
    println!("final framebuffer BLAKE2b-256: {}", report.final_blake2b256);
    println!(
        "off-chain uplcrane modules: telemetry_forensics.karda = {} ({} evals), match_orchestrator.abas = {} ({} evals)",
        report.telemetry_module_score,
        report.telemetry_evals,
        report.orchestrator_module_score,
        report.orchestrator_evals
    );
    println!("match phase: {}", report.phase.name());
    println!(
        "hydra-node: {}",
        report
            .hydra_node
            .as_ref()
            .map(|p| format!("found at {}", p.display()))
            .unwrap_or_else(|| "not installed — local 2-node Hydra Head coordinator used".to_string())
    );
    println!(
        "pluc: {}",
        report
            .pluc_path
            .as_ref()
            .map(|p| format!("{} (real Plutus V3 evaluation)", p.display()))
            .unwrap_or_else(|| "NOT FOUND — pluc gate skipped".to_string())
    );
    let mut accepts = 0u32;
    let mut rejects = 0u32;
    for v in &report.pluc_verdicts {
        if v.accepted {
            accepts += 1;
        } else {
            rejects += 1;
        }
        println!(
            "  pluc {}: {} cpu={} mem={} ({:.0} ms) {}",
            v.validator,
            if v.accepted { "ACCEPT" } else { "REJECT" },
            v.cpu.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
            v.mem.map(|m| m.to_string()).unwrap_or_else(|| "-".into()),
            v.wall_ms,
            v.output_tail
        );
    }
    println!("pluc verdicts: {accepts} ACCEPT, {rejects} REJECT");
    println!(
        "tamper forwardmove=127 by CardaLog referee: {}",
        if report.tamper_rejected { "REJECTED live (caught, match uncorrupted)" } else { "NOT REJECTED" }
    );
    println!(
        "L1 settlement: CABOL escrow={} CardaQL treasury={} PasCard lobby={}",
        if report.settlement_accepted[0] { "ACCEPT" } else { "REJECT" },
        if report.settlement_accepted[1] { "ACCEPT" } else { "REJECT" },
        if report.settlement_accepted[2] { "ACCEPT" } else { "REJECT" }
    );
    println!(
        "lobby StartMatch (PasCard): {}",
        if report.lobby_accepted { "ACCEPT" } else { "REJECT/skipped" }
    );
    println!("anti-cheat violations caught: {}", report.violations_caught);

    let fps_ok = report.fps_per_player.iter().all(|f| *f >= 35.0);
    let gate_ok = fps_ok
        && report.desyncs == 0
        && report.tamper_rejected
        && report.settlement_accepted.iter().all(|b| *b)
        && report.lobby_accepted
        && report.pluc_path.is_some();
    println!(
        "M4 GATE: {} (fps>=35: {}, desyncs=0: {}, tamper rejected: {}, settlement all-accept: {})",
        if gate_ok { "PASS" } else { "FAIL" },
        fps_ok,
        report.desyncs == 0,
        report.tamper_rejected,
        report.settlement_accepted.iter().all(|b| *b)
    );
    if !gate_ok {
        return Err("M4 gate failed (see summary above)".to_string());
    }
    Ok(())
}
