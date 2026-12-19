//! UPLC term builders and numeric helper terms.
//!
//! Representation contract (shared with `compile.rs`):
//! - wasm `i32` values: signed canonical `i32` range integers.
//! - wasm `i64` values: full `i64` range integers.
//! - wasm `f32` values: raw bits as unsigned `u32` range integers
//!   (the form the F32 builtins consume/produce).
//! - wasm `f64` values: raw bits as `i64` range integers.
//! - wasm `bool` results: integer `0`/`1` (converted from UPLC `Bool`).
//!
//! All terms use globally-unique *named* variables (`Names`); a final
//! De Bruijn resolution pass in `compile.rs` assigns indices.

use num_bigint::BigInt;
use uplcrane::ast::{Builtin, Constant, Term};

#[derive(Debug, Clone)]
pub struct Names(pub u32);

impl Names {
    pub fn new() -> Self {
        Self(0)
    }
    pub fn fresh(&mut self) -> String {
        self.0 += 1;
        format!("v{}", self.0)
    }
}

impl Default for Names {
    fn default() -> Self {
        Self::new()
    }
}

pub fn var(name: &str) -> Term {
    Term::Var(uplcrane::ast::Name {
        text: name.to_string(),
        index: 0,
    })
}

pub fn int(n: i64) -> Term {
    Term::Constant(Constant::Integer(BigInt::from(n)))
}

pub fn bigint(n: BigInt) -> Term {
    Term::Constant(Constant::Integer(n))
}

pub fn unit() -> Term {
    Term::Constant(Constant::Unit)
}

pub fn boolean(b: bool) -> Term {
    Term::Constant(Constant::Bool(b))
}

pub fn lam(param: &str, body: Term) -> Term {
    Term::Lam {
        param: param.to_string(),
        body: Box::new(body),
    }
}

pub fn app(f: Term, a: Term) -> Term {
    Term::Apply(Box::new(f), Box::new(a))
}

pub fn apps(f: Term, args: Vec<Term>) -> Term {
    args.into_iter().fold(f, |acc, a| app(acc, a))
}

pub fn b1(b: Builtin, a: Term) -> Term {
    app(Term::Builtin(b), a)
}

pub fn b2(b: Builtin, a: Term, c: Term) -> Term {
    app(b1(b, a), c)
}

pub fn b3(b: Builtin, a: Term, c: Term, d: Term) -> Term {
    app(b2(b, a, c), d)
}

pub fn delay(t: Term) -> Term {
    Term::Delay(Box::new(t))
}

pub fn force(t: Term) -> Term {
    Term::Force(Box::new(t))
}

/// `force ((force ifThenElse) cond (delay then) (delay else))` — the
/// exact shape `ir.rs` fuses into a native branch (the builtin head
/// itself is forced before application).
pub fn ifte(cond: Term, then_t: Term, else_t: Term) -> Term {
    force(apps(
        force(Term::Builtin(Builtin::IfThenElse)),
        vec![cond, delay(then_t), delay(else_t)],
    ))
}

/// Sequence effect terms (each evaluated for side effects, results
/// discarded) before `tail`.
pub fn seq(names: &mut Names, effects: Vec<Term>, tail: Term) -> Term {
    effects.into_iter().rev().fold(tail, |acc, e| {
        let d = names.fresh();
        app(lam(&d, acc), e)
    })
}

/// let-binding: `(lam name. body) value`.
pub fn let_(name: &str, value: Term, body: Term) -> Term {
    app(lam(name, body), value)
}

/// Combine several let bindings in order.
pub fn lets(names: &mut Names, binds: Vec<(String, Term)>, body: Term) -> Term {
    binds.into_iter().rev().fold(body, |acc, (n, v)| {
        let _ = names;
        let_( &n, v, acc)
    })
}

pub fn add(a: Term, b: Term) -> Term {
    b2(Builtin::AddInteger, a, b)
}
pub fn sub(a: Term, b: Term) -> Term {
    b2(Builtin::SubtractInteger, a, b)
}
pub fn mul(a: Term, b: Term) -> Term {
    b2(Builtin::MultiplyInteger, a, b)
}
pub fn div_floor(a: Term, b: Term) -> Term {
    b2(Builtin::DivideInteger, a, b)
}
pub fn quot(a: Term, b: Term) -> Term {
    b2(Builtin::QuotientInteger, a, b)
}
pub fn rem_trunc(a: Term, b: Term) -> Term {
    b2(Builtin::RemainderInteger, a, b)
}
pub fn mod_floor(a: Term, b: Term) -> Term {
    b2(Builtin::ModInteger, a, b)
}
pub fn eq_int(a: Term, b: Term) -> Term {
    b2(Builtin::EqualsInteger, a, b)
}
pub fn lt_int(a: Term, b: Term) -> Term {
    b2(Builtin::LessThanInteger, a, b)
}
pub fn le_int(a: Term, b: Term) -> Term {
    b2(Builtin::LessThanEqualsInteger, a, b)
}

/// Bool term -> integer 0/1.
pub fn bool01(b: Term) -> Term {
    ifte(b, int(1), int(0))
}

/// `x != 0` as Bool.
pub fn ne_zero(x: Term) -> Term {
    b2(Builtin::EqualsInteger, x, int(0))
}

/// Wrap an arbitrary integer into the signed i64 range.
pub fn wrap_i64(x: Term) -> Term {
    // ((x + 2^63) mod 2^64) - 2^63 ; ModInteger is floor-mod (positive
    // divisor => result in [0, 2^64)).
    let p63 = bigint(BigInt::from(1u64) << 63);
    let p64 = bigint(BigInt::from(1u64) << 64);
    sub(mod_floor(add(x, p63), p64), bigint(BigInt::from(1u64) << 63))
}

/// Unsigned 64-bit view of an i64-represented value: `x mod 2^64`.
pub fn u64_of(x: Term) -> Term {
    let p64 = bigint(BigInt::from(1u64) << 64);
    mod_floor(x, p64)
}

/// Unsigned 32-bit view of a signed-canonical i32 value.
pub fn u32_of(x: Term) -> Term {
    ifte(
        lt_int(x.clone(), int(0)),
        add(x.clone(), int(4294967296)),
        x,
    )
}

/// Wrap into signed i32 canonical range via the truncating I32Add.
pub fn wrap_i32(x: Term) -> Term {
    b2(Builtin::I32Add, x, int(0))
}

/// `2^k` for `k` a (small non-negative) integer term, modulo 2^64.
pub fn pow2(k: Term) -> Term {
    let p64 = bigint(BigInt::from(1u64) << 64);
    b3(Builtin::ExpModInteger, int(2), k, p64)
}

/// The SelfPass combinator application shape recognised by `ir.rs`
/// (`FuncKind::Loop`): `((lam s. s s) (lam self. lam a1... body)) inits...`.
/// `body` is built by `f(self_var, arg_vars)`; recursive calls are
/// [`self_call`] applications. Arity is at least 1 (unit padded).
pub fn uplc_loop(
    names: &mut Names,
    inits: Vec<Term>,
    f: impl FnOnce(&str, &[String]) -> Term,
) -> Term {
    let arity = inits.len().max(1);
    let self_name = names.fresh();
    let arg_vars: Vec<String> = (0..arity).map(|_| names.fresh()).collect();
    let body = f(&self_name, &arg_vars);
    let mut m = body;
    for a in arg_vars.iter().rev() {
        m = lam(a, m);
    }
    let m = lam(&self_name, m);
    let s2 = names.fresh();
    let comb = lam(&s2, app(var(&s2), var(&s2)));
    let mut init_args = inits;
    while init_args.len() < arity {
        init_args.push(unit());
    }
    apps(app(comb, m), init_args)
}

/// Saturated self-call for [`uplc_loop`] bodies: `self self args...`.
pub fn self_call(self_name: &str, args: Vec<Term>) -> Term {
    let mut v = vec![var(self_name), var(self_name)];
    v.extend(args);
    apps(v.remove(0), v)
}

/// floor(log2(u)) for unsigned `u`, or -1 when `u == 0`.
pub fn floor_log2_u(names: &mut Names, u: Term) -> Term {
    uplc_loop(names, vec![u, int(0)], |self_name, args| {
        let (n, e) = (var(&args[0]), var(&args[1]));
        ifte(
            lt_int(n.clone(), int(2)),
            ifte(
                eq_int(n, int(0)),
                int(-1),
                e,
            ),
            self_call(
                self_name,
                vec![div_floor(var(&args[0]), int(2)), add(var(&args[1]), int(1))],
            ),
        )
    })
}

/// Count trailing zeros of unsigned `u` (up to `bits`).
pub fn ctz_u(names: &mut Names, u: Term, bits: i64) -> Term {
    uplc_loop(names, vec![u, int(0)], |self_name, args| {
        let n = var(&args[0]);
        ifte(
            eq_int(n.clone(), int(0)),
            int(bits),
            ifte(
                eq_int(mod_floor(n.clone(), int(2)), int(1)),
                var(&args[1]),
                self_call(
                    self_name,
                    vec![div_floor(n, int(2)), add(var(&args[1]), int(1))],
                ),
            ),
        )
    })
}

/// Popcount via the ByteString bitwise builtins on the BE encoding.
pub fn popcnt_u(width_bytes: i64, u: Term) -> Term {
    let bs = b3(
        Builtin::IntegerToByteString,
        boolean(true),
        int(width_bytes),
        u,
    );
    b1(Builtin::CountSetBits, bs)
}

fn bytes_of(width_bytes: i64, u: Term) -> Term {
    b3(
        Builtin::IntegerToByteString,
        boolean(true),
        int(width_bytes),
        u,
    )
}

/// i64 `a & b` (also serves i32-sized values after widening).
pub fn i64_and(a: Term, b: Term) -> Term {
    wrap_i64(b2(
        Builtin::ByteStringToInteger,
        boolean(true),
        b3(
            Builtin::AndByteString,
            boolean(false),
            bytes_of(8, u64_of(a)),
            bytes_of(8, u64_of(b)),
        ),
    ))
}

pub fn i64_or(a: Term, b: Term) -> Term {
    wrap_i64(b2(
        Builtin::ByteStringToInteger,
        boolean(true),
        b3(
            Builtin::OrByteString,
            boolean(false),
            bytes_of(8, u64_of(a)),
            bytes_of(8, u64_of(b)),
        ),
    ))
}

pub fn i64_xor(a: Term, b: Term) -> Term {
    wrap_i64(b2(
        Builtin::ByteStringToInteger,
        boolean(true),
        b3(
            Builtin::XorByteString,
            boolean(false),
            bytes_of(8, u64_of(a)),
            bytes_of(8, u64_of(b)),
        ),
    ))
}

/// Sign-extend the low `bits` bits of `x` (already an integer term).
pub fn sign_extend(x: Term, bits: u32) -> Term {
    let modulus: BigInt = BigInt::from(1u64) << bits;
    let half = modulus.clone() >> 1;
    let m = names_mod(x, modulus.clone());
    ifte(
        lt_int(m.clone(), bigint(half)),
        m.clone(),
        sub(m, bigint(modulus)),
    )
}

fn names_mod(x: Term, m: BigInt) -> Term {
    mod_floor(x, bigint(m))
}

/// Shift count for i64 ops: `k & 63` (`k` is a signed-canonical i64 term).
pub fn shift64(k: Term) -> Term {
    mod_floor(k, int(64))
}

/// i64 shl: `wrap_i64(x * 2^(k&63))`.
pub fn i64_shl(x: Term, k: Term) -> Term {
    wrap_i64(mul(x, pow2(shift64(k))))
}

/// i64 shr_u.
pub fn i64_shr_u(x: Term, k: Term) -> Term {
    let p = pow2(shift64(k));
    div_floor(u64_of(x), p)
}

/// i64 shr_s: floor division by 2^(k&63) is arithmetic shift.
pub fn i64_shr_s(x: Term, k: Term) -> Term {
    let p = pow2(shift64(k));
    div_floor(x, p)
}

pub fn i64_rotl(x: Term, k: Term) -> Term {
    let kk = shift64(k);
    let back = sub(int(64), kk.clone());
    wrap_i64(add(i64_shl(x.clone(), kk.clone()), i64_shr_u(x.clone(), back)))
}

pub fn i64_rotr(x: Term, k: Term) -> Term {
    let kk = shift64(k);
    let back = sub(int(64), kk.clone());
    wrap_i64(add(i64_shr_u(x.clone(), kk.clone()), i64_shl(x, back)))
}

/// i32 rotl using the I32 builtins (counts masked by the builtins).
pub fn i32_rotl(x: Term, k: Term) -> Term {
    let kk = b2(Builtin::I32And, k.clone(), int(31));
    let back = b2(Builtin::I32Sub, int(32), kk.clone());
    b2(
        Builtin::I32Or,
        b2(Builtin::I32Shl, x.clone(), kk),
        b2(Builtin::I32ShrU, x, back),
    )
}

pub fn i32_rotr(x: Term, k: Term) -> Term {
    let kk = b2(Builtin::I32And, k.clone(), int(31));
    let back = b2(Builtin::I32Sub, int(32), kk.clone());
    b2(
        Builtin::I32Or,
        b2(Builtin::I32ShrU, x.clone(), kk),
        b2(Builtin::I32Shl, x, back),
    )
}

/// Unsigned comparisons on i32 values (`u32_of` views).
pub fn cmp_u32(op: &str, a: Term, b: Term) -> Term {
    let (x, y) = (u32_of(a), u32_of(b));
    match op {
        "lt" => bool01(lt_int(x, y)),
        "gt" => bool01(lt_int(y, x)),
        "le" => bool01(le_int(x, y)),
        "ge" => bool01(le_int(y, x)),
        _ => unreachable!(),
    }
}

/// Unsigned comparisons on i64 values (`u64_of` views).
pub fn cmp_u64(op: &str, a: Term, b: Term) -> Term {
    let (x, y) = (u64_of(a), u64_of(b));
    match op {
        "lt" => bool01(lt_int(x, y)),
        "gt" => bool01(lt_int(y, x)),
        "le" => bool01(le_int(x, y)),
        "ge" => bool01(le_int(y, x)),
        _ => unreachable!(),
    }
}

/// IEEE equality on bit patterns: bits equal, or both magnitudes zero
/// (+0/-0 compare equal; NaNs never equal).
fn float_eq(mag_mod: Term, a: Term, b: Term) -> Term {
    // mag_mod is 2^63 (f64) or 2^31 (f32): mod(x, mag_mod)==0 iff x is ±0.
    // Equal iff bit patterns match, or *both* operands are ±0 (+0==-0).
    let is_zero = |x: Term| eq_int(mod_floor(x, mag_mod.clone()), int(0));
    let both_zero = ifte(is_zero(a.clone()), is_zero(b.clone()), boolean(false));
    b2(Builtin::EqualsInteger, a, b).pipe_or(both_zero, boolean(false))
}

trait PipeOr {
    fn pipe_or(self, x: Term, y: Term) -> Term;
}
impl PipeOr for Term {
    fn pipe_or(self, x: Term, y: Term) -> Term {
        ifte(self, boolean(true), ifte(x, boolean(true), y))
    }
}

/// Float comparison returning Bool (`op` in eq/ne/lt/gt/le/ge). `lt` is
/// the native F64Lt/F32Lt on bits; NaN behavior follows IEEE/wasm.
pub fn float_cmp(is64: bool, op: &str, a: Term, b: Term) -> Term {
    let lt = |x: Term, y: Term| -> Term {
        if is64 {
            b2(Builtin::F64Lt, x, y)
        } else {
            b2(Builtin::F32Lt, x, y)
        }
    };
    let mag: Term = if is64 {
        bigint(BigInt::from(1u64) << 63)
    } else {
        bigint(BigInt::from(1u32) << 31)
    };
    let eq = float_eq(mag, a.clone(), b.clone());
    match op {
        "eq" => eq,
        "ne" => ifte(eq, boolean(false), boolean(true)),
        "lt" => lt(a, b),
        "gt" => lt(b, a),
        "le" => ifte(eq.clone(), boolean(true), lt(a, b)),
        "ge" => ifte(eq, boolean(true), lt(b, a)),
        _ => unreachable!(),
    }
}

/// f64 absolute value (clear sign bit).
pub fn f64_abs(x: Term) -> Term {
    let mag = bigint(BigInt::from(1u64) << 63);
    wrap_i64(mod_floor(u64_of(x), mag))
}

/// f64 negation (flip sign bit).
pub fn f64_neg(x: Term) -> Term {
    let p63 = bigint(BigInt::from(1u64) << 63);
    wrap_i64(mod_floor(add(u64_of(x), p63), bigint(BigInt::from(1u64) << 64)))
}

/// f32 absolute value: clear bit 31 (value is unsigned bits).
pub fn f32_abs(x: Term) -> Term {
    mod_floor(x, int(2147483648))
}

/// f32 negation: flip bit 31.
pub fn f32_neg(x: Term) -> Term {
    mod_floor(add(x, int(2147483648)), int(4294967296))
}

/// f64 copysign: magnitude of `a`, sign of `b`.
pub fn f64_copysign(a: Term, b: Term) -> Term {
    let p63 = bigint(BigInt::from(1u64) << 63);
    let mag = mod_floor(u64_of(a), p63.clone());
    let sign = div_floor(u64_of(b), p63);
    wrap_i64(add(mag, mul(sign, bigint(BigInt::from(1u64) << 63))))
}

pub fn f32_copysign(a: Term, b: Term) -> Term {
    let mag = mod_floor(a, int(2147483648));
    let sign = div_floor(b, int(2147483648));
    add(mag, mul(sign, int(2147483648)))
}

fn pow2c(k: u32) -> BigInt {
    BigInt::from(1u64) << k
}

/// Unsigned magnitude view for conversions: signed source -> |x| with sign
/// extracted separately by callers via lets.
fn mag_of(signed: bool, is_i32: bool, x: Term) -> Term {
    if !signed {
        if is_i32 {
            u32_of(x)
        } else {
            u64_of(x)
        }
    } else {
        ifte(lt_int(x.clone(), int(0)), sub(int(0), x.clone()), x)
    }
}

/// Integer -> float bits (f64 when `mant_bits==52`). Exact for all i32
/// sources; round-to-nearest-even beyond the mantissa width.
/// Result representation: f64 -> wrapped i64 bits, f32 -> unsigned bits.
pub fn int_to_float_bits(
    names: &mut Names,
    x: Term,
    signed: bool,
    is_i32: bool,
    mant_bits: u32,
) -> Term {
    let xv = names.fresh();
    let signv = names.fresh();
    let axv = names.fresh();
    let ev = names.fresh();
    let bias: i64 = if mant_bits == 52 { 1023 } else { 127 };
    let total_pow: BigInt = pow2c(if mant_bits == 52 { 63 } else { 31 });
    let mant_pow = pow2c(mant_bits);
    let sign_term = if signed {
        bool01(lt_int(var(&xv), int(0)))
    } else {
        int(0)
    };
    let ax = mag_of(signed, is_i32, var(&xv));
    let e = var(&ev);
    // Mantissa (with fraction) and exponent terms.
    let sh_left = sub(int(mant_bits as i64), e.clone());
    let m_left = mul(var(&axv), pow2(sh_left));
    let frac_left = sub(m_left, bigint(mant_pow.clone()));
    let sh = sub(e.clone(), int(mant_bits as i64));
    let p2sh = pow2(sh.clone());
    let q = div_floor(var(&axv), p2sh.clone());
    let rem = mod_floor(var(&axv), p2sh);
    let half = pow2(sub(sh.clone(), int(1)));
    let round_up = ifte(
        lt_int(half.clone(), rem.clone()),
        boolean(true),
        ifte(
            eq_int(rem, half.clone()),
            eq_int(mod_floor(q.clone(), int(2)), int(1)),
            boolean(false),
        ),
    );
    let q2 = ifte(round_up, add(q.clone(), int(1)), q);
    let carry = eq_int(q2.clone(), bigint(pow2c(mant_bits + 1)));
    let frac_right = sub(
        ifte(carry.clone(), div_floor(q2.clone(), int(2)), q2),
        bigint(mant_pow.clone()),
    );
    let exp_right = add(
        add(e.clone(), int(bias)),
        ifte(carry, int(1), int(0)),
    );
    let is_left = le_int(e.clone(), int(mant_bits as i64));
    let frac = ifte(is_left.clone(), frac_left, frac_right);
    let expf = ifte(is_left, add(e, int(bias)), exp_right);
    let bits = add(
        add(
            mul(var(&signv), bigint(total_pow)),
            mul(expf, bigint(mant_pow)),
        ),
        frac,
    );
    let result = if mant_bits == 52 { wrap_i64(bits) } else { bits };
    // zero -> +0.0 bits (result rep of 0 is 0 for both widths)
    let result = ifte(eq_int(var(&axv), int(0)), int(0), result);
    let body = let_(
        &xv,
        x,
        let_(
            &signv,
            sign_term,
            let_(
                &axv,
                ax,
                let_(&ev, floor_log2_u(names, var(&axv)), result),
            ),
        ),
    );
    body
}

/// Float bits -> integer with saturating or trapping semantics.
/// `out_bits` is 32 or 64; `signed` selects the output interpretation.
/// Output representation is the canonical signed range for the width.
pub fn float_to_int(
    names: &mut Names,
    xbits: Term,
    is64: bool,
    signed_out: bool,
    saturate: bool,
    out_bits: u32,
) -> Term {
    let (mant_bits, exp_bits): (u32, u32) = if is64 { (52, 11) } else { (23, 8) };
    let xv = names.fresh();
    let signv = names.fresh();
    let expv = names.fresh();
    let fracv = names.fresh();
    let ev = names.fresh();
    let mv = names.fresh();
    let vv = names.fresh();
    let bias: i64 = if is64 { 1023 } else { 127 };
    let exp_max: i64 = (1i64 << exp_bits) - 1;
    let sgn = || var(&signv);
    let v = || var(&vv);
    // Finite magnitude (lets-bound below).
    let finite: Term = if signed_out {
        let neg_lim = bigint(pow2c(out_bits - 1));
        let pos_lim = bigint(pow2c(out_bits - 1) - BigInt::from(1));
        let lim = ifte(eq_int(sgn(), int(1)), neg_lim, pos_lim);
        if saturate {
            let clamped = ifte(lt_int(lim.clone(), v()), lim, v());
            ifte(eq_int(sgn(), int(1)), sub(int(0), clamped.clone()), clamped)
        } else {
            ifte(
                lt_int(lim, v()),
                Term::Error,
                ifte(eq_int(sgn(), int(1)), sub(int(0), v()), v()),
            )
        }
    } else {
        let maxv = bigint(pow2c(out_bits) - BigInt::from(1));
        let body = if saturate {
            ifte(
                eq_int(sgn(), int(1)),
                int(0),
                ifte(lt_int(maxv.clone(), v()), maxv.clone(), v()),
            )
        } else {
            // Negative (sign=1) with nonzero magnitude traps; -0.x (v=0) is 0.
            ifte(
                eq_int(sgn(), int(1)),
                ifte(eq_int(v(), int(0)), v(), Term::Error),
                v(),
            )
        };
        let body = if saturate {
            body
        } else {
            ifte(lt_int(maxv.clone(), v()), Term::Error, body)
        };
        if out_bits == 32 {
            wrap_i32(body)
        } else {
            wrap_i64(body)
        }
    };
    let inf_result: Term = if signed_out {
        if saturate {
            let (mx, mn) = if out_bits == 32 {
                (int(i32::MAX as i64), int(i32::MIN as i64))
            } else {
                (int(i64::MAX), int(i64::MIN))
            };
            ifte(eq_int(sgn(), int(1)), mn, mx)
        } else {
            Term::Error
        }
    } else if saturate {
        let maxv = if out_bits == 32 {
            bigint(pow2c(32) - BigInt::from(1))
        } else {
            bigint(pow2c(64) - BigInt::from(1))
        };
        let raw = ifte(eq_int(sgn(), int(1)), int(0), maxv);
        if out_bits == 32 { wrap_i32(raw) } else { wrap_i64(raw) }
    } else {
        Term::Error
    };
    let nan_result: Term = if saturate { int(0) } else { Term::Error };
    let is_exp_max = eq_int(var(&expv), int(exp_max));
    let result = ifte(
        is_exp_max.clone(),
        ifte(
            eq_int(var(&fracv), int(0)),
            inf_result,
            nan_result,
        ),
        finite,
    );
    // Bindings, innermost last.
    let u = if is64 { u64_of(var(&xv)) } else { var(&xv) };
    let sign_pow = pow2c(if is64 { 63 } else { 31 });
    let sign_t = div_floor(u.clone(), bigint(sign_pow));
    let exp_t = mod_floor(
        div_floor(u.clone(), bigint(pow2c(mant_bits))),
        int((1i64 << exp_bits) as i64),
    );
    let frac_t = mod_floor(u, bigint(pow2c(mant_bits)));
    let e_t = sub(var(&expv), int(bias));
    let m_t = add(var(&fracv), bigint(pow2c(mant_bits)));
    let v_t = ifte(
        lt_int(var(&ev), int(0)),
        int(0),
        ifte(
            le_int(int(mant_bits as i64), var(&ev)),
            mul(var(&mv), pow2(sub(var(&ev), int(mant_bits as i64)))),
            div_floor(var(&mv), pow2(sub(int(mant_bits as i64), var(&ev)))),
        ),
    );
    let _ = ev.clone();
    let body = result;
    let body = let_(&vv, v_t, body);
    let body = let_(&mv, m_t, body);
    let body = let_(&ev, e_t, body);
    let body = let_(&fracv, frac_t, body);
    let body = let_(&expv, exp_t, body);
    let body = let_(&signv, sign_t, body);
    let_(&xv, xbits, body)
}

/// NaN test on float bits (Bool term).
pub fn float_is_nan(is64: bool, x: Term) -> Term {
    if is64 {
        let u = u64_of(x);
        let exp = mod_floor(div_floor(u.clone(), bigint(pow2c(52))), int(2048));
        let frac = mod_floor(u, bigint(pow2c(52)));
        ifte(
            eq_int(exp, int(2047)),
            ifte(eq_int(frac, int(0)), boolean(false), boolean(true)),
            boolean(false),
        )
    } else {
        let exp = mod_floor(div_floor(x.clone(), int(8388608)), int(256));
        let frac = mod_floor(x, int(8388608));
        ifte(
            eq_int(exp, int(255)),
            ifte(eq_int(frac, int(0)), boolean(false), boolean(true)),
            boolean(false),
        )
    }
}

fn float_signbit(is64: bool, x: Term) -> Term {
    if is64 {
        div_floor(u64_of(x), bigint(pow2c(63)))
    } else {
        div_floor(x, int(2147483648))
    }
}

/// wasm f64.min / f32.min (NaN propagates via an addition).
pub fn float_minmax(is64: bool, want_min: bool, a: Term, b: Term) -> Term {
    let add = |x: Term, y: Term| -> Term {
        if is64 {
            b2(Builtin::F64Add, x, y)
        } else {
            b2(Builtin::F32Add, x, y)
        }
    };
    let lt = |x: Term, y: Term| -> Term {
        if is64 {
            b2(Builtin::F64Lt, x, y)
        } else {
            b2(Builtin::F32Lt, x, y)
        }
    };
    let nan = ifte(
        float_is_nan(is64, a.clone()),
        boolean(true),
        float_is_nan(is64, b.clone()),
    );
    // Neither less-than: equal values (or ±0). min picks -0, max picks +0.
    let tie = if want_min {
        ifte(
            eq_int(float_signbit(is64, a.clone()), int(1)),
            a.clone(),
            b.clone(),
        )
    } else {
        ifte(
            eq_int(float_signbit(is64, a.clone()), int(1)),
            b.clone(),
            a.clone(),
        )
    };
    let core = ifte(
        lt(a.clone(), b.clone()),
        if want_min { a.clone() } else { b.clone() },
        ifte(lt(b.clone(), a.clone()), if want_min { b.clone() } else { a.clone() }, tie),
    );
    ifte(nan, add(a, b), core)
}

/// f32 -> f64 promotion (exact).
pub fn f32_promote_f64(names: &mut Names, x: Term) -> Term {
    let xv = names.fresh();
    let signv = names.fresh();
    let expv = names.fresh();
    let fracv = names.fresh();
    let u = var(&xv);
    let sign_t = div_floor(u.clone(), int(2147483648));
    let exp_t = mod_floor(div_floor(u.clone(), int(8388608)), int(256));
    let frac_t = mod_floor(u, int(8388608));
    let enc = |expf: Term, fracf: Term| -> Term {
        wrap_i64(add(
            add(
                mul(var(&signv), bigint(pow2c(63))),
                mul(expf, bigint(pow2c(52))),
            ),
            fracf,
        ))
    };
    let normal = enc(
        add(var(&expv), int(896)),
        mul(var(&fracv), bigint(BigInt::from(1u64) << 29)),
    );
    let special = enc(int(2047), mul(var(&fracv), bigint(BigInt::from(1u64) << 29)));
    // Subnormal: normalize (m, e) via loop until m >= 2^23.
    let mv = names.fresh();
    let ev = names.fresh();
    let subnormal = uplc_loop(
        names,
        vec![var(&fracv), int(-126)],
        |self_name, args| {
            let (m, _e) = (var(&args[0]), var(&args[1]));
            ifte(
                lt_int(m.clone(), int(8388608)),
                self_call(
                    self_name,
                    vec![mul(m, int(2)), sub(var(&args[1]), int(1))],
                ),
                enc(
                    add(var(&args[1]), int(1023)),
                    mul(sub(var(&args[0]), int(8388608)), bigint(BigInt::from(1u64) << 29)),
                ),
            )
        },
    );
    let _ = (mv, ev);
    let result = ifte(
        eq_int(var(&expv), int(255)),
        special,
        ifte(
            eq_int(var(&expv), int(0)),
            ifte(eq_int(var(&fracv), int(0)), enc(int(0), int(0)), subnormal),
            normal,
        ),
    );
    let result = let_(&fracv, frac_t, result);
    let result = let_(&expv, exp_t, result);
    let result = let_(&signv, sign_t, result);
    let_(&xv, x, result)
}

/// f64 -> f32 demotion (round-to-nearest-even; subnormal results handled,
/// tiny magnitudes below 2^-150 flush to zero).
pub fn f64_demote_f32(names: &mut Names, x: Term) -> Term {
    let xv = names.fresh();
    let signv = names.fresh();
    let expv = names.fresh();
    let fracv = names.fresh();
    let u = u64_of(var(&xv));
    let sign_t = div_floor(u.clone(), bigint(pow2c(63)));
    let exp_t = mod_floor(div_floor(u.clone(), bigint(pow2c(52))), int(2048));
    let frac_t = mod_floor(u, bigint(pow2c(52)));
    let sgn = || mul(var(&signv), int(2147483648));
    let enc = |expf: Term, fracf: Term| -> Term {
        add(add(sgn(), mul(expf, int(8388608))), fracf)
    };
    // Round 29-bit shift with RNE: q = frac>>29 (+round), rem, half=2^28.
    let q = div_floor(var(&fracv), bigint(BigInt::from(1u64) << 29));
    let rem = mod_floor(var(&fracv), bigint(BigInt::from(1u64) << 29));
    let round_up = ifte(
        lt_int(int(268435456), rem.clone()),
        boolean(true),
        ifte(
            b2(Builtin::EqualsInteger, rem, int(268435456)),
            eq_int(mod_floor(q.clone(), int(2)), int(1)),
            boolean(false),
        ),
    );
    let q2 = ifte(round_up, add(q.clone(), int(1)), q);
    // Normal result (e in [-126, 127]); additive encoding carries a
    // rounding overflow of frac into the exponent (255 == inf) correctly.
    let e = sub(var(&expv), int(1023));
    let normal = enc(add(e.clone(), int(127)), q2.clone());
    // Subnormal: m_full = frac + 2^52; shift right by (97 - e) with RNE,
    // guarded to e >= -150 (below that the result rounds to zero).
    let mfull = add(var(&fracv), bigint(pow2c(52)));
    let shr = sub(int(97), e.clone());
    let p2shr = pow2(shr.clone());
    let qs = div_floor(mfull.clone(), p2shr.clone());
    let rems = mod_floor(mfull, p2shr);
    let halfs = pow2(sub(shr.clone(), int(1)));
    let round_ups = ifte(
        lt_int(halfs.clone(), rems.clone()),
        boolean(true),
        ifte(
            eq_int(rems, halfs),
            eq_int(mod_floor(qs.clone(), int(2)), int(1)),
            boolean(false),
        ),
    );
    let qs2 = ifte(round_ups, add(qs.clone(), int(1)), qs);
    let subnormal = ifte(lt_int(e.clone(), int(-150)), sgn(), enc(int(0), qs2));
    // inf/NaN: exp field 255; NaN payload shifted, forced quiet-nonzero.
    let nan_frac = ifte(
        eq_int(q2.clone(), int(0)),
        int(4194304),
        q2.clone(),
    );
    let special = ifte(
        eq_int(var(&fracv), int(0)),
        enc(int(255), int(0)),
        enc(int(255), nan_frac),
    );
    let result = ifte(
        eq_int(var(&expv), int(2047)),
        special,
        ifte(
            eq_int(var(&expv), int(0)),
            sgn(),
            ifte(
                lt_int(e.clone(), int(-126)),
                subnormal,
                ifte(lt_int(int(127), e), enc(int(255), int(0)), normal),
            ),
        ),
    );
    let result = let_(&fracv, frac_t, result);
    let result = let_(&expv, exp_t, result);
    let result = let_(&signv, sign_t, result);
    let_(&xv, x, result)
}

/// Does `t` mention the named variable anywhere (shadowing ignored:
/// names are globally unique in generated terms)?
pub fn mentions(t: &Term, name: &str) -> bool {
    match t {
        Term::Var(n) => n.text == name,
        Term::Delay(i) | Term::Force(i) => mentions(i, name),
        Term::Lam { body, .. } => mentions(body, name),
        Term::Apply(f, a) => mentions(f, name) || mentions(a, name),
        Term::Constr { fields, .. } => fields.iter().any(|f| mentions(f, name)),
        Term::Case { scrutinee, branches } => {
            mentions(scrutinee, name) || branches.iter().any(|b| mentions(b, name))
        }
        _ => false,
    }
}

/// Simultaneous substitution of named variables (values are closed/var
/// terms; generated names are unique so no capture occurs).
pub fn subst(t: &Term, map: &[(String, Term)]) -> Term {
    match t {
        Term::Var(n) => {
            for (k, v) in map {
                if *k == n.text {
                    return v.clone();
                }
            }
            t.clone()
        }
        Term::Delay(i) => Term::Delay(Box::new(subst(i, map))),
        Term::Force(i) => Term::Force(Box::new(subst(i, map))),
        Term::Lam { param, body } => Term::Lam {
            param: param.clone(),
            body: Box::new(subst(body, map)),
        },
        Term::Apply(f, a) => Term::Apply(Box::new(subst(f, map)), Box::new(subst(a, map))),
        Term::Constr { tag, fields } => Term::Constr {
            tag: *tag,
            fields: fields.iter().map(|f| subst(f, map)).collect(),
        },
        Term::Case { scrutinee, branches } => Term::Case {
            scrutinee: Box::new(subst(scrutinee, map)),
            branches: branches.iter().map(|b| subst(b, map)).collect(),
        },
        other => other.clone(),
    }
}

fn spine<'a>(t: &'a Term) -> (&'a Term, Vec<&'a Term>) {
    let mut args = Vec::new();
    let mut cur = t;
    while let Term::Apply(f, a) = cur {
        args.push(a.as_ref());
        cur = f.as_ref();
    }
    args.reverse();
    (cur, args)
}

/// Total (non-trapping, effect-free) builtins whose applications may be
/// deferred without a freeze-let: re-evaluating them anywhere yields the
/// same value and no observable effect.
fn is_total(b: Builtin) -> bool {
    use Builtin::*;
    matches!(
        b,
        AddInteger
            | SubtractInteger
            | MultiplyInteger
            | EqualsInteger
            | LessThanInteger
            | LessThanEqualsInteger
            | I32Add
            | I32Sub
            | I32Mul
            | I32And
            | I32Or
            | I32Xor
            | I32Shl
            | I32ShrU
            | I32Sar
            | F32Add
            | F32Sub
            | F32Mul
            | F32Div
            | F32Lt
            | F64Add
            | F64Sub
            | F64Mul
            | F64Div
            | F64Lt
    )
}

/// Can this stack term be deferred (not frozen) safely? Pure terms over
/// already-frozen variables evaluate identically wherever placed.
pub fn pure_safe(t: &Term) -> bool {
    match t {
        Term::Var(_) | Term::Constant(_) | Term::Lam { .. } | Term::Builtin(_) => true,
        Term::Delay(i) => pure_safe(i),
        Term::Constr { fields, .. } => fields.iter().all(pure_safe),
        Term::Case { scrutinee, branches } => {
            pure_safe(scrutinee) && branches.iter().all(pure_safe)
        }
        Term::Force(i) => match i.as_ref() {
            Term::Delay(inner) => pure_safe(inner),
            other => {
                let (head, args) = spine(other);
                let head_is_ite = matches!(head, Term::Builtin(Builtin::IfThenElse))
                    || matches!(
                        head,
                        Term::Force(inner)
                            if matches!(inner.as_ref(), Term::Builtin(Builtin::IfThenElse))
                    );
                head_is_ite
                    && args.len() == 3
                    && pure_safe(args[0])
                    && matches!(args[1], Term::Delay(d) if pure_safe(d))
                    && matches!(args[2], Term::Delay(d) if pure_safe(d))
            }
        },
        Term::Apply(_, _) => {
            let (head, args) = spine(t);
            match head {
                Term::Builtin(b) => {
                    *b == Builtin::IfThenElse && args.len() == 3
                        || (is_total(*b) && args.iter().all(|a| pure_safe(a)))
                }
                Term::Lam { .. } => {
                    // Immediate application: peel min(lams, args).
                    let mut cur = head;
                    let mut n = 0;
                    while let Term::Lam { body, .. } = cur {
                        if n >= args.len() {
                            break;
                        }
                        cur = body.as_ref();
                        n += 1;
                    }
                    n == args.len()
                        && args.iter().all(|a| pure_safe(a))
                        && pure_safe(cur)
                }
                _ => false,
            }
        }
        Term::Error => false,
    }
}


