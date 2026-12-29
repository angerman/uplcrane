//! Conservative returned-value integer ranges over [`crate::ir`].
//!
//! A fact describes a value only after its expression has completed: it never
//! licenses skipping evaluation or a trap. Shared by the WASM backend
//! (`wasm_backend`, which previously owned this analysis) and the Cranelift
//! Tier-2 JIT (`jit`), so both backends unbox exactly the same programs.

use num_traits::ToPrimitive;

use crate::ast::{Builtin, Constant};
use crate::ir::{IrExpr, IrFunc, VarRef};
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

/// Lexically scoped analysis, shared by emission and the loop invariant check.
/// The callback sees all backedges, including ones nested in builtin operands
/// or case fallbacks. Unknown calls/captures never acquire a numeric fact.
fn analyze(
    e: &IrExpr,
    locals: &mut [Option<IntRange>],
    constants: &[Constant],
    backedge: &mut impl FnMut(&[Option<IntRange>]),
) -> Option<IntRange> {
    let mut visit =
        |e: &IrExpr, locals: &mut [Option<IntRange>]| analyze(e, locals, constants, backedge);
    match e {
        IrExpr::Fixnum(n) => Some(IntRange {
            lo: n.wrapping_shl(1) >> 1,
            hi: n.wrapping_shl(1) >> 1,
        }),
        IrExpr::Const(i) => constants.get(*i as usize).and_then(const_range),
        IrExpr::Var(VarRef::Local(i)) => locals[*i as usize],
        IrExpr::Let {
            local, rhs, body, ..
        } => {
            let r = visit(rhs, locals);
            let old = std::mem::replace(&mut locals[*local as usize], r);
            let result = visit(body, locals);
            locals[*local as usize] = old;
            result
        }
        IrExpr::AddSteps { inner, .. } => visit(inner, locals),
        IrExpr::SaturatedBuiltin { builtin, args, .. } => {
            let ranges: Vec<_> = args.iter().map(|e| visit(e, locals)).collect();
            builtin_range(*builtin, &ranges)
        }
        IrExpr::IfThenElse {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            visit(cond, locals);
            let a = visit(then_branch, locals);
            let b = visit(else_branch, locals);
            // wasm2uplc's unsigned conversion, after its i32 producer.
            if let Some(x) = unsigned_source(cond, then_branch, else_branch) {
                if visit(x, locals).is_some_and(|r| IntRange::I32.contains(r)) {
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
            visit(list, locals);
            let a = visit(nil_branch, locals);
            let b = visit(cons_branch, locals);
            Some(a?.union(b?))
        }
        IrExpr::Apply { func, arg } => {
            visit(func, locals);
            visit(arg, locals);
            None
        }
        IrExpr::Force { expr } => {
            visit(expr, locals);
            None
        }
        IrExpr::Constr { fields, .. } => {
            for f in fields {
                visit(f, locals);
            }
            None
        }
        IrExpr::Case {
            scrutinee,
            branches,
        } => {
            visit(scrutinee, locals);
            for b in branches {
                visit(&b.fallback, locals);
            }
            None
        }
        IrExpr::InlineCase {
            scrutinee,
            branches,
        } => {
            visit(scrutinee, locals);
            for b in branches {
                let saved: Vec<_> = b
                    .field_locals
                    .iter()
                    .map(|&i| (i, std::mem::replace(&mut locals[i as usize], None)))
                    .collect();
                visit(&b.body, locals);
                for (i, old) in saved {
                    locals[i as usize] = old;
                }
                if let Some(f) = &b.fallback {
                    visit(f, locals);
                }
            }
            None
        }
        IrExpr::CallLoop { args, .. } => {
            for a in args {
                visit(a, locals);
            }
            None
        }
        IrExpr::LoopContinue { args, .. } => {
            let ranges: Vec<_> = args.iter().map(|a| visit(a, locals)).collect();
            backedge(&ranges);
            None
        }
        _ => None,
    }
}

pub(crate) fn value_range(
    e: &IrExpr,
    locals: &mut [Option<IntRange>],
    constants: &[Constant],
) -> Option<IntRange> {
    analyze(e, locals, constants, &mut |_| {})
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
        analyze(&f.body, &mut locals, constants, &mut |args| {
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
        });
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
