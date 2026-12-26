//! Tests for the UPLC -> WebAssembly backend (`wasm-backend` feature).
//!
//! These compile small programs to `.wasm` and assert the emitted
//! module shape (magic/version, required exports), and run focused semantic
//! regressions with Node. Full DOOM guest DEMO1 parity is covered by
//! `doom/web/bench_node.mjs`. Node must support WebAssembly tail calls.

#![cfg(feature = "wasm-backend")]

use uplcrane::{compile_program_to_wasm, parse_program};

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn compile_src(src: &str) -> Vec<u8> {
    let prog = parse_program(src).expect("parse");
    compile_program_to_wasm(&prog).expect("compile to wasm")
}

#[test]
fn emits_valid_module_with_guest_exports() {
    let wasm = compile_src("(program 1.0.0 (con integer 42))");
    assert!(wasm.len() > 8);
    assert_eq!(&wasm[0..4], b"\0asm", "wasm magic");
    assert_eq!(&wasm[4..8], [1, 0, 0, 0], "wasm version 1");
    for export in [
        "memory",
        "run_entry",
        "init",
        "tick",
        "fb_info",
        "arena_reset",
        "arena_watermark",
        "key_down",
        "key_up",
        "key_mask",
        "last_error",
        "sound_ptr",
        "init_net",
        "net_tick",
    ] {
        assert!(
            contains(&wasm, export.as_bytes()),
            "missing export {export}"
        );
    }
}

#[test]
fn compiles_case_and_arithmetic() {
    // Case branches with multi-arg lambdas exercise the CaseTarget
    // direct/curry paths; arithmetic exercises fixnum fast paths.
    let src = "(program 1.1.0 (lam p (case p \
        [(lam a (lam b [(builtin addInteger) a b])) \
         (lam a (lam b [(builtin multiplyInteger) a b])) \
         (lam a (lam b [(builtin subtractInteger) a b]))])))";
    let wasm = compile_src(src);
    assert_eq!(&wasm[0..4], b"\0asm");
}

#[test]
fn compiles_builtins_and_constr() {
    let src = "(program 1.1.0 (constr 0 (con integer 1) (con integer 2) (con integer 3)))";
    let wasm = compile_src(src);
    assert_eq!(&wasm[0..4], b"\0asm");
}

#[test]
fn compilation_is_deterministic() {
    let src = "(program 1.0.0 (lam x [(builtin addInteger) x (con integer 1)]))";
    let a = compile_src(src);
    let b = compile_src(src);
    assert_eq!(a, b);
}

#[test]
fn flat_roundtrip_compiles() {
    let prog = parse_program("(program 1.0.0 (lam x [(builtin addInteger) x (con integer 7)]))")
        .expect("parse");
    let flat = uplcrane::encode_program(&prog);
    let decoded = uplcrane::decode_program(&flat).expect("decode flat");
    let wasm = compile_program_to_wasm(&decoded).expect("compile to wasm");
    assert_eq!(&wasm[0..4], b"\0asm");
}

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use uplcrane::ast::Builtin;
use uplcrane::ir::{DirectCaseTarget, FuncKind, IrCaseBranch, IrExpr, IrFunc, IrModule, VarRef};

/// Execute the real emitted module. Keep failures bounded even if a lowering
/// regression turns a finite recursion into an infinite loop.
fn assert_node_result(ir: IrModule, expected: i64) {
    let wasm = uplcrane::compile_ir_to_wasm(&ir).expect("compile regression module");
    let script = r#"
const fs = require('node:fs');
const bytes = fs.readFileSync(0);
const instance = new WebAssembly.Instance(new WebAssembly.Module(bytes), {});
const actual = instance.exports.run_entry();
const expected = BigInt(process.argv[1]) * 2n; // fixnum representation
if (actual !== expected || instance.exports.last_error() !== 0) {
  throw new Error(`result=${actual} expected=${expected} error=${instance.exports.last_error()}`);
}
"#;
    let mut child = Command::new("node")
        .args(["-e", script, "--", &expected.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Node is required for wasm-backend execution regressions");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&wasm)
        .expect("write module to Node");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if child.try_wait().expect("poll Node").is_some() {
            break;
        }
        if Instant::now() >= deadline {
            child.kill().expect("stop timed-out Node");
            let output = child.wait_with_output().expect("collect timed-out Node");
            panic!(
                "Node regression exceeded 30 seconds: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().expect("collect Node output");
    assert!(
        output.status.success(),
        "Node failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn ir_func(id: u32, kind: FuncKind, env_len: u32, num_locals: u32, body: IrExpr) -> IrFunc {
    IrFunc {
        id,
        kind,
        param: matches!(kind, FuncKind::Closure).then_some(0),
        env_len,
        num_locals,
        body,
        readback: None,
    }
}

fn local(id: u32) -> IrExpr {
    IrExpr::Var(VarRef::Local(id))
}

fn binary(builtin: Builtin, a: IrExpr, b: IrExpr) -> IrExpr {
    IrExpr::SaturatedBuiltin {
        builtin,
        args: vec![a, b],
        steps: 0,
    }
}

fn recursion_module(use_continue: bool) -> IrModule {
    let decrement = binary(Builtin::SubtractInteger, local(0), IrExpr::Fixnum(1));
    let recur = if use_continue {
        IrExpr::LoopContinue {
            args: vec![decrement],
            steps: 0,
        }
    } else {
        // Loop(1) and Closure share (env, arg) -> value. Store the closure
        // before applying it so this specifically exercises call_indirect.
        IrExpr::Let {
            local: 1,
            rhs: Box::new(IrExpr::MakeClosure {
                func_id: 1,
                captures: vec![],
            }),
            body: Box::new(IrExpr::Apply {
                func: Box::new(local(1)),
                arg: Box::new(decrement),
            }),
            steps: 0,
        }
    };
    IrModule {
        entry: 0,
        constants: vec![],
        functions: vec![
            ir_func(
                0,
                FuncKind::Entry,
                0,
                0,
                IrExpr::CallLoop {
                    func_id: 1,
                    env_captures: vec![],
                    self_call: false,
                    args: vec![IrExpr::Fixnum(20_000)],
                    steps: 0,
                },
            ),
            ir_func(
                1,
                FuncKind::Loop(1),
                0,
                2,
                IrExpr::IfThenElse {
                    cond: Box::new(binary(Builtin::EqualsInteger, local(0), IrExpr::Fixnum(0))),
                    then_branch: Box::new(IrExpr::Fixnum(42)),
                    else_branch: Box::new(recur),
                    steps: 0,
                },
            ),
        ],
    }
}

#[test]
fn loop_body_preserves_indirect_tail_calls() {
    assert_node_result(recursion_module(false), 42);
}

#[test]
fn loop_continue_and_value_exit_still_work() {
    assert_node_result(recursion_module(true), 42);
}

#[test]
fn case_excess_fields_apply_an_ordinary_closure() {
    assert_node_result(
        IrModule {
            entry: 0,
            constants: vec![],
            functions: vec![
                ir_func(
                    0,
                    FuncKind::Entry,
                    0,
                    0,
                    IrExpr::Case {
                        scrutinee: Box::new(IrExpr::Constr {
                            tag: 0,
                            fields: vec![IrExpr::Fixnum(20), IrExpr::Fixnum(22)],
                        }),
                        branches: vec![IrCaseBranch {
                            direct: Some(DirectCaseTarget {
                                func_id: 1,
                                arity: 1,
                                captures: vec![],
                            }),
                            fallback: IrExpr::Error,
                        }],
                    },
                ),
                ir_func(
                    1,
                    FuncKind::CaseTarget(1),
                    0,
                    1,
                    IrExpr::MakeClosure {
                        func_id: 2,
                        captures: vec![VarRef::Local(0)],
                    },
                ),
                ir_func(
                    2,
                    FuncKind::Closure,
                    1,
                    1,
                    binary(Builtin::AddInteger, IrExpr::Var(VarRef::Env(0)), local(0)),
                ),
            ],
        },
        42,
    );
}

#[test]
fn case_partial_application_retains_its_target() {
    assert_node_result(
        IrModule {
            entry: 0,
            constants: vec![],
            functions: vec![
                ir_func(
                    0,
                    FuncKind::Entry,
                    0,
                    0,
                    IrExpr::Apply {
                        func: Box::new(IrExpr::Case {
                            scrutinee: Box::new(IrExpr::Constr {
                                tag: 0,
                                fields: vec![IrExpr::Fixnum(20)],
                            }),
                            branches: vec![IrCaseBranch {
                                direct: Some(DirectCaseTarget {
                                    func_id: 1,
                                    arity: 2,
                                    captures: vec![],
                                }),
                                fallback: IrExpr::MakeClosure {
                                    func_id: 2,
                                    captures: vec![],
                                },
                            }],
                        }),
                        arg: Box::new(IrExpr::Fixnum(22)),
                    },
                ),
                ir_func(
                    1,
                    FuncKind::CaseTarget(2),
                    0,
                    2,
                    binary(Builtin::AddInteger, local(0), local(1)),
                ),
                // Match the lowerer's curry stages, including the final direct
                // target reference, so planning must retain partial application.
                ir_func(
                    2,
                    FuncKind::Closure,
                    0,
                    1,
                    IrExpr::MakeClosure {
                        func_id: 3,
                        captures: vec![VarRef::Local(0)],
                    },
                ),
                ir_func(
                    3,
                    FuncKind::Closure,
                    1,
                    1,
                    IrExpr::CallCaseTarget {
                        func_id: 1,
                        env_captures: vec![],
                        arg_vars: vec![VarRef::Env(0), VarRef::Local(0)],
                    },
                ),
            ],
        },
        42,
    );
}

#[test]
fn negating_min_fixnum_promotes_before_checking_overflow() {
    let product = binary(
        Builtin::MultiplyInteger,
        IrExpr::Fixnum(-1),
        IrExpr::Fixnum(-(1i64 << 62)),
    );
    let body = binary(Builtin::SubtractInteger, product, IrExpr::Fixnum(1));
    assert_node_result(
        IrModule {
            entry: 0,
            constants: vec![],
            functions: vec![ir_func(0, FuncKind::Entry, 0, 0, body)],
        },
        (1i64 << 62) - 1,
    );
}

#[test]
fn bool_first_byte_string_builtins_decode_bool_args() {
    // Regression: the builtin slow path decoded Bool arguments
    // (IntegerToByteString/ByteStringToInteger's bigEndian,
    // And|Or|XorByteString's pad flag, WriteBits' bit) as integers
    // (`int_to_i64`), trapping `E_NOT_INT` on the Bool Val encoding
    // (VAL_TRUE=17 / VAL_FALSE=9). This fired in DOOM's automap the
    // first time IntegerToByteString ran. Round-trip big/little
    // endian and combine all three bitwise ops plus WriteBits into
    // one integer result:
    //   LE/BE round-trips of 4660: 4660 + 4660
    //   AND [0x12,0x34]&[0x00,0xFF] = 0x0034, OR = 0x12FF, XOR = 0x12CB
    //   WriteBits([0,0], [0,9], true) = [0x02,0x01] = 0x0201
    //   total = 9320 + 52 + 4863 + 4811 + 513 = 19559
    use uplcrane::ast::{Constant, Type};
    fn saturated(builtin: Builtin, args: Vec<IrExpr>) -> IrExpr {
        IrExpr::SaturatedBuiltin {
            builtin,
            args,
            steps: 0,
        }
    }
    let i2bs = |be: bool, v: i64| {
        saturated(
            Builtin::IntegerToByteString,
            vec![IrExpr::Bool(be), IrExpr::Fixnum(2), IrExpr::Fixnum(v)],
        )
    };
    let bs2i = |be: bool, bs: IrExpr| {
        saturated(Builtin::ByteStringToInteger, vec![IrExpr::Bool(be), bs])
    };
    let bitwise = |builtin: Builtin, pad: bool, a: IrExpr, b: IrExpr| {
        saturated(builtin, vec![IrExpr::Bool(pad), a, b])
    };
    let sum = |a: IrExpr, b: IrExpr| binary(Builtin::AddInteger, a, b);
    let body = sum(
        sum(
            sum(bs2i(false, i2bs(false, 4660)), bs2i(true, i2bs(true, 4660))),
            bs2i(
                true,
                bitwise(Builtin::AndByteString, false, i2bs(true, 4660), i2bs(true, 255)),
            ),
        ),
        sum(
            sum(
                bs2i(
                    true,
                    bitwise(Builtin::OrByteString, true, i2bs(true, 4660), i2bs(true, 255)),
                ),
                bs2i(
                    true,
                    bitwise(Builtin::XorByteString, false, i2bs(true, 4660), i2bs(true, 255)),
                ),
            ),
            bs2i(
                true,
                saturated(
                    Builtin::WriteBits,
                    vec![i2bs(true, 0), IrExpr::Const(0), IrExpr::Bool(true)],
                ),
            ),
        ),
    );
    assert_node_result(
        IrModule {
            entry: 0,
            constants: vec![Constant::ProtoList(
                Type::Integer,
                vec![Constant::Integer(0.into()), Constant::Integer(9.into())],
            )],
            functions: vec![ir_func(0, FuncKind::Entry, 0, 0, body)],
        },
        19559,
    );
}

/// Entry `Constr 0` with `n_fields` slots: the first three are unit
/// closures (init/tick/fb_info), slots 3/4 are 0 (absent key roots),
/// slot 5 (when present) is a closure returning fixnum 12345.
fn entry_module(n_fields: usize) -> IrModule {
    let unit_closure = || IrExpr::MakeClosure { func_id: 1, captures: vec![] };
    let mut fields: Vec<IrExpr> = vec![unit_closure(), unit_closure(), unit_closure()];
    if n_fields > 3 {
        fields.push(IrExpr::Fixnum(0));
        fields.push(IrExpr::Fixnum(0));
    }
    if n_fields > 5 {
        fields.push(IrExpr::MakeClosure { func_id: 2, captures: vec![] });
    }
    IrModule {
        entry: 0,
        constants: vec![],
        functions: vec![
            ir_func(
                0,
                FuncKind::Entry,
                0,
                0,
                IrExpr::Constr { tag: 0, fields },
            ),
            ir_func(1, FuncKind::Closure, 0, 1, IrExpr::Unit),
            ir_func(2, FuncKind::Closure, 0, 1, IrExpr::Fixnum(12345)),
        ],
    }
}

fn assert_node_sound(ir: IrModule, expected: i64) {
    let wasm = uplcrane::compile_ir_to_wasm(&ir).expect("compile sound module");
    let script = r#"
const fs = require('node:fs');
const bytes = fs.readFileSync(0);
const instance = new WebAssembly.Instance(new WebAssembly.Module(bytes), {});
const ex = instance.exports;
if (typeof ex.sound_ptr !== 'function') throw new Error('missing sound_ptr export');
ex.init(0, 0);
const actual = ex.sound_ptr();
const expected = Number(process.argv[1]);
if (actual !== expected || ex.last_error() !== 0) {
  throw new Error(`sound_ptr=${actual} expected=${expected} error=${ex.last_error()}`);
}
"#;
    let mut child = Command::new("node")
        .args(["-e", script, "--", &expected.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Node is required for wasm-backend execution regressions");
    child.stdin.take().unwrap().write_all(&wasm).expect("write module to Node");
    let output = child.wait_with_output().expect("collect Node output");
    assert!(
        output.status.success(),
        "Node sound regression failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn sound_ptr_returns_zero_for_legacy_three_field_entry() {
    // Older `.flat` guests have no field 5: sound_ptr() must be 0, never a trap.
    assert_node_sound(entry_module(3), 0);
}

#[test]
fn sound_ptr_returns_field5_closure_result() {
    assert_node_sound(entry_module(6), 12345);
}

#[test]
fn signed_word_wrap_preserves_fixnums_and_reduces_bigints() {
    use uplcrane::ast::Constant;
    let wrap = |x| {
        let sum = binary(Builtin::AddInteger, x, IrExpr::Const(0));
        let modulo = binary(Builtin::ModInteger, sum, IrExpr::Const(1));
        binary(Builtin::SubtractInteger, modulo, IrExpr::Const(2))
    };
    let body = binary(
        Builtin::AddInteger,
        wrap(IrExpr::Fixnum(-13)),
        wrap(IrExpr::Const(3)),
    );
    assert_node_result(
        IrModule {
            entry: 0,
            constants: vec![
                Constant::Integer((1u64 << 63).into()),
                Constant::Integer((1u128 << 64).into()),
                Constant::Integer((1u64 << 63).into()),
                Constant::Integer(((1u128 << 64) - 7).into()),
            ],
            functions: vec![ir_func(0, FuncKind::Entry, 0, 0, body)],
        },
        -20,
    );
}

/// Run a text UPLC program through the backend and assert the given
/// JS statements against its exports in Node.
fn assert_node_net(src: &str, assertions: &str) {
    let wasm = compile_src(src);
    let script = format!(
        r#"
const fs = require('node:fs');
const bytes = fs.readFileSync(0);
const instance = new WebAssembly.Instance(new WebAssembly.Module(bytes), {{}});
const ex = instance.exports;
if (typeof ex.init_net !== 'function') throw new Error('missing init_net export');
if (typeof ex.net_tick !== 'function') throw new Error('missing net_tick export');
{assertions}
if (ex.last_error() !== 0) throw new Error(`last_error=${{ex.last_error()}}`);
"#
    );
    let mut child = Command::new("node")
        .args(["-e", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Node is required for wasm-backend execution tests");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&wasm)
        .expect("write module to Node");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if child.try_wait().expect("poll Node").is_some() {
            break;
        }
        if Instant::now() >= deadline {
            child.kill().expect("stop timed out Node");
            let output = child.wait_with_output().expect("collect timed out Node");
            panic!(
                "net assertions timed out: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().expect("collect Node");
    assert!(
        output.status.success(),
        "net assertions failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn init_net_and_net_tick_apply_curried_fields_6_and_7() {
    // Full 8-field entry: init_net ignores its three args (unit),
    // net_tick returns tic + p0 + p1. init_net is called WITHOUT a
    // prior init() (standalone path installs the roots itself).
    let src = "(program 1.1.0 (constr 0 \
        (lam a (con integer 0)) \
        (lam a (con integer 0)) \
        (lam u (constr 0 (con integer 0) (con integer 0))) \
        (lam k (con integer 0)) \
        (lam k (con integer 0)) \
        (lam u (con integer 0)) \
        (lam a (lam b (lam c (con integer 0)))) \
        (lam t (lam p0 (lam p1 [(builtin addInteger) [(builtin addInteger) t p0] p1])))))";
    assert_node_net(
        src,
        r#"
const ir = ex.init_net(16, 100, 5);
if (ir !== 0) throw new Error(`init_net=${ir} expected=0`);
const s = ex.net_tick(10, 20, 12);
if (s !== 42) throw new Error(`net_tick=${s} expected=42`);
"#,
    );
}

#[test]
fn init_net_and_net_tick_are_noops_on_legacy_entries() {
    // Legacy 3-field entry (no optional slots): both net exports
    // must return 0 without trapping, and init() still works.
    let src = "(program 1.1.0 (constr 0 \
        (lam a (con integer 0)) \
        (lam a (con integer 0)) \
        (lam u (constr 0 (con integer 0) (con integer 0)))))";
    assert_node_net(
        src,
        r#"
if (ex.init_net(16, 100, 5) !== 0) throw new Error('init_net not noop');
if (ex.net_tick(1, 2, 3) !== 0) throw new Error('net_tick not noop');
ex.init(0, 0);
if (ex.net_tick(4, 5, 6) !== 0) throw new Error('net_tick not noop after init');
"#,
    );
}

/// Regression: generic force of a delay held in a local (the uplcc
/// `ifcont` early-return-guard pattern: `(force ifcont)` where
/// `ifcont` is a delayed continuation passed as a value) must pass
/// the delay's captures pointer (`obj + 16`). The generic-force
/// emission used the closure offset (`tagged + 13` = obj + 16 for
/// tag 3) for delays too (tag 5, so obj + 18), entering the delay
/// body with a misaligned env; its first integer use of the capture
/// then trapped `E_NOT_INT` (8). The non-tail path also passed
/// `call_indirect(TY_DELAY, 0)` with table/type indices swapped
/// (wasm-encoder takes `(table, type)`), which Node rejects at
/// validation. Covers both the non-tail (`emit_force_val`) and
/// tail (`emit_force_val_tail`) paths: the delay body adds 22 to
/// its captured 20.
fn generic_delay_force_module(tail: bool) -> IrModule {
    let forced = IrExpr::Force {
        expr: Box::new(local(1)),
    };
    let body = if tail {
        forced
    } else {
        binary(Builtin::AddInteger, forced, IrExpr::Fixnum(0))
    };
    IrModule {
        entry: 0,
        constants: vec![],
        functions: vec![
            ir_func(
                0,
                FuncKind::Entry,
                0,
                2,
                IrExpr::Let {
                    local: 0,
                    rhs: Box::new(IrExpr::Fixnum(20)),
                    body: Box::new(IrExpr::Let {
                        local: 1,
                        rhs: Box::new(IrExpr::MakeDelay {
                            func_id: 1,
                            captures: vec![VarRef::Local(0)],
                        }),
                        body: Box::new(body),
                        steps: 0,
                    }),
                    steps: 0,
                },
            ),
            ir_func(
                1,
                FuncKind::Delay,
                1,
                1,
                binary(
                    Builtin::AddInteger,
                    IrExpr::Var(VarRef::Env(0)),
                    IrExpr::Fixnum(22),
                ),
            ),
        ],
    }
}

#[test]
fn generic_delay_force_non_tail_carries_captures() {
    assert_node_result(generic_delay_force_module(false), 42);
}

#[test]
fn generic_delay_force_tail_carries_captures() {
    assert_node_result(generic_delay_force_module(true), 42);
}
