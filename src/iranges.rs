//! Conservative returned-value integer ranges over [`crate::ir`].
//!
//! A fact describes a value only after its expression has completed: it never
//! licenses skipping evaluation or a trap. Shared by the WASM backend
//! (`wasm_backend`, which previously owned this analysis) and the Cranelift
//! Tier-2 JIT (`jit`), so both backends unbox exactly the same programs.

use num_traits::ToPrimitive;

use crate::ast::{Builtin, Constant};
use crate::ir::{FuncId, FuncKind, IrExpr, IrFunc, VarRef};
use crate::runtime::{MAX_FIXNUM, MIN_FIXNUM};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IntRange {
    pub lo: i64,
    pub hi: i64,
}

impl IntRange {
    pub const I32: Self = Self {
        lo: i32::MIN as i64,
        hi: i32::MAX as i64,
    };
    pub const U32: Self = Self {
        lo: 0,
        hi: u32::MAX as i64,
    };
    // Both signed C words and unsigned guest addresses, without truncation.
    pub const WORD: Self = Self {
        lo: i32::MIN as i64,
        hi: u32::MAX as i64,
    };
    pub fn contains(self, other: Self) -> bool {
        self.lo <= other.lo && self.hi >= other.hi
    }
    fn union(self, other: Self) -> Self {
        Self {
            lo: self.lo.min(other.lo),
            hi: self.hi.max(other.hi),
        }
    }
    pub fn product(self, other: Self) -> (i128, i128) {
        let values = [
            self.lo as i128 * other.lo as i128,
            self.lo as i128 * other.hi as i128,
            self.hi as i128 * other.lo as i128,
            self.hi as i128 * other.hi as i128,
        ];
        (*values.iter().min().unwrap(), *values.iter().max().unwrap())
    }
}

/// Range of an AST constant: fixnum-encoded integers only, exactly matching
/// the old `v & 1 == 0` test on the encoded value.
pub(crate) fn const_range(c: &Constant) -> Option<IntRange> {
    match c {
        Constant::Integer(n) => {
            let v = n.to_i64()?;
            (MIN_FIXNUM..=MAX_FIXNUM)
                .contains(&v)
                .then_some(IntRange { lo: v, hi: v })
        }
        _ => None,
    }
}

pub(crate) fn builtin_range(b: Builtin, args: &[Option<IntRange>]) -> Option<IntRange> {
    use Builtin::*;
    let range = match b {
        I32Add | I32Sub | I32Mul | I32And | I32Or | I32Xor | I32Shl | I32ShrU | I32Sar
        | I32DivS | I32DivU | I32RemS | I32RemU | FixedMul16 | FixedDiv16 | MemLoadI32 => {
            IntRange::I32
        }
        MemLoadU32 => IntRange::U32,
        MemLoadI8 => IntRange { lo: -128, hi: 127 },
        MemLoadU8 => IntRange { lo: 0, hi: 255 },
        MemLoadI16 => IntRange {
            lo: -32768,
            hi: 32767,
        },
        MemLoadU16 => IntRange { lo: 0, hi: 65535 },
        AddInteger | SubtractInteger | MultiplyInteger => {
            let [Some(a), Some(c)] = args else {
                return None;
            };
            let (lo, hi) = match b {
                AddInteger => (a.lo as i128 + c.lo as i128, a.hi as i128 + c.hi as i128),
                SubtractInteger => (a.lo as i128 - c.hi as i128, a.hi as i128 - c.lo as i128),
                _ => a.product(*c),
            };
            if lo < MIN_FIXNUM as i128 || hi > MAX_FIXNUM as i128 {
                return None;
            }
            IntRange {
                lo: lo as i64,
                hi: hi as i64,
            }
        }
        _ => return None,
    };
    // A nonnegative constant mask proves bounds even for an unknown integer.
    if b == I32And {
        for a in args.iter().flatten() {
            if a.lo == a.hi && a.lo >= 0 && a.hi <= i32::MAX as i64 {
                return Some(IntRange { lo: 0, hi: a.hi });
            }
        }
    }
    Some(range)
}

/// One creation-site capture for interprocedural environment propagation:
/// `target`'s `Env(slot)` is built from this value at one `MakeDelay`,
/// `MakeClosure`, `CallCaseTarget`, or `CallLoop` site.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SiteCapture {
    pub target: FuncId,
    pub slot: u32,
    pub range: Option<IntRange>,
}

/// Conservative whole-module summaries for interprocedural range flow:
/// * `fn_ret_ranges[f]` — the proven [`IntRange`] of every non-diverging
///   return path of `f` (`None` when any path is unknown or the function
///   never returns a value, e.g. always traps).
/// * `fn_env_ranges[f][i]` — the joined range of `Env(i)` inside `f` across
///   *every* creation site in the module (`None` when any site is unknown
///   or `f` has no creation sites).
#[derive(Clone, Debug, Default)]
pub(crate) struct ModuleSummaries {
    pub fn_ret_ranges: Vec<Option<IntRange>>,
    pub fn_env_ranges: Vec<Vec<Option<IntRange>>>,
    /// Self-passing Z-combinator wrappers: `zloop_wrapper_for[b]` is the
    /// 1-node wrapper `lam self -> MakeClosure(b, [self])` (a `Closure`
    /// with `param == Some(0)`, `env_len == 0`, and a `MakeClosure` body
    /// capturing exactly `[Local(0)]`), or `None` when no such wrapper
    /// exists. Lets the JIT turn tail `Apply(Apply(Env(0), Env(0)), next)`
    /// self-calls into a zero-allocation native loop with one entry guard.
    pub zloop_wrapper_for: Vec<Option<FuncId>>,
}

/// Find the self-passing wrapper for `body_id`: a 1-node `Closure` with
/// `param == Some(0)`, `env_len == 0`, whose body is exactly
/// `MakeClosure { func_id: body_id, captures: [Local(0)] }`.
pub(crate) fn zloop_wrapper_for_body(
    module: &crate::ir::IrModule,
    body_id: FuncId,
) -> Option<FuncId> {
    module.functions.iter().find_map(|f| {
        let is_wrapper = matches!(f.kind, FuncKind::Closure)
            && f.param == Some(0)
            && f.env_len == 0
            && matches!(&f.body, IrExpr::MakeClosure { func_id, captures }
                if *func_id == body_id && captures.as_slice() == [VarRef::Local(0)]);
        is_wrapper.then_some(f.id)
    })
}

/// Fixed-point interprocedural summary over [`crate::ir::IrModule`].
///
/// Starts fully pessimistic (`None` everywhere) and iterates: each round
/// analyzes every function with the current environment facts, collecting
/// return ranges and per-site capture ranges. A slot turns `Some` only when
/// *every* creation site proves a range (joined by hull); any unknown site
/// — or zero sites — keeps it `None`. A `Some` value is sticky unless a
/// later round disagrees, in which case the slot is poisoned back to `None`,
/// so the result is sound under any iteration order and always terminates.
pub(crate) fn module_summaries(module: &crate::ir::IrModule) -> ModuleSummaries {
    let n = module.functions.len();
    let mut ret = vec![None; n];
    let mut env: Vec<Vec<Option<IntRange>>> = module
        .functions
        .iter()
        .map(|f| vec![None; f.env_len as usize])
        .collect();
    for _ in 0..16 {
        let mut changed = false;
        // Per-round accumulation: (site count, poisoned, hull).
        let mut acc: Vec<Vec<(u32, bool, Option<IntRange>)>> = module
            .functions
            .iter()
            .map(|f| vec![(0, false, None); f.env_len as usize])
            .collect();
        for f in &module.functions {
            let idx = f.id as usize;
            if idx >= n {
                continue;
            }
            let (r, sites) = func_facts(f, &env[idx], &module.constants);
            if ret[idx] != r {
                if ret[idx].is_none() {
                    ret[idx] = r;
                } else {
                    ret[idx] = None;
                }
                changed = true;
            }
            for s in sites {
                let t = s.target as usize;
                if t >= n {
                    continue;
                }
                let Some(slot) = acc[t].get_mut(s.slot as usize) else {
                    continue;
                };
                slot.0 += 1;
                match s.range {
                    None => slot.1 = true,
                    Some(rr) => {
                        slot.2 = Some(match slot.2 {
                            None => rr,
                            Some(h) => h.union(rr),
                        });
                    }
                }
            }
        }
        for (t, slots) in acc.iter().enumerate() {
            for (s, (count, poisoned, hull)) in slots.iter().enumerate() {
                let joined = if *count == 0 || *poisoned {
                    None
                } else {
                    *hull
                };
                if env[t][s] != joined {
                    if env[t][s].is_none() {
                        env[t][s] = joined;
                    } else {
                        env[t][s] = None;
                    }
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    // One linear scan for self-passing wrappers (Z-combinator fixed-point
    // combinators): each `body_id` maps to its 1-node wrapper, if any.
    let mut wrappers: Vec<Option<FuncId>> = vec![None; n];
    for f in &module.functions {
        if !(matches!(f.kind, FuncKind::Closure) && f.param == Some(0) && f.env_len == 0) {
            continue;
        }
        if let IrExpr::MakeClosure { func_id, captures } = &f.body {
            if captures.as_slice() == [VarRef::Local(0)] {
                let t = *func_id as usize;
                if t < n && wrappers[t].is_none() {
                    wrappers[t] = Some(f.id);
                }
            }
        }
    }
    ModuleSummaries {
        fn_ret_ranges: ret,
        fn_env_ranges: env,
        zloop_wrapper_for: wrappers,
    }
}

/// Intraprocedural facts for one function under the given environment facts:
/// its return range plus every creation-site capture range, with locals
/// tracked flow-sensitively through `Let`s exactly as emission sees them.
fn func_facts(
    f: &IrFunc,
    env_facts: &[Option<IntRange>],
    constants: &[Constant],
) -> (Option<IntRange>, Vec<SiteCapture>) {
    let mut locals = vec![None; f.num_locals as usize];
    let mut sites = Vec::new();
    let r = analyze(
        &f.body,
        &mut locals,
        env_facts,
        constants,
        &mut |_| {},
        &mut sites,
    );
    (r, sites)
}

/// Resolve one capture `VarRef` to its range at the current program point.
fn capture_range(
    c: VarRef,
    locals: &[Option<IntRange>],
    env: &[Option<IntRange>],
) -> Option<IntRange> {
    match c {
        VarRef::Local(i) => locals.get(i as usize).copied().flatten(),
        VarRef::Env(s) => env.get(s as usize).copied().flatten(),
    }
}

/// Lexically scoped analysis, shared by emission and the loop invariant check.
/// The callback sees all backedges, including ones nested in builtin operands
/// or case fallbacks. Unknown calls/captures never acquire a numeric fact.
/// `env` holds the caller-proven fact per `Env` slot (`&[]` when unknown);
/// creation-site captures are reported into `sites`.
fn analyze(
    e: &IrExpr,
    locals: &mut [Option<IntRange>],
    env: &[Option<IntRange>],
    constants: &[Constant],
    backedge: &mut impl FnMut(&[Option<IntRange>]),
    sites: &mut Vec<SiteCapture>,
) -> Option<IntRange> {
    let mut visit = |e: &IrExpr, locals: &mut [Option<IntRange>], sites: &mut Vec<SiteCapture>| {
        analyze(e, locals, env, constants, backedge, sites)
    };
    match e {
        IrExpr::Fixnum(n) => Some(IntRange {
            lo: n.wrapping_shl(1) >> 1,
            hi: n.wrapping_shl(1) >> 1,
        }),
        IrExpr::Const(i) => constants.get(*i as usize).and_then(const_range),
        IrExpr::Var(VarRef::Local(i)) => locals.get(*i as usize).copied().flatten(),
        IrExpr::Var(VarRef::Env(s)) => env.get(*s as usize).copied().flatten(),
        IrExpr::MakeClosure { func_id, captures } | IrExpr::MakeDelay { func_id, captures } => {
            for (slot, c) in captures.iter().enumerate() {
                sites.push(SiteCapture {
                    target: *func_id,
                    slot: slot as u32,
                    range: capture_range(*c, locals, env),
                });
            }
            None
        }
        IrExpr::Let {
            local, rhs, body, ..
        } => {
            let r = visit(rhs, locals, sites);
            let old = std::mem::replace(&mut locals[*local as usize], r);
            let result = visit(body, locals, sites);
            locals[*local as usize] = old;
            result
        }
        IrExpr::AddSteps { inner, .. } => visit(inner, locals, sites),
        IrExpr::SaturatedBuiltin { builtin, args, .. } => {
            let ranges: Vec<_> = args.iter().map(|e| visit(e, locals, sites)).collect();
            builtin_range(*builtin, &ranges)
        }
        IrExpr::IfThenElse {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            visit(cond, locals, sites);
            let a = visit(then_branch, locals, sites);
            let b = visit(else_branch, locals, sites);
            // wasm2uplc's unsigned conversion, after its i32 producer.
            if let Some(x) = unsigned_source(cond, then_branch, else_branch) {
                if visit(x, locals, sites).is_some_and(|r| IntRange::I32.contains(r)) {
                    return Some(IntRange::U32);
                }
            }
            Some(a?.union(b?))
        }
        IrExpr::ChooseList {
            list,
            nil_branch,
            cons_branch,
            ..
        } => {
            visit(list, locals, sites);
            let a = visit(nil_branch, locals, sites);
            let b = visit(cons_branch, locals, sites);
            Some(a?.union(b?))
        }
        IrExpr::Apply { func, arg } => {
            visit(func, locals, sites);
            visit(arg, locals, sites);
            None
        }
        IrExpr::Force { expr } => {
            visit(expr, locals, sites);
            None
        }
        IrExpr::Constr { fields, .. } => {
            for f in fields {
                visit(f, locals, sites);
            }
            None
        }
        IrExpr::CallLoop {
            func_id,
            env_captures,
            args,
            ..
        } => {
            for (slot, c) in env_captures.iter().enumerate() {
                sites.push(SiteCapture {
                    target: *func_id,
                    slot: slot as u32,
                    range: capture_range(*c, locals, env),
                });
            }
            for a in args {
                visit(a, locals, sites);
            }
            None
        }
        IrExpr::CallCaseTarget {
            func_id,
            env_captures,
            ..
        } => {
            for (slot, c) in env_captures.iter().enumerate() {
                sites.push(SiteCapture {
                    target: *func_id,
                    slot: slot as u32,
                    range: capture_range(*c, locals, env),
                });
            }
            None
        }
        IrExpr::Case {
            scrutinee,
            branches,
        } => {
            visit(scrutinee, locals, sites);
            for b in branches {
                if let Some(direct) = &b.direct {
                    for (slot, c) in direct.captures.iter().enumerate() {
                        sites.push(SiteCapture {
                            target: direct.func_id,
                            slot: slot as u32,
                            range: capture_range(*c, locals, env),
                        });
                    }
                }
                visit(&b.fallback, locals, sites);
            }
            None
        }
        IrExpr::InlineCase {
            scrutinee,
            branches,
        } => {
            visit(scrutinee, locals, sites);
            for b in branches {
                let saved: Vec<_> = b
                    .field_locals
                    .iter()
                    .map(|&i| (i, std::mem::replace(&mut locals[i as usize], None)))
                    .collect();
                visit(&b.body, locals, sites);
                for (i, old) in saved {
                    locals[i as usize] = old;
                }
                if let Some(f) = &b.fallback {
                    visit(f, locals, sites);
                }
            }
            None
        }
        IrExpr::LoopContinue { args, .. } => {
            let ranges: Vec<_> = args.iter().map(|a| visit(a, locals, sites)).collect();
            backedge(&ranges);
            None
        }
        _ => None,
    }
}

pub(crate) fn value_range(
    e: &IrExpr,
    locals: &mut [Option<IntRange>],
    env: &[Option<IntRange>],
    constants: &[Constant],
) -> Option<IntRange> {
    let mut sites = Vec::new();
    analyze(e, locals, env, constants, &mut |_| {}, &mut sites)
}

/// Greatest fixed point within WORD: an entry guard establishes these facts;
/// every backedge must preserve them. Dropping one candidate can invalidate
/// another, so repeat until stable. No iteration creates or widens a proof.
pub(crate) fn loop_invariants(
    f: &IrFunc,
    arity: usize,
    constants: &[Constant],
) -> Vec<Option<IntRange>> {
    let mut params = vec![Some(IntRange::WORD); arity];
    loop {
        let mut locals = vec![None; f.num_locals as usize];
        locals[..arity].copy_from_slice(&params);
        let mut next = params.clone();
        let mut seen = false;
        let mut sites = Vec::new();
        analyze(
            &f.body,
            &mut locals,
            &[],
            constants,
            &mut |args| {
                seen = true;
                for (i, r) in next.iter_mut().enumerate() {
                    if !args
                        .get(i)
                        .copied()
                        .flatten()
                        .is_some_and(|a| IntRange::WORD.contains(a))
                    {
                        *r = None;
                    }
                }
            },
            &mut sites,
        );
        if !seen {
            return vec![None; arity];
        }
        if next == params {
            return next;
        }
        params = next;
    }
}

/// Recognize wasm2uplc's unsigned conversion: `x < 0 ? x + 2^32 : x`.
pub(crate) fn unsigned_source<'a>(
    cond: &'a IrExpr,
    yes: &'a IrExpr,
    no: &'a IrExpr,
) -> Option<&'a IrExpr> {
    fn pure(e: &IrExpr) -> bool {
        match e {
            IrExpr::Var(_) | IrExpr::Fixnum(_) => true,
            IrExpr::SaturatedBuiltin {
                builtin:
                    Builtin::I32Add | Builtin::I32Sub | Builtin::I32Shl | Builtin::I32Mul
                    | Builtin::I32And | Builtin::I32Or | Builtin::I32Xor | Builtin::I32ShrU
                    | Builtin::I32Sar,
                args,
                ..
            } => args.iter().all(pure),
            _ => false,
        }
    }
    let IrExpr::SaturatedBuiltin {
        builtin: Builtin::LessThanInteger,
        args,
        ..
    } = cond
    else {
        return None;
    };
    let [x, IrExpr::Fixnum(0)] = args.as_slice() else {
        return None;
    };
    let IrExpr::SaturatedBuiltin {
        builtin: Builtin::AddInteger,
        args,
        ..
    } = yes
    else {
        return None;
    };
    let [y, IrExpr::Fixnum(4294967296)] = args.as_slice() else {
        return None;
    };
    (pure(x) && x == no && x == y).then_some(x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Builtin;
    use crate::ir::{FuncKind, IrModule};

    fn delay_func(id: u32, env_len: u32, num_locals: u32, body: IrExpr) -> IrFunc {
        IrFunc {
            id,
            kind: FuncKind::Delay,
            param: None,
            env_len,
            num_locals,
            body,
            readback: None,
        }
    }

    fn entry_func(id: u32, num_locals: u32, body: IrExpr) -> IrFunc {
        IrFunc {
            id,
            kind: FuncKind::Entry,
            param: None,
            env_len: 0,
            num_locals,
            body,
            readback: None,
        }
    }

    /// `MemLoadU8` over a proven address returns `[0, 255]`.
    #[test]
    fn ret_range_memload_u8() {
        let addr = IrExpr::AddSteps {
            steps: 5,
            inner: Box::new(IrExpr::SaturatedBuiltin {
                builtin: Builtin::AddInteger,
                args: vec![IrExpr::Fixnum(1000), IrExpr::Fixnum(20)],
                steps: 5,
            }),
        };
        let body = IrExpr::SaturatedBuiltin {
            builtin: Builtin::MemLoadU8,
            args: vec![addr],
            steps: 3,
        };
        let f = delay_func(0, 0, 0, body);
        let module = IrModule {
            functions: vec![f],
            entry: 0,
            constants: vec![],
        };
        let s = module_summaries(&module);
        assert_eq!(
            s.fn_ret_ranges[0],
            Some(IntRange { lo: 0, hi: 255 })
        );
    }

    /// A delay capturing only proven fixnums gets a proven `Env` fact, which
    /// in turn proves its arithmetic (the `snes*` pointer pattern).
    #[test]
    fn env_range_single_proven_site() {
        // fn1(env0): AddInteger(Env0, 20) — proven iff Env0 is proven.
        let fn1 = delay_func(
            1,
            1,
            0,
            IrExpr::SaturatedBuiltin {
                builtin: Builtin::AddInteger,
                args: vec![
                    IrExpr::Var(VarRef::Env(0)),
                    IrExpr::Fixnum(20),
                ],
                steps: 5,
            },
        );
        // fn0: let d = delay1[Fixnum(1000)] in force d
        let mk = IrExpr::Let {
            local: 0,
            rhs: Box::new(IrExpr::MakeDelay {
                func_id: 1,
                captures: vec![VarRef::Local(1)],
            }),
            body: Box::new(IrExpr::Force {
                expr: Box::new(IrExpr::Var(VarRef::Local(0))),
            }),
            steps: 3,
        };
        let fn0 = entry_func(
            0,
            2,
            IrExpr::Let {
                local: 1,
                rhs: Box::new(IrExpr::Fixnum(1000)),
                body: Box::new(mk),
                steps: 3,
            },
        );
        let module = IrModule {
            functions: vec![fn0, fn1],
            entry: 0,
            constants: vec![],
        };
        let s = module_summaries(&module);
        assert_eq!(s.fn_env_ranges[1], vec![Some(IntRange { lo: 1000, hi: 1000 })]);
        // AddInteger([1000,1000], [20,20]) = [1020,1020].
        assert_eq!(
            s.fn_ret_ranges[1],
            Some(IntRange { lo: 1020, hi: 1020 })
        );
    }

    /// Mixed known/unknown capture sites stay `None` (fail closed).
    #[test]
    fn env_range_mixed_sites_stays_unknown() {
        let fn1 = delay_func(
            1,
            1,
            0,
            IrExpr::Var(VarRef::Env(0)),
        );
        // Site A captures a proven fixnum; site B captures an unknown env.
        let site_a = IrExpr::MakeDelay {
            func_id: 1,
            captures: vec![VarRef::Local(1)],
        };
        let site_b = IrExpr::MakeDelay {
            func_id: 1,
            captures: vec![VarRef::Env(0)],
        };
        let branches = IrExpr::IfThenElse {
            cond: Box::new(IrExpr::Fixnum(1)),
            then_branch: Box::new(site_a),
            else_branch: Box::new(site_b),
            steps: 13,
        };
        let fn0 = IrFunc {
            id: 0,
            kind: FuncKind::Closure,
            param: Some(0),
            env_len: 1,
            num_locals: 2,
            body: IrExpr::Let {
                local: 1,
                rhs: Box::new(IrExpr::Fixnum(7)),
                body: Box::new(branches),
                steps: 3,
            },
            readback: None,
        };
        let module = IrModule {
            functions: vec![fn0, fn1],
            entry: 0,
            constants: vec![],
        };
        let s = module_summaries(&module);
        assert_eq!(s.fn_env_ranges[1], vec![None]);
        assert_eq!(s.fn_ret_ranges[1], None);
    }

    /// A function with zero creation sites keeps `None` env facts.
    #[test]
    fn env_range_no_sites_stays_unknown() {
        let fn1 = delay_func(1, 1, 0, IrExpr::Var(VarRef::Env(0)));
        let fn0 = entry_func(0, 0, IrExpr::Fixnum(1));
        let module = IrModule {
            functions: vec![fn0, fn1],
            entry: 0,
            constants: vec![],
        };
        let s = module_summaries(&module);
        assert_eq!(s.fn_env_ranges[1], vec![None]);
    }

    /// `I32Add` over proven operands returns `IntRange::I32`, and a `Fixnum`
    /// literal has a singleton range.
    #[test]
    fn ret_range_i32_and_fixnum() {
        let body = IrExpr::SaturatedBuiltin {
            builtin: Builtin::I32Add,
            args: vec![IrExpr::Fixnum(2), IrExpr::Fixnum(0)],
            steps: 5,
        };
        let f = delay_func(0, 0, 0, body);
        let module = IrModule {
            functions: vec![f],
            entry: 0,
            constants: vec![],
        };
        let s = module_summaries(&module);
        assert_eq!(s.fn_ret_ranges[0], Some(IntRange::I32));
    }
}
