//! Off-chain `uplcrane` modules for Hydra DOOM M4: the Karda
//! telemetry-forensics and AdaBasic match-orchestrator programs
//! compiled by CABOL M3 to flat UPLC (uplcrane-v1-ext, with the
//! `ffiCall "abs"` foreign builtin) and executed natively in-process
//! on `LazyCompiledProgram`.
//!
//! Both M3 sources are closed programs (their checkpoint vectors are
//! baked in as constants), so evaluation returns the canonical score:
//! telemetry `16093`, orchestrator `3105` — the exact values asserted
//! live by CABOL M3's `test_hydra_doom_suite.ml` on uplcrane. The host
//! additionally derives a live SoA telemetry window per checkpoint
//! (see `match2p::TelemetryWindow`) and cross-checks the module
//! formula against the canonical vectors.

use std::path::Path;

use uplcrane::runtime::RuntimeCtx;
use uplcrane::{Constant, ExBudget, JitConfig, JitEngine, LazyCompiledProgram, OptLevel, OutputValue, lower_program};

/// Load a `.flat` (or `.uplc` text) off-chain module and compile it
/// once on the Lazy Tier-2 engine.
pub struct OffchainModule {
    lazy: LazyCompiledProgram,
    pub name: String,
    pub eval_count: u64,
}

impl OffchainModule {
    pub fn load(path: &Path, name: &str) -> Result<Self, String> {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
        let decoded = if path.extension().is_some_and(|x| x == "uplc") {
            let text = std::str::from_utf8(&bytes)
                .map_err(|e| format!("{}: not utf8 uplc text: {e}", path.display()))?;
            uplcrane::parse_program(text).map_err(|e| format!("uplc parse {}: {e:?}", path.display()))?
        } else {
            uplcrane::decode_program(&bytes)
                .map_err(|e| format!("flat decode {}: {e:?}", path.display()))?
        };
        let ir = lower_program(&decoded).map_err(|e| format!("IR lowering {name}: {e:?}"))?;
        let lazy = JitEngine::new()
            .map_err(|e| format!("JIT engine: {e}"))?
            .compile_lazy(
                ir,
                JitConfig { track_budget: false, capture_clif: false, opt_level: OptLevel::Speed },
            )
            .map_err(|e| format!("lazy compile {name}: {e}"))?;
        Ok(Self { lazy, name: name.to_string(), eval_count: 0 })
    }

    /// Evaluate the closed module in a fresh context; returns the
    /// integer result.
    pub fn eval_int(&mut self) -> Result<i64, String> {
        let mut ctx: RuntimeCtx = self.lazy.new_ctx(ExBudget::unlimited());
        let res = self.lazy.execute_in_ctx(&mut ctx, ExBudget::unlimited());
        self.eval_count += 1;
        match res.value {
            Ok(OutputValue::Constant(Constant::Integer(n))) => n
                .to_string()
                .parse::<i64>()
                .map_err(|e| format!("{}: integer out of i64 range: {e}", self.name)),
            other => Err(format!("{}: expected integer, got {other:?}", self.name)),
        }
    }
}

/// Pure-Rust mirror of `telemetry_forensics.karda`'s formula over a
/// SoA window `[f0..f3] frags, [d0..d3] deaths, t0/t3 angleturns,
/// l0/l2 latencies`:
/// `kd = Σ(fᵢ−dᵢ); score = kd*1000 + |t0|*100 + |t3|*10 + |l2−l0|`.
pub fn telemetry_score(frags: [i64; 4], deaths: [i64; 4], turn_first: i64, turn_last_delta: i64, lat_first: i64, lat_last: i64) -> i64 {
    let kd: i64 = (0..4).map(|i| frags[i] - deaths[i]).sum();
    (kd * 1000) + (turn_first.abs() * 100) + (turn_last_delta.abs() * 10) + (lat_last - lat_first).abs()
}

/// Canonical M3 karda constants (from `telemetry_forensics.karda`).
pub const CANONICAL_TELEMETRY: ([i64; 4], [i64; 4], i64, i64, i64, i64) =
    ([11, 7, 4, 9], [3, 5, 2, 6], 10, -9, 12, 15);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_telemetry_formula() {
        let (f, d, t0, t3, l0, l2) = CANONICAL_TELEMETRY;
        assert_eq!(telemetry_score(f, d, t0, t3, l0, l2), 16093);
    }
}
