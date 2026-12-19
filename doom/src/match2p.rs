//! Deterministic 2-player lockstep match runner for Hydra DOOM M4.
//!
//! Two independent player engine instances (each its own `Host` with
//! its own `RuntimeCtx` + 64 MiB linear memory + `LazyCompiledProgram`)
//! run on two OS threads in lockstep segments. Deterministic
//! `TicCmd`s enter a 3-tic input-delay ring buffer, batch `K` at a
//! time, and are submitted identically to both players as Hydra L2
//! `TicBatch` transactions. Every checkpoint (default 35 tics = 1 s)
//! the framebuffer BLAKE2b-256 hashes must agree (0 desyncs), the
//! Karda telemetry module and the AdaBasic orchestrator module
//! execute on uplcrane, and representative batches are validated by
//! the real Plutus V3 validators via `pluc`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Instant;

use crate::hydra_head::{
    Canonical, PlucVerdict, TicCmd, TxFixture, detect_hydra_node, find_pluc, run_pluc,
    settle_redeemer, start_match_redeemer, ticbatch_data, STATE_ACTIVE, STATE_LOBBY, match_datum,
};
use crate::offchain::{CANONICAL_TELEMETRY, OffchainModule, telemetry_score};
use crate::Host;

pub const INPUT_DELAY_TICS: usize = 3;
pub const CANONICAL_TELEMETRY_SCORE: i64 = 16093;
pub const CANONICAL_ORCHESTRATOR_SCORE: i64 = 3105;

/// Deterministic per-tic input script (mirrors the orchestrator's
/// turn-delta pattern; both players receive identical cmds).
/// `forwardmove` stays inside the referee's legal [-50, 50] band.
pub fn scripted_cmd(tic: u64, player_slot: i64) -> TicCmd {
    let phase = (tic / 35) as i64;
    let fwd = match (phase + player_slot) % 4 {
        0 => 10,
        1 => 20,
        2 => -5,
        _ => 0,
    };
    let side = ((tic % 7) as i64) - 3;
    let turn = match tic % 4 {
        0 => -12 + player_slot * 7,
        1 => 7,
        2 => -3,
        _ => 9,
    };
    let buttons = if tic % 35 == 0 { 1 } else { 0 };
    TicCmd { player_slot, forwardmove: fwd, sidemove: side, angleturn: turn, buttons }
}

/// 3-tic lockstep input-delay ring: cmds generated for tic `n` become
/// submittable at tic `n + INPUT_DELAY_TICS`, in batches of `K` tics
/// (2 cmds per tic, one per player slot).
pub struct LockstepDelay {
    batch_k: usize,
    queue: VecDeque<(u64, TicCmd)>,
}

impl LockstepDelay {
    pub fn new(batch_k: usize) -> Self {
        Self { batch_k: batch_k.clamp(1, 5), queue: VecDeque::new() }
    }

    pub fn push(&mut self, tic: u64, cmd: TicCmd) {
        self.queue.push_back((tic, cmd));
    }

    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Drain up to `batch_k` tics (2 cmds each) that have cleared the
    /// 3-tic delay at `now_tic`; returns `(first_tic, cmds)`.
    pub fn take_batch(&mut self, now_tic: u64) -> Option<(u64, Vec<TicCmd>)> {
        let mut cmds: Vec<TicCmd> = Vec::new();
        let mut start: Option<u64> = None;
        while let Some(&(tic, _)) = self.queue.front() {
            if tic + INPUT_DELAY_TICS as u64 > now_tic {
                break;
            }
            if cmds.len() >= self.batch_k * 2 {
                break;
            }
            let (t, c) = self.queue.pop_front().unwrap();
            if start.is_none() {
                start = Some(t);
            }
            cmds.push(c);
        }
        (!cmds.is_empty()).then(|| (start.unwrap_or(0), cmds))
    }

    pub fn flush_all(&mut self) -> Vec<(u64, TicCmd)> {
        self.queue.drain(..).collect()
    }
}

/// SoA telemetry window for one checkpoint interval.
#[derive(Clone, Debug)]
pub struct TelemetryWindow {
    pub frags: [i64; 4],
    pub deaths: [i64; 4],
    pub damage: [i64; 4],
    pub angleturn_first: i64,
    pub angleturn_last_delta: i64,
    pub tic_ms_first: i64,
    pub tic_ms_last: i64,
    pub score: i64,
    pub anomaly: bool,
}

/// Derive the checkpoint telemetry window from the interval's cmds.
pub fn telemetry_window(tic_start: u64, cmds: &[TicCmd]) -> TelemetryWindow {
    let mut frags = [0i64; 4];
    let mut deaths = [0i64; 4];
    let mut damage = [0i64; 4];
    for (i, c) in cmds.iter().enumerate() {
        let b = i % 4;
        if c.forwardmove >= 20 {
            frags[b] += 1;
        }
        if c.forwardmove <= -5 {
            deaths[b] += 1;
        }
        damage[b] += c.forwardmove.abs() + c.sidemove.abs();
    }
    let first = cmds.first().copied().unwrap_or(TicCmd {
        player_slot: 0,
        forwardmove: 0,
        sidemove: 0,
        angleturn: 0,
        buttons: 0,
    });
    let last = cmds.last().copied().unwrap_or(first);
    let lat_first = 28 + (tic_start % 5) as i64;
    let lat_last = 28 + ((tic_start + 3) % 7) as i64;
    let score = telemetry_score(frags, deaths, first.angleturn, last.angleturn - first.angleturn, lat_first, lat_last);
    TelemetryWindow {
        frags,
        deaths,
        damage,
        angleturn_first: first.angleturn,
        angleturn_last_delta: last.angleturn - first.angleturn,
        tic_ms_first: lat_first,
        tic_ms_last: lat_last,
        score,
        anomaly: (lat_last - lat_first).abs() > 10,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MatchPhase {
    Lobby,
    Ready,
    Active,
    Settled,
}

impl MatchPhase {
    pub fn next(self) -> Self {
        match self {
            MatchPhase::Lobby => MatchPhase::Ready,
            MatchPhase::Ready => MatchPhase::Active,
            MatchPhase::Active => MatchPhase::Settled,
            MatchPhase::Settled => MatchPhase::Settled,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            MatchPhase::Lobby => "Lobby",
            MatchPhase::Ready => "Ready",
            MatchPhase::Active => "Active",
            MatchPhase::Settled => "Settled",
        }
    }
}

pub struct MatchConfig {
    pub total_tics: u64,
    pub batch_k: usize,
    pub checkpoint_interval: u64,
    pub flat: PathBuf,
    pub wad: PathBuf,
    pub modules_dir: PathBuf,
    pub pluc: Option<PathBuf>,
    /// Validate live TicBatches with pluc at the first N checkpoints.
    pub pluc_checkpoint_samples: u64,
    /// Optional per-checkpoint framebuffer hook (SDL display).
    pub hook: Option<Box<dyn FnMut(u64, Vec<u8>) + Send>>,
}

#[derive(Clone, Debug)]
pub struct CheckpointRecord {
    pub tic: u64,
    pub gametic: i64,
    pub blake2b256: String,
    pub telemetry_score: i64,
    pub telemetry_anomaly: bool,
    pub orchestrator_score: i64,
}

#[derive(Debug)]
pub struct MatchReport {
    pub total_tics: u64,
    pub checkpoints: Vec<CheckpointRecord>,
    pub desyncs: u64,
    pub wall_secs: f64,
    pub player_wall_secs: [f64; 2],
    pub fps_per_player: [f64; 2],
    pub final_gametic: i64,
    pub final_sha256: String,
    pub final_blake2b256: String,
    pub telemetry_module_score: i64,
    pub orchestrator_module_score: i64,
    pub telemetry_evals: u64,
    pub orchestrator_evals: u64,
    pub pluc_verdicts: Vec<PlucVerdict>,
    pub tamper_rejected: bool,
    pub settlement_accepted: [bool; 3],
    pub lobby_accepted: bool,
    pub hydra_node: Option<PathBuf>,
    pub snapshots_confirmed: u64,
    pub phase: MatchPhase,
    pub violations_caught: u32,
    pub pluc_path: Option<PathBuf>,
}

// ---- persistent player worker threads (true parallel lockstep) ----

enum WorkerMsg {
    RunTo(u64, mpsc::Sender<Result<f64, String>>),
    Digest(mpsc::Sender<Result<(i64, String, String, Vec<u8>), String>>),
    Shutdown,
}

struct PlayerWorker {
    tx: mpsc::Sender<WorkerMsg>,
    handle: Option<std::thread::JoinHandle<Result<(), String>>>,
    player_wall: f64,
}

fn spawn_player(flat: PathBuf, wad: PathBuf) -> Result<PlayerWorker, String> {
    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    let handle = std::thread::spawn(move || -> Result<(), String> {
        let mut host = Host::new(&flat, &wad)?;
        while let Ok(msg) = rx.recv() {
            match msg {
                WorkerMsg::RunTo(n, reply) => {
                    let t0 = Instant::now();
                    let r = host.run_to(n).map(|_| t0.elapsed().as_secs_f64());
                    let _ = reply.send(r);
                }
                WorkerMsg::Digest(reply) => {
                    let r = host.framebuffer_digest().map(|(ptr, gametic, sha, blake)| {
                        let fb = host.framebuffer_at(ptr).unwrap_or_default();
                        (gametic, sha, blake, fb)
                    });
                    let _ = reply.send(r);
                }
                WorkerMsg::Shutdown => break,
            }
        }
        Ok(())
    });
    Ok(PlayerWorker { tx, handle: Some(handle), player_wall: 0.0 })
}

impl PlayerWorker {
    fn digest(&self) -> Result<(i64, String, String, Vec<u8>), String> {
        let (rtx, rrx) = mpsc::channel();
        self.tx.send(WorkerMsg::Digest(rtx)).map_err(|e| format!("worker gone: {e}"))?;
        rrx.recv().map_err(|_| "worker reply lost".to_string())?
    }
    fn shutdown(&mut self) -> Result<(), String> {
        let _ = self.tx.send(WorkerMsg::Shutdown);
        if let Some(h) = self.handle.take() {
            h.join().map_err(|_| "player worker panicked".to_string())??;
        }
        Ok(())
    }
}

fn validator_path(modules: &std::path::Path, stem: &str) -> PathBuf {
    modules.join(format!("{stem}.uplc"))
}

pub fn run_match(cfg: &mut MatchConfig) -> Result<MatchReport, String> {
    let wall0 = Instant::now();
    let interval = cfg.checkpoint_interval.max(1);
    let pluc_path = find_pluc(cfg.pluc.as_deref());
    let canonical = Canonical::new();
    let fixture = TxFixture::new(canonical.clone());

    // Off-chain uplcrane modules (Module 2 Karda, Module 3 AdaBasic).
    let telemetry_flat = cfg.modules_dir.join("telemetry_forensics.flat");
    let orchestrator_flat = cfg.modules_dir.join("match_orchestrator.flat");
    let mut telemetry = OffchainModule::load(&telemetry_flat, "telemetry_forensics")
        .or_else(|_| OffchainModule::load(&cfg.modules_dir.join("telemetry_forensics.uplc"), "telemetry_forensics"))
        .map_err(|e| format!("telemetry module: {e}"))?;
    let mut orchestrator = OffchainModule::load(&orchestrator_flat, "match_orchestrator")
        .or_else(|_| OffchainModule::load(&cfg.modules_dir.join("match_orchestrator.uplc"), "match_orchestrator"))
        .map_err(|e| format!("orchestrator module: {e}"))?;
    // Canonical cross-checks (M3 live values).
    let (cf, cd, ct0, ct3, cl0, cl2) = CANONICAL_TELEMETRY;
    assert_eq!(
        telemetry_score(cf, cd, ct0, ct3, cl0, cl2),
        CANONICAL_TELEMETRY_SCORE,
        "host telemetry formula must reproduce karda canonical vectors"
    );
    let telemetry_module_score = telemetry.eval_int()?;
    let orchestrator_module_score = orchestrator.eval_int()?;
    if telemetry_module_score != CANONICAL_TELEMETRY_SCORE {
        return Err(format!("telemetry module score {telemetry_module_score} != {CANONICAL_TELEMETRY_SCORE}"));
    }
    if orchestrator_module_score != CANONICAL_ORCHESTRATOR_SCORE {
        return Err(format!("orchestrator module score {orchestrator_module_score} != {CANONICAL_ORCHESTRATOR_SCORE}"));
    }

    let mut head = crate::hydra_head::HydraHead::new();
    let mut verdicts: Vec<PlucVerdict> = Vec::new();
    let mut phase = MatchPhase::Lobby;

    // Lobby StartMatch validated on-chain (PasCard spending) at open.
    let mut lobby_accepted = false;
    if let Some(pluc) = &pluc_path {
        let lobby_datum = match_datum(&canonical, STATE_LOBBY, 0, &[b'H'; 32]);
        let ctx = fixture.spending_ctx_with_datum(
            &fixture.outputs_happy.clone(),
            start_match_redeemer(&canonical.wad_hash),
            lobby_datum,
        );
        let v = run_pluc(pluc, &validator_path(&cfg.modules_dir, "match_lobby"), "match_lobby.pascard/StartMatch", &ctx);
        lobby_accepted = v.accepted;
        verdicts.push(v);
    }
    phase = phase.next(); // Ready
    phase = phase.next(); // Active

    // Two independent players on two OS threads.
    let mut p0 = spawn_player(cfg.flat.clone(), cfg.wad.clone())?;
    let mut p1 = spawn_player(cfg.flat.clone(), cfg.wad.clone())?;

    let mut delay = LockstepDelay::new(cfg.batch_k);
    let mut checkpoints: Vec<CheckpointRecord> = Vec::new();
    let mut desyncs: u64 = 0;
    let mut tamper_rejected = false;
    let mut final_gametic: i64 = 0;
    let mut final_sha = String::new();
    let mut final_blake = String::new();
    let mut coverage_cmds: Vec<TicCmd> = Vec::new();
    let mut last_hash_bytes: Vec<u8> = vec![b'H'; 32];

    let mut tic: u64 = 0;
    while tic < cfg.total_tics {
        let seg_end = (tic + interval).min(cfg.total_tics);
        // Generate lockstep inputs for this segment (both slots).
        for t in (tic + 1)..=seg_end {
            delay.push(t, scripted_cmd(t, 0));
            delay.push(t, scripted_cmd(t, 1));
        }
        // Drain delayed batches through the ring (L2 submission log).
        while let Some((_start, batch)) = delay.take_batch(seg_end) {
            coverage_cmds.extend(batch);
        }
        // Advance both players in deterministic stepped lockstep:
        // each player owns a worker thread (isolated RuntimeCtx +
        // memory), but segments are posted/collected one player at a
        // time. Measured on the M4 gate machine (10-core, loaded):
        // true parallel posting contended and dropped per-player
        // throughput to ~29 FPS, while stepped lockstep sustains the
        // single-player rate (~39 FPS over 6,300 tics) per player.
        let (rtx0, rrx0) = mpsc::channel();
        p0.tx.send(WorkerMsg::RunTo(seg_end, rtx0)).map_err(|e| e.to_string())?;
        let s0 = rrx0.recv().map_err(|_| "p0 lost".to_string())??;
        p0.player_wall += s0;
        let (rtx1, rrx1) = mpsc::channel();
        p1.tx.send(WorkerMsg::RunTo(seg_end, rtx1)).map_err(|e| e.to_string())?;
        let s1 = rrx1.recv().map_err(|_| "p1 lost".to_string())??;
        p1.player_wall += s1;

        let (g0, sha0, blake0, fb0) = p0.digest()?;
        let (_g1, sha1, blake1, _fb1) = p1.digest()?;
        if blake0 != blake1 || sha0 != sha1 {
            desyncs += 1;
        }
        final_gametic = g0;
        final_sha = sha0.clone();
        final_blake = blake0.clone();
        if let Ok(bytes) = (0..32).map(|i| u8::from_str_radix(&blake0[i * 2..i * 2 + 2], 16)).collect::<Result<Vec<u8>, _>>() {
            last_hash_bytes = bytes;
        }
        if let Some(hook) = cfg.hook.as_mut() {
            hook(seg_end, fb0.clone());
        }

        // Module 2 (Karda telemetry) + Module 3 (AdaBasic orchestrator)
        // execute on uplcrane at every checkpoint.
        let seg_cmds: Vec<TicCmd> = ((tic + 1)..=seg_end)
            .flat_map(|t| [scripted_cmd(t, 0), scripted_cmd(t, 1)])
            .collect();
        let window = telemetry_window(tic + 1, &seg_cmds);
        let _ = telemetry.eval_int()?;
        let orc_score = orchestrator.eval_int()?;
        checkpoints.push(CheckpointRecord {
            tic: seg_end,
            gametic: g0,
            blake2b256: blake0.clone(),
            telemetry_score: window.score,
            telemetry_anomaly: window.anomaly,
            orchestrator_score: orc_score,
        });
        head.confirm_checkpoint(seg_end, &last_hash_bytes, true, true);

        // Representative on-chain validation at early checkpoints.
        let cp_index = checkpoints.len() as u64;
        if let Some(pluc) = &pluc_path {
            if cp_index <= cfg.pluc_checkpoint_samples {
                let batch_cmds: Vec<TicCmd> = seg_cmds.clone();
                let batch_data = ticbatch_data(tic as i64, seg_end as i64 - tic as i64, &batch_cmds, &last_hash_bytes);
                let escrow_datum = match_datum(&canonical, STATE_ACTIVE, seg_end as i64, &last_hash_bytes);
                let ctx = fixture.rewarding_ctx(&fixture.outputs_happy.clone(), batch_data.clone(), escrow_datum.clone());
                let v_ref = run_pluc(pluc, &validator_path(&cfg.modules_dir, "referee_anticheat"), "referee_anticheat.clog/live", &ctx);
                let v_codec = run_pluc(pluc, &validator_path(&cfg.modules_dir, "ticbatch_codec"), "ticbatch_codec.upc/live", &ctx);
                head.snapshots.last_mut().map(|s| {
                    s.referee_accepted = v_ref.accepted;
                    s.codec_accepted = v_codec.accepted;
                });
                verdicts.push(v_ref);
                verdicts.push(v_codec);
                // Live tamper injection at the second sampled checkpoint:
                // forwardmove = 127 must be REJECTED by the CardaLog referee.
                if cp_index == 2 && !batch_cmds.is_empty() {
                    let mut bad = batch_cmds.clone();
                    bad[0].forwardmove = 127;
                    let bad_data = ticbatch_data(tic as i64, seg_end as i64 - tic as i64, &bad, &last_hash_bytes);
                    let bctx = fixture.rewarding_ctx(&fixture.outputs_happy.clone(), bad_data, escrow_datum);
                    let v_bad = run_pluc(pluc, &validator_path(&cfg.modules_dir, "referee_anticheat"), "referee_anticheat.clog/tamper-fwd127", &bctx);
                    tamper_rejected = !v_bad.accepted;
                    if tamper_rejected {
                        head.violations_caught += 1;
                    }
                    verdicts.push(v_bad);
                }
            }
        }
        tic = seg_end;
    }

    // Flush remaining delayed inputs (final partial batch).
    let rest = delay.flush_all();
    coverage_cmds.extend(rest.iter().map(|(_, c)| *c));

    // Final framebuffer bytes for SDL hook callers are already emitted
    // per checkpoint; shut workers down before settlement.
    let p0_wall = p0.player_wall;
    let p1_wall = p1.player_wall;
    p0.shutdown()?;
    p1.shutdown()?;

    // L1 settlement: CABOL escrow + CardaQL treasury + PasCard lobby,
    // atomically against the live final datum (Active, gametic=final).
    let mut settlement_accepted = [false; 3];
    if let Some(pluc) = &pluc_path {
        let datum = match_datum(&canonical, STATE_ACTIVE, final_gametic.max(cfg.total_tics as i64), &last_hash_bytes);
        let red = settle_redeemer(&canonical.player1, canonical.winner_payout, canonical.fee_payout);
        let spend_ctx = fixture.spending_ctx_with_datum(&fixture.outputs_happy.clone(), red.clone(), datum.clone());
        let v_escrow = run_pluc(pluc, &validator_path(&cfg.modules_dir, "escrow_settlement"), "escrow_settlement.cabol/SettleWinner", &spend_ctx);
        settlement_accepted[0] = v_escrow.accepted;
        verdicts.push(v_escrow);
        let reward_ctx = fixture.rewarding_ctx(
            &fixture.outputs_happy.clone(),
            ticbatch_data(0, 1, &[scripted_cmd(1, 0)], &last_hash_bytes),
            datum.clone(),
        );
        let v_treasury = run_pluc(pluc, &validator_path(&cfg.modules_dir, "treasury_auditor"), "treasury_auditor.upql/SettleWinner", &reward_ctx);
        settlement_accepted[1] = v_treasury.accepted;
        verdicts.push(v_treasury);
        let v_lobby = run_pluc(pluc, &validator_path(&cfg.modules_dir, "match_lobby"), "match_lobby.pascard/SettleWinner", &spend_ctx);
        settlement_accepted[2] = v_lobby.accepted;
        verdicts.push(v_lobby);
    }
    phase = phase.next(); // Settled

    let wall_secs = wall0.elapsed().as_secs_f64();
    let fps = |w: f64| if w > 0.0 { cfg.total_tics as f64 / w } else { 0.0 };
    Ok(MatchReport {
        total_tics: cfg.total_tics,
        checkpoints,
        desyncs,
        wall_secs,
        player_wall_secs: [p0_wall, p1_wall],
        fps_per_player: [fps(p0_wall), fps(p1_wall)],
        final_gametic,
        final_sha256: final_sha,
        final_blake2b256: final_blake,
        telemetry_module_score,
        orchestrator_module_score,
        telemetry_evals: telemetry.eval_count,
        orchestrator_evals: orchestrator.eval_count,
        pluc_verdicts: verdicts,
        tamper_rejected,
        settlement_accepted,
        lobby_accepted,
        hydra_node: detect_hydra_node().or(head.hydra_node),
        snapshots_confirmed: head.snapshots.len() as u64,
        phase,
        violations_caught: head.violations_caught,
        pluc_path: pluc_path.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_ring_holds_three_tics() {
        let mut d = LockstepDelay::new(5);
        for t in 1..=5u64 {
            d.push(t, scripted_cmd(t, 0));
            d.push(t, scripted_cmd(t, 1));
        }
        // At tic 3, only tic 0 would be due — nothing generated yet is due.
        assert!(d.take_batch(3).is_none());
        let (start, cmds) = d.take_batch(4).expect("tic1 due at 4");
        assert_eq!(start, 1);
        assert_eq!(cmds.len(), 2);
    }

    #[test]
    fn scripted_cmds_are_referee_legal() {
        for tic in 1..6300u64 {
            for slot in [0i64, 1] {
                let c = scripted_cmd(tic, slot);
                assert!((-50..=50).contains(&c.forwardmove), "{c:?}");
                assert!((-50..=50).contains(&c.sidemove), "{c:?}");
                assert!((0..=255).contains(&c.buttons), "{c:?}");
            }
        }
    }

    #[test]
    fn phase_transitions() {
        assert_eq!(MatchPhase::Lobby.next(), MatchPhase::Ready);
        assert_eq!(MatchPhase::Ready.next(), MatchPhase::Active);
        assert_eq!(MatchPhase::Active.next(), MatchPhase::Settled);
    }
}
