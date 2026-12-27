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

#[test]
fn standard_function_names_decode_and_appear_in_v8_profiles() {
    let wasm = uplcrane::compile_ir_to_wasm(&recursion_module(true)).unwrap();
    let dir = std::path::Path::new("/tmp/wasm_unbox_bench");
    std::fs::create_dir_all(dir).unwrap();
    let profile = format!("name-test-{}.cpuprofile", std::process::id());
    let script = r#"
const fs = require('node:fs');
const bytes = fs.readFileSync(0);
if (!WebAssembly.validate(bytes)) throw Error('invalid module');
const mod = new WebAssembly.Module(bytes);
const sections = WebAssembly.Module.customSections(mod, 'name');
if (sections.length !== 1) throw Error('expected one name section');
const data = new Uint8Array(sections[0]);
let p = 0;
function leb() {
  let n = 0, s = 0, b;
  do { b = data[p++]; n += (b & 127) * 2**s; s += 7; } while (b & 128);
  return n;
}
if (data[p++] !== 1) throw Error('expected function names');
const size = leb(), end = p + size, count = leb(), names = new Map();
let previous = -1;
for (let i = 0; i < count; i++) {
  const index = leb(), length = leb();
  if (index <= previous) throw Error('name indices not increasing');
  previous = index;
  names.set(index, new TextDecoder('utf-8', {fatal:true}).decode(data.slice(p, p + length)));
  p += length;
}
if (p !== end || p !== data.length) throw Error('name subsection length');
for (const name of ['entry_0', 'loop_1_a1', 'helper:add_int', 'builtin:MemLoadU32', 'run_entry']) {
  if (![...names.values()].includes(name)) throw Error(`missing ${name}`);
}
const ex = new WebAssembly.Instance(mod, {}).exports;
const until = performance.now() + 150;
do { if (ex.run_entry() !== 84n) throw Error('wrong loop result'); } while (performance.now() < until);
"#;
    let mut child = Command::new("timeout")
        .args(["30", "node", "--cpu-prof", "--cpu-prof-interval=100",
            "--cpu-prof-dir=/tmp/wasm_unbox_bench", &format!("--cpu-prof-name={profile}"), "-e", script])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().expect("Node profiler");
    child.stdin.take().unwrap().write_all(&wasm).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let path = dir.join(profile);
    let profile = std::fs::read_to_string(&path).unwrap();
    assert!(profile.contains("loop_1_a1"), "V8 profile omitted loop function name");
    std::fs::remove_file(path).unwrap();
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

/// Decode actual guest values independently of its comparison helpers. A batch
/// keeps Node startup out of the many boundary combinations and asserts traps
/// as well as last_error (a returned error sentinel does not count as a trap).
fn assert_node_boundary_cases(cases: Vec<(IrModule, String)>) {
    let mut input = Vec::new();
    for (ir, expected) in cases {
        let wasm = uplcrane::compile_ir_to_wasm(&ir).expect("compile boundary case");
        input.extend_from_slice(&(wasm.len() as u32).to_le_bytes());
        input.extend_from_slice(&wasm);
        input.extend_from_slice(&(expected.len() as u32).to_le_bytes());
        input.extend_from_slice(expected.as_bytes());
    }
    let script = r#"
const data = require('node:fs').readFileSync(0);
let off = 0, count = 0;
while (off < data.length) {
  const n = data.readUInt32LE(off); off += 4;
  const ex = new WebAssembly.Instance(new WebAssembly.Module(data.subarray(off, off+n)), {}).exports;
  off += n;
  const m = data.readUInt32LE(off); off += 4;
  const expected = data.subarray(off, off+m).toString(); off += m;
  let actual;
  try {
    const v = ex.run_entry();
    if ((v & 1n) === 0n) actual = String(v >> 1n);
    else if (v === 9n || v === 17n) actual = String(v === 17n);
    else if (v === 1n) actual = 'unit';
    else if ((v & 7n) === 7n) {
      const mem = new DataView(ex.memory.buffer), p = Number(v - 7n);
      if (mem.getBigInt64(p, true) !== 4n) throw Error('not bigint');
      let mag = 0n;
      const len = Number(mem.getBigInt64(p+16, true));
      for (let i = len-1; i >= 0; --i) mag = (mag << 32n) | BigInt(mem.getUint32(p+24+4*i, true));
      actual = String(mag * mem.getBigInt64(p+8, true));
    } else throw Error('unexpected value '+v);
    if (ex.last_error() !== 0) throw Error('nontrapping error '+ex.last_error());
  } catch (e) {
    if (!(e instanceof WebAssembly.RuntimeError)) throw e;
    actual = 'trap:'+ex.last_error();
  }
  if (actual !== expected) throw Error(`case ${count}: ${actual} != ${expected}`);
  count++;
}
"#;
    let mut child = Command::new("node").args(["-e", script])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().expect("Node required");
    child.stdin.take().unwrap().write_all(&input).unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if child.try_wait().unwrap().is_some() { break; }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!("boundary batch timeout: {}", String::from_utf8_lossy(&output.stderr));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

fn boundary_module(body: IrExpr, constants: Vec<uplcrane::Constant>) -> IrModule {
    IrModule { entry: 0, constants,
        functions: vec![ir_func(0, FuncKind::Entry, 0, 0, body)] }
}

/// Carry a value through two real backedges; the counter and payload are
/// assigned in parallel. The exit exposes BigInts to the independent decoder.
fn loop_boundary(initial: IrExpr, next: IrExpr, exit: IrExpr,
    constants: Vec<uplcrane::Constant>) -> IrModule {
    IrModule { entry: 0, constants, functions: vec![
        ir_func(0, FuncKind::Entry, 0, 0, IrExpr::CallLoop {
            func_id: 1, env_captures: vec![], self_call: false,
            args: vec![IrExpr::Fixnum(2), initial], steps: 0,
        }),
        ir_func(1, FuncKind::Loop(2), 0, 4, IrExpr::IfThenElse {
            cond: Box::new(binary(Builtin::EqualsInteger, local(0), IrExpr::Fixnum(0))),
            then_branch: Box::new(exit),
            else_branch: Box::new(IrExpr::LoopContinue { args: vec![
                binary(Builtin::I32Sub, local(0), IrExpr::Fixnum(1)), next,
            ], steps: 0 }), steps: 0,
        }),
    ] }
}

#[test]
fn loop_register_boundaries_preserve_bigints_types_and_bounds() {
    use uplcrane::Constant;
    let mut cases = Vec::new();
    // Unknown/BigInt entries must retain the boxed path and its exact errors.
    cases.push((loop_boundary(IrExpr::Const(0),
        binary(Builtin::I32Add, local(1), IrExpr::Fixnum(1)), local(1),
        vec![Constant::Integer((1i64 << 62).into())]), "2".into()));
    cases.push((loop_boundary(IrExpr::Fixnum((1i64 << 62) - 1),
        binary(Builtin::AddInteger, local(1), IrExpr::Fixnum(1)), local(1), vec![]),
        ((1i64 << 62) + 1).to_string()));
    let i32_value = |v| binary(Builtin::I32Add, IrExpr::Fixnum(v), IrExpr::Fixnum(0));
    for (op, a, b, want) in [
        (Builtin::MultiplyInteger, i32::MIN as i64, i32::MIN as i64, 1i64 << 62),
        (Builtin::SubtractInteger, i32::MIN as i64, i32::MAX as i64, -4294967295),
        (Builtin::AddInteger, i32::MAX as i64, i32::MAX as i64, 4294967294),
        (Builtin::FixedMul16, 1i64 << 32, 1, 0),
        (Builtin::FixedDiv16, -1, 0, i32::MIN as i64),
    ] {
        let expr = if op == Builtin::FixedMul16 {
            binary(op, IrExpr::Fixnum(a), IrExpr::Fixnum(b))
        } else { binary(op, i32_value(a), i32_value(b)) };
        cases.push((loop_boundary(IrExpr::Fixnum(0), expr, local(1), vec![]), want.to_string()));
    }
    cases.push((loop_boundary(IrExpr::Bool(true),
        binary(Builtin::I32Add, local(1), IrExpr::Fixnum(1)), local(1), vec![]), "trap:8".into()));
    // An unused non-integer loop parameter is legal; entry guards may not trap.
    cases.push((loop_boundary(IrExpr::Bool(true), local(1), IrExpr::Unit, vec![]), "unit".into()));
    for address in [-1, 67108864 - 3, 1i64 << 32] {
        let load = IrExpr::SaturatedBuiltin { builtin: Builtin::MemLoadU32,
            args: vec![IrExpr::Fixnum(address)], steps: 0 };
        cases.push((loop_boundary(IrExpr::Fixnum(0), load, local(1), vec![]), "trap:4".into()));
    }
    let bad_condition = IrExpr::IfThenElse { cond: Box::new(local(1)),
        then_branch: Box::new(IrExpr::Fixnum(1)), else_branch: Box::new(IrExpr::Fixnum(2)), steps: 0 };
    cases.push((loop_boundary(IrExpr::Fixnum(0), bad_condition, local(1), vec![]), "trap:2".into()));
    assert_node_boundary_cases(cases);
}

#[test]
fn loop_invariants_cover_all_backedges_and_parallel_assignments() {
    let again = |args| IrExpr::LoopContinue { args, steps: 0 };
    let branch = |cond, yes, no| IrExpr::IfThenElse {
        cond: Box::new(cond), then_branch: Box::new(yes), else_branch: Box::new(no), steps: 0,
    };
    let make = |body, args, constants| IrModule { entry: 0, constants, functions: vec![
        ir_func(0, FuncKind::Entry, 0, 0, IrExpr::CallLoop {
            func_id: 1, env_captures: vec![], self_call: false, args, steps: 0,
        }), ir_func(1, FuncKind::Loop(3), 0, 3, body),
    ] };
    let done = || binary(Builtin::EqualsInteger, local(0), IrExpr::Fixnum(0));
    let swap = make(branch(done(),
        binary(Builtin::AddInteger, binary(Builtin::MultiplyInteger, local(1), IrExpr::Fixnum(10)), local(2)),
        again(vec![binary(Builtin::I32Sub, local(0), IrExpr::Fixnum(1)), local(2), local(1)])),
        vec![IrExpr::Fixnum(3), IrExpr::Fixnum(1), IrExpr::Fixnum(2)], vec![]);
    // Invalidating b also invalidates a on the OTHER backedge. A single
    // optimistic analysis pass would silently treat the BigInt as a raw word.
    let dependent = make(branch(done(), local(1), branch(
        binary(Builtin::EqualsInteger, local(0), IrExpr::Fixnum(2)),
        again(vec![IrExpr::Fixnum(1), local(2), IrExpr::Const(0)]),
        again(vec![IrExpr::Fixnum(0), local(2), local(1)]))),
        vec![IrExpr::Fixnum(2), IrExpr::Fixnum(0), IrExpr::Fixnum(0)],
        vec![uplcrane::Constant::Integer((1i64 << 62).into())]);
    assert_node_boundary_cases(vec![(swap, "21".into()), (dependent, (1i64 << 62).to_string())]);
}

#[test]
fn raw_loop_capture_escapes_with_the_tagged_abi() {
    let mut ir = loop_boundary(IrExpr::Fixnum(3),
        binary(Builtin::I32Add, local(1), IrExpr::Fixnum(1)),
        IrExpr::MakeClosure { func_id: 2, captures: vec![VarRef::Local(1)] }, vec![]);
    ir.functions.push(ir_func(2, FuncKind::Closure, 1, 1,
        binary(Builtin::AddInteger, IrExpr::Var(VarRef::Env(0)), local(0))));
    let call = std::mem::replace(&mut ir.functions[0].body, IrExpr::Error);
    ir.functions[0].body = IrExpr::Apply { func: Box::new(call), arg: Box::new(IrExpr::Fixnum(7)) };
    assert_node_result(ir, 12);
}

#[test]
fn proven_memory_paths_preserve_operand_traps_and_wide_address_bounds() {
    let mut cases = vec![];
    let trap_value = IrExpr::Let { local: 2, rhs: Box::new(IrExpr::Error),
        body: Box::new(IrExpr::Fixnum(5)), steps: 0 };
    let store = binary(Builtin::MemStore32, IrExpr::Fixnum(67108864), trap_value);
    cases.push((loop_boundary(IrExpr::Fixnum(0), store, local(1), vec![]), "trap:1".into()));
    for builtin in [Builtin::MemLoadU32, Builtin::MemLoadI64, Builtin::MemStore32, Builtin::MemStore64] {
        let args = if builtin.arity() == 1 { vec![IrExpr::Const(0)] }
            else { vec![IrExpr::Const(0), IrExpr::Fixnum(42)] };
        cases.push((loop_boundary(IrExpr::Fixnum(0),
            IrExpr::SaturatedBuiltin { builtin, args, steps: 0 }, local(1),
            vec![uplcrane::Constant::Integer(i64::MAX.into())]), "trap:4".into()));
    }
    assert_node_boundary_cases(cases);
}

#[test]
fn boxed_i32_fallbacks_match_signed_word_semantics() {
    let mut cases = vec![];
    let a = (1i64 << 62) + 0x8000_0001;
    let b = (1i64 << 62) + 17;
    let x = a as i32;
    let y = b as i32;
    for (op, want) in [
        (Builtin::I32Add, x.wrapping_add(y)), (Builtin::I32Sub, x.wrapping_sub(y)),
        (Builtin::I32Mul, x.wrapping_mul(y)), (Builtin::I32And, x & y),
        (Builtin::I32Or, x | y), (Builtin::I32Xor, x ^ y),
        (Builtin::I32Shl, x.wrapping_shl(y as u32)),
        (Builtin::I32ShrU, (x as u32).wrapping_shr(y as u32) as i32),
        (Builtin::I32Sar, x.wrapping_shr(y as u32)),
        (Builtin::FixedMul16, ((x as i64 * y as i64) >> 16) as i32),
    ] {
        let constants = vec![uplcrane::Constant::Integer(a.into()), uplcrane::Constant::Integer(b.into())];
        cases.push((loop_boundary(IrExpr::Const(0), binary(op, IrExpr::Const(0), IrExpr::Const(1)),
            local(1), constants.clone()), want.to_string()));
        cases.push((loop_boundary(IrExpr::Unit, binary(op, local(1), IrExpr::Const(1)),
            local(1), constants), "trap:8".into()));
    }
    assert_node_boundary_cases(cases);
}

#[test]
fn proven_division_and_64bit_memory_preserve_exact_errors_and_promotion() {
    let mut cases = vec![];
    for (op, a, b, want) in [
        (Builtin::I32DivS, -7, 3, "-2"), (Builtin::I32RemS, -7, 3, "-1"),
        (Builtin::I32DivU, -1, 1, "-1"), (Builtin::I32RemU, -1, 2, "1"),
        (Builtin::I32DivS, i32::MIN as i64, -1, "trap:2"),
        (Builtin::I32RemS, i32::MIN as i64, -1, "0"),
        (Builtin::FixedDiv16, 0, 0, "2147483647"),
        (Builtin::FixedDiv16, i32::MIN as i64, 1, "-2147483648"),
    ] {
        cases.push((loop_boundary(IrExpr::Fixnum(a),
            binary(op, IrExpr::Fixnum(a), IrExpr::Fixnum(b)), local(1), vec![]), want.into()));
    }
    for op in [Builtin::I32DivS, Builtin::I32DivU, Builtin::I32RemS, Builtin::I32RemU] {
        cases.push((loop_boundary(IrExpr::Fixnum(0),
            binary(op, IrExpr::Fixnum(7), IrExpr::Fixnum(1i64 << 32)), local(1), vec![]), "trap:3".into()));
    }
    for value in [i64::MIN, -(1i64 << 62), (1i64 << 62)-1, 1i64 << 62, i64::MAX] {
        for addr in [3, 67108864 - 8] {
            let body = IrExpr::Let { local: 0,
                rhs: Box::new(binary(Builtin::MemStore64, IrExpr::Fixnum(addr), IrExpr::Const(0))),
                body: Box::new(IrExpr::SaturatedBuiltin { builtin: Builtin::MemLoadI64,
                    args: vec![IrExpr::Fixnum(addr)], steps: 0 }), steps: 0 };
            let mut ir = boundary_module(body, vec![uplcrane::Constant::Integer(value.into())]);
            ir.functions[0].num_locals = 1;
            cases.push((ir, value.to_string()));
        }
    }
    cases.push((boundary_module(binary(Builtin::MemStore32, IrExpr::Fixnum(67108864), IrExpr::Bool(true)), vec![]),
        "trap:8".into()));
    assert_node_boundary_cases(cases);
}

#[test]
fn arithmetic_and_comparison_boundaries_match_bigint_oracle() {
    use num_bigint::BigInt;
    use uplcrane::Constant;
    let values: Vec<BigInt> = [i64::MIN, -(1i64 << 62)-1, -(1i64 << 62),
        -(1i64 << 62)+1, -2, -1, 0, 1, 2, (1i64 << 62)-2, (1i64 << 62)-1,
        1i64 << 62, i64::MAX].into_iter().map(BigInt::from).collect();
    let mut cases = Vec::new();
    for a in &values {
        for b in &values {
            let constants = vec![Constant::Integer(a.clone()), Constant::Integer(b.clone())];
            for (op, expected) in [(Builtin::AddInteger, a+b),
                (Builtin::SubtractInteger, a-b), (Builtin::MultiplyInteger, a*b)] {
                cases.push((boundary_module(binary(op, IrExpr::Const(0), IrExpr::Const(1)),
                    constants.clone()), expected.to_string()));
            }
            for (op, expected) in [(Builtin::EqualsInteger, a==b),
                (Builtin::LessThanInteger, a<b), (Builtin::LessThanEqualsInteger, a<=b)] {
                let cmp = binary(op, IrExpr::Const(0), IrExpr::Const(1));
                cases.push((boundary_module(cmp.clone(), constants.clone()), expected.to_string()));
                cases.push((boundary_module(IrExpr::IfThenElse {
                    cond: Box::new(cmp), then_branch: Box::new(IrExpr::Fixnum(11)),
                    else_branch: Box::new(IrExpr::Fixnum(22)), steps: 0,
                }, constants.clone()), if expected { "11" } else { "22" }.into()));
            }
        }
    }
    assert_node_boundary_cases(cases);
}

#[test]
fn arithmetic_and_conditions_preserve_exact_type_traps() {
    let mut cases = Vec::new();
    for bad in [IrExpr::Bool(false), IrExpr::Bool(true), IrExpr::Unit,
        IrExpr::MakeClosure { func_id: 1, captures: vec![] }] {
        for op in [Builtin::AddInteger, Builtin::SubtractInteger, Builtin::MultiplyInteger,
            Builtin::EqualsInteger, Builtin::LessThanInteger, Builtin::LessThanEqualsInteger] {
            for (a,b) in [(bad.clone(), IrExpr::Fixnum(0)), (IrExpr::Fixnum(0), bad.clone())] {
                let expr = binary(op, a, b);
                for body in [expr.clone(), IrExpr::IfThenElse {
                    cond: Box::new(expr), then_branch: Box::new(IrExpr::Error),
                    else_branch: Box::new(IrExpr::Error), steps: 0 }] {
                    let mut ir = boundary_module(body, vec![]);
                    ir.functions.push(ir_func(1, FuncKind::Closure, 0, 1, local(0)));
                    cases.push((ir, "trap:8".into()));
                }
            }
        }
    }
    for (cond, expected) in [(IrExpr::Fixnum(0), "trap:2"), (IrExpr::Fixnum(1), "trap:2"),
        (IrExpr::Unit, "trap:2"), (IrExpr::Bool(false), "22"), (IrExpr::Bool(true), "11")] {
        cases.push((boundary_module(IrExpr::IfThenElse { cond: Box::new(cond),
            then_branch: Box::new(IrExpr::Fixnum(11)), else_branch: Box::new(IrExpr::Fixnum(22)),
            steps: 0 }, vec![]), expected.into()));
    }
    assert_node_boundary_cases(cases);
}

#[test]
fn memory_fast_paths_keep_guest_bounds_and_word_signedness() {
    let guest = uplcrane::wasm_backend::GUEST_MEM_SIZE as i64;
    let mut cases = Vec::new();
    for (store, signed, unsigned, width) in [
        (Builtin::MemStore8, Builtin::MemLoadI8, Builtin::MemLoadU8, 1),
        (Builtin::MemStore16, Builtin::MemLoadI16, Builtin::MemLoadU16, 2),
        (Builtin::MemStore32, Builtin::MemLoadI32, Builtin::MemLoadU32, 4)] {
        for addr in [-1, guest-width+1, guest, 1i64 << 32] {
            for load in [signed, unsigned] {
                cases.push((boundary_module(IrExpr::SaturatedBuiltin {
                    builtin: load, args: vec![IrExpr::Fixnum(addr)], steps: 0,
                }, vec![]), "trap:4".into()));
            }
            cases.push((boundary_module(binary(store, IrExpr::Fixnum(addr), IrExpr::Fixnum(0)),
                vec![]), "trap:4".into()));
        }
        for addr in [0, 3, guest-width] {
            for (load, expected) in [(signed, -1), (unsigned, (1i64 << (width*8))-1)] {
                // Deliberately use a value wider than the stored word.
                let body = IrExpr::Let { local: 0,
                    rhs: Box::new(binary(store, IrExpr::Fixnum(addr), IrExpr::Fixnum((1i64 << 40)-1))),
                    body: Box::new(IrExpr::SaturatedBuiltin { builtin: load,
                        args: vec![IrExpr::Fixnum(addr)], steps: 0 }), steps: 0 };
                let mut ir = boundary_module(body, vec![]);
                ir.functions[0].num_locals = 1;
                cases.push((ir, expected.to_string()));
            }
        }
        cases.push((boundary_module(IrExpr::SaturatedBuiltin { builtin: unsigned,
            args: vec![IrExpr::Bool(true)], steps: 0 }, vec![]), "trap:8".into()));
        cases.push((boundary_module(binary(store, IrExpr::Fixnum(0), IrExpr::Unit), vec![]),
            "trap:8".into()));
    }
    for (op, a, b, expected) in [
        (Builtin::I32Add, i32::MAX as i64, 1, i32::MIN as i64),
        (Builtin::I32Add, i32::MIN as i64, -1, i32::MAX as i64),
        (Builtin::I32And, -1, 0x80000000, i32::MIN as i64),
        (Builtin::I32And, 0x1ffffffff, 0x12345678, 0x12345678)] {
        cases.push((boundary_module(binary(op, IrExpr::Fixnum(a), IrExpr::Fixnum(b)), vec![]),
            expected.to_string()));
    }
    assert_node_boundary_cases(cases);
}

#[test]
fn fused_conditions_evaluate_operands_once_left_to_right() {
    let load = || IrExpr::SaturatedBuiltin { builtin: Builtin::MemLoadU32,
        args: vec![IrExpr::Fixnum(0)], steps: 0 };
    let operand = |slot, digit| IrExpr::Let { local: slot,
        rhs: Box::new(binary(Builtin::MemStore32, IrExpr::Fixnum(0),
            binary(Builtin::AddInteger,
                binary(Builtin::MultiplyInteger, load(), IrExpr::Fixnum(10)), IrExpr::Fixnum(digit)))),
        body: Box::new(load()), steps: 0 };
    for op in [Builtin::EqualsInteger, Builtin::LessThanInteger, Builtin::LessThanEqualsInteger] {
        let branch = IrExpr::IfThenElse {
            cond: Box::new(binary(op, operand(0, 1), operand(1, 2))),
            then_branch: Box::new(load()), else_branch: Box::new(load()), steps: 0 };
        let mut ir = boundary_module(branch, vec![]);
        ir.functions[0].num_locals = 2;
        assert_node_result(ir, 12);
    }
}

#[test]
fn deeply_nested_integer_paths_measure_all_temporaries() {
    // Recursive IR emission needs more than the test runner's small stack.
    // Keep the full depth: this must exceed the old 384-temporary limit.
    std::thread::Builder::new().stack_size(32 * 1024 * 1024).spawn(|| {
        let mut body = IrExpr::Fixnum(0);
        for _ in 0..300 {
            body = binary(Builtin::AddInteger, IrExpr::Fixnum(1), body);
        }
        assert_node_result(boundary_module(body, vec![]), 300);
    }).unwrap().join().unwrap();
}

#[test]
fn closure_bindings_captures_and_escaping_results_keep_their_environments() {
    fn bind(local: u32, rhs: IrExpr, body: IrExpr) -> IrExpr {
        IrExpr::Let { local, rhs: Box::new(rhs), body: Box::new(body), steps: 0 }
    }
    fn apply(func: IrExpr, arg: IrExpr) -> IrExpr {
        IrExpr::Apply { func: Box::new(func), arg: Box::new(arg) }
    }
    let closure = |func_id, captures| IrExpr::MakeClosure { func_id, captures };
    for tail in [false, true] {
        let mut result = apply(local(1), IrExpr::Fixnum(2));
        if !tail { result = binary(Builtin::AddInteger, result, IrExpr::Fixnum(0)); }
        let body = bind(0, closure(1, vec![]),
            bind(1, closure(2, vec![VarRef::Local(0)]), result));
        let ir = IrModule { entry: 0, constants: vec![], functions: vec![
            ir_func(0, FuncKind::Entry, 0, 2, body),
            ir_func(1, FuncKind::Closure, 0, 1, binary(Builtin::AddInteger, local(0), IrExpr::Fixnum(40))),
            ir_func(2, FuncKind::Closure, 1, 2,
                bind(1, IrExpr::Var(VarRef::Env(0)), apply(local(1), local(0)))),
        ] };
        assert_node_result(ir, 42);
    }
    // The first apply returns an escaping closure capturing its argument.
    // A direct call must preserve allocation and the enclosing reclaim rule.
    let body = bind(0, closure(1, vec![]),
        bind(1, apply(local(0), IrExpr::Fixnum(40)), apply(local(1), IrExpr::Fixnum(2))));
    assert_node_result(IrModule { entry: 0, constants: vec![], functions: vec![
        ir_func(0, FuncKind::Entry, 0, 2, body),
        ir_func(1, FuncKind::Closure, 0, 1, closure(2, vec![VarRef::Local(0)])),
        ir_func(2, FuncKind::Closure, 1, 1,
            binary(Builtin::AddInteger, IrExpr::Var(VarRef::Env(0)), local(0))),
    ] }, 42);
    // The same canonical body receives different closure identities. Its env
    // slot must stay dynamic, even when both construction sites are known.
    let body = bind(0, closure(1, vec![]), bind(1, closure(2, vec![]),
        bind(2, closure(3, vec![VarRef::Local(0)]), bind(3, closure(4, vec![VarRef::Local(1)]),
            binary(Builtin::AddInteger, apply(local(2), IrExpr::Fixnum(2)), apply(local(3), IrExpr::Fixnum(3)))))));
    assert_node_result(IrModule { entry: 0, constants: vec![], functions: vec![
        ir_func(0, FuncKind::Entry, 0, 4, body),
        ir_func(1, FuncKind::Closure, 0, 1, binary(Builtin::AddInteger, local(0), IrExpr::Fixnum(10))),
        ir_func(2, FuncKind::Closure, 0, 1, binary(Builtin::AddInteger, local(0), IrExpr::Fixnum(20))),
        ir_func(3, FuncKind::Closure, 1, 1, apply(IrExpr::Var(VarRef::Env(0)), local(0))),
        // Identical bodies alias to one emitted function. Both construction
        // sites must participate in the capture proof before specializing it.
        ir_func(4, FuncKind::Closure, 1, 1, apply(IrExpr::Var(VarRef::Env(0)), local(0))),
    ] }, 35);
}

#[test]
fn closure_identity_propagates_through_delay_captures_without_changing_force_abi() {
    let body = IrExpr::Let { local: 0,
        rhs: Box::new(IrExpr::MakeClosure { func_id: 1, captures: vec![] }),
        body: Box::new(IrExpr::Apply {
            func: Box::new(IrExpr::MakeClosure { func_id: 2, captures: vec![VarRef::Local(0)] }),
            arg: Box::new(IrExpr::Unit),
        }), steps: 0 };
    assert_node_result(IrModule { entry: 0, constants: vec![], functions: vec![
        ir_func(0, FuncKind::Entry, 0, 1, body),
        ir_func(1, FuncKind::Closure, 0, 1, binary(Builtin::AddInteger, local(0), IrExpr::Fixnum(40))),
        ir_func(2, FuncKind::Closure, 1, 1, IrExpr::Force {
            expr: Box::new(IrExpr::MakeDelay { func_id: 3, captures: vec![VarRef::Env(0)] }) }),
        ir_func(3, FuncKind::Delay, 1, 0, IrExpr::Apply {
            func: Box::new(IrExpr::Var(VarRef::Env(0))), arg: Box::new(IrExpr::Fixnum(2)) }),
    ] }, 42);
}

#[test]
fn proven_curry_results_preserve_factory_effects_traps_and_excess_arguments() {
    fn apply(f: IrExpr, a: IrExpr) -> IrExpr {
        IrExpr::Apply { func: Box::new(f), arg: Box::new(a) }
    }
    let factory = |rhs: IrExpr| IrExpr::Let { local: 1, rhs: Box::new(rhs),
        body: Box::new(IrExpr::MakeClosure { func_id: 2, captures: vec![VarRef::Local(0)] }), steps: 0 };
    let run = |body, rhs| IrModule { entry: 0, constants: vec![], functions: vec![
        ir_func(0, FuncKind::Entry, 0, 0, body),
        ir_func(1, FuncKind::Closure, 0, 2, factory(rhs)),
        ir_func(2, FuncKind::Closure, 1, 1,
            binary(Builtin::AddInteger, IrExpr::Var(VarRef::Env(0)), local(0))),
    ] };
    let f = || IrExpr::MakeClosure { func_id: 1, captures: vec![] };
    let load = IrExpr::SaturatedBuiltin { builtin: Builtin::MemLoadU32,
        args: vec![IrExpr::Fixnum(0)], steps: 0 };
    let effects = run(apply(apply(f(), IrExpr::Fixnum(21)), load),
        binary(Builtin::MemStore32, IrExpr::Fixnum(0), local(0)));
    // The outer argument Error must not execute before the factory traps.
    let trap = run(apply(apply(f(), IrExpr::Bool(true)), IrExpr::Error),
        binary(Builtin::AddInteger, local(0), IrExpr::Fixnum(1)));
    let excess = run(apply(apply(apply(f(), IrExpr::Fixnum(20)), IrExpr::Fixnum(22)), IrExpr::Unit),
        IrExpr::Unit);
    assert_node_boundary_cases(vec![(effects, "42".into()), (trap, "trap:8".into()),
        (excess, "trap:2".into())]);
}
