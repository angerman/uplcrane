//! M4 integration tests: 3-module `uplcrane` session (DOOM engine +
//! Karda telemetry + AdaBasic orchestrator) and the deterministic
//! 2-player lockstep match with the live `pluc` validator gate
//! (70 tics here; the full 6,300-tic gate runs via
//! `hydra-doom-host --match-2p`). Skipped with a message when the
//! gitignored build artifacts, modules, or `pluc` are absent —
//! mirroring `host_smoke.rs`.

use std::path::PathBuf;

use doom_host::hydra_head::find_pluc;
use doom_host::match2p::{CANONICAL_ORCHESTRATOR_SCORE, CANONICAL_TELEMETRY_SCORE, MatchConfig, run_match};
use doom_host::offchain::OffchainModule;

fn asset(p: &str) -> Option<PathBuf> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(p);
    path.exists().then_some(path)
}

#[test]
fn three_module_uplcrane_session() {
    let (Some(telemetry), Some(orchestrator)) = (
        asset("build/hydra_modules/telemetry_forensics.flat"),
        asset("build/hydra_modules/match_orchestrator.flat"),
    ) else {
        eprintln!("skipping 3-module session: hydra modules absent (run doom/scripts/build_hydra_modules.sh)");
        return;
    };
    let mut karda = OffchainModule::load(&telemetry, "telemetry_forensics").expect("karda load");
    let mut abas = OffchainModule::load(&orchestrator, "match_orchestrator").expect("abas load");
    assert_eq!(karda.eval_int().expect("karda eval"), CANONICAL_TELEMETRY_SCORE);
    assert_eq!(abas.eval_int().expect("abas eval"), CANONICAL_ORCHESTRATOR_SCORE);
    // Repeated evals (one per checkpoint in a match) stay stable.
    for _ in 0..3 {
        assert_eq!(karda.eval_int().expect("karda re-eval"), CANONICAL_TELEMETRY_SCORE);
        assert_eq!(abas.eval_int().expect("abas re-eval"), CANONICAL_ORCHESTRATOR_SCORE);
    }
}

#[test]
fn match_2p_70_tics_with_pluc_gate() {
    let (Some(flat), Some(wad), Some(modules)) = (
        asset("build/doom_guest.flat"),
        asset("assets/freedoom1.wad"),
        asset("build/hydra_modules/referee_anticheat.uplc"),
    ) else {
        eprintln!("skipping 2p match: artifacts absent (see doom/README.md)");
        return;
    };
    let modules_dir = modules.parent().unwrap().to_path_buf();
    let pluc = find_pluc(None);
    if pluc.is_none() {
        eprintln!("skipping 2p pluc gate: pluc not found (nix develop cabol shell provides it)");
        return;
    }
    let mut cfg = MatchConfig {
        total_tics: 70,
        batch_k: 5,
        checkpoint_interval: 35,
        flat,
        wad,
        modules_dir,
        pluc,
        pluc_checkpoint_samples: 2,
        hook: None,
    };
    let report = run_match(&mut cfg).expect("70-tic 2p match");
    assert_eq!(report.desyncs, 0, "0 desyncs across checkpoints");
    assert_eq!(report.checkpoints.len(), 2, "70/35 = 2 checkpoints");
    assert_eq!(report.final_gametic, 70);
    assert_eq!(report.telemetry_module_score, CANONICAL_TELEMETRY_SCORE);
    assert_eq!(report.orchestrator_module_score, CANONICAL_ORCHESTRATOR_SCORE);
    assert!(report.telemetry_evals >= 3 && report.orchestrator_evals >= 3);
    // Realtime gate: >=35 FPS sustained is meaningful for optimized
    // builds; debug builds run the JIT host unoptimized (~4-5 FPS
    // here, with the legacy flat too), so only require progress.
    let min_fps = if cfg!(debug_assertions) { 1.0 } else { 35.0 };
    assert!(report.fps_per_player.iter().all(|f| *f >= min_fps), "fps {:?} (min {min_fps})", report.fps_per_player);
    assert!(report.tamper_rejected, "tampered forwardmove=127 must be rejected by CardaLog referee");
    assert_eq!(report.violations_caught, 1);
    assert!(report.lobby_accepted, "PasCard StartMatch must accept");
    assert!(
        report.settlement_accepted.iter().all(|b| *b),
        "L1 settlement must accept on CABOL + CardaQL + PasCard: {:?}",
        report.pluc_verdicts.iter().map(|v| (&v.validator, v.accepted)).collect::<Vec<_>>()
    );
    // Valid live batches accepted, tamper rejected: at least one of each.
    assert!(report.pluc_verdicts.iter().any(|v| v.accepted));
    assert!(report.pluc_verdicts.iter().any(|v| !v.accepted));
    assert_eq!(report.phase.name(), "Settled");
}
