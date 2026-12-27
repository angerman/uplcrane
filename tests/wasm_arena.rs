//! Execution regressions for guest-memory bounds and temporary arena ownership.
#![cfg(feature = "wasm-backend")]

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use uplcrane::ast::{Builtin, Constant};
use uplcrane::ir::{DirectCaseTarget, FuncKind, IrCaseBranch, IrExpr, IrFunc, IrModule, VarRef};

fn run(ir: IrModule, assertions: &str) {
    let wasm = uplcrane::compile_ir_to_wasm(&ir).expect("compile arena regression");
    let script = format!(
        r#"
const fs = require('node:fs');
const x = new WebAssembly.Instance(new WebAssembly.Module(fs.readFileSync(0)), {{}}).exports;
function assert(ok, message) {{ if (!ok) throw new Error(message); }}
{assertions}
"#
    );
    let mut child = Command::new("node")
        .args(["-e", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Node is required for WASM execution tests");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&wasm)
        .expect("write module");
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().expect("poll Node").is_none() {
        if Instant::now() >= deadline {
            child.kill().expect("stop timed out Node");
            let output = child.wait_with_output().expect("collect timed out Node");
            panic!(
                "arena regression timed out: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().expect("collect Node");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn func(id: u32, kind: FuncKind, env_len: u32, num_locals: u32, body: IrExpr) -> IrFunc {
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
fn var(id: u32) -> IrExpr {
    IrExpr::Var(VarRef::Local(id))
}
fn bind(id: u32, rhs: IrExpr, body: IrExpr) -> IrExpr {
    IrExpr::Let {
        local: id,
        rhs: Box::new(rhs),
        body: Box::new(body),
        steps: 0,
    }
}
fn apply(f: IrExpr, a: IrExpr) -> IrExpr {
    IrExpr::Apply {
        func: Box::new(f),
        arg: Box::new(a),
    }
}
fn closure(id: u32, captures: Vec<VarRef>) -> IrExpr {
    IrExpr::MakeClosure {
        func_id: id,
        captures,
    }
}
fn builtin(b: Builtin, args: Vec<IrExpr>) -> IrExpr {
    IrExpr::SaturatedBuiltin {
        builtin: b,
        args,
        steps: 0,
    }
}
fn module(body: IrExpr, constants: Vec<Constant>) -> IrModule {
    IrModule {
        entry: 0,
        functions: vec![func(0, FuncKind::Entry, 0, 0, body)],
        constants,
    }
}
fn out_of_bounds_assertions() -> &'static str {
    r#"let trapped = false;
try { x.run_entry(); } catch (e) { trapped = e instanceof WebAssembly.RuntimeError; }
assert(trapped && x.last_error() === 4, `expected E_OOB trap, trapped=${trapped} error=${x.last_error()}`);"#
}

#[test]
fn overflowing_slow_memset_cannot_address_the_runtime_arena() {
    // Both inputs are valid positive i64 integers, but their sum wraps negative.
    // Truncation would otherwise turn this into an 8-byte write at 70 MiB.
    let address = (1i64 << 62) + ((1i64 << 62) - (1i64 << 32)) + 70 * 1024 * 1024;
    let body = builtin(
        Builtin::MemSet,
        vec![
            IrExpr::Const(0),
            IrExpr::Fixnum(85),
            IrExpr::Fixnum((1i64 << 32) + 8),
        ],
    );
    run(
        module(body, vec![Constant::Integer(address.into())]),
        out_of_bounds_assertions(),
    );
}

#[test]
fn overflowing_slow_memcopy_cannot_address_the_runtime_arena() {
    let high = (1i64 << 62) + ((1i64 << 62) - (1i64 << 32));
    let body = builtin(
        Builtin::MemCopy,
        vec![
            IrExpr::Const(0),
            IrExpr::Const(1),
            IrExpr::Fixnum((1i64 << 32) + 8),
        ],
    );
    run(
        module(
            body,
            vec![
                Constant::Integer((high + 70 * 1024 * 1024).into()),
                Constant::Integer((high + 71 * 1024 * 1024).into()),
            ],
        ),
        out_of_bounds_assertions(),
    );
}

#[test]
fn slow_memory_ranges_accept_the_last_guest_byte_and_empty_end_range() {
    // FfiWrite always uses the slow dispatcher and its shared range check.
    let end = 64 * 1024 * 1024;
    let body = bind(
        0,
        builtin(
            Builtin::FfiWrite,
            vec![IrExpr::Fixnum(end - 1), IrExpr::Const(0)],
        ),
        builtin(
            Builtin::FfiWrite,
            vec![IrExpr::Fixnum(end), IrExpr::Const(1)],
        ),
    );
    let mut ir = module(
        body,
        vec![Constant::ByteString(vec![85]), Constant::ByteString(vec![])],
    );
    ir.functions[0].num_locals = 1;
    run(
        ir,
        "assert(x.run_entry() === 1n, 'expected unit'); assert(new Uint8Array(x.memory.buffer)[67108863] === 85, 'last guest byte'); assert(x.last_error() === 0, 'unexpected error');",
    );
}

fn escaping_factory(nested: bool) -> IrModule {
    let escaped = closure(2, vec![VarRef::Local(0)]);
    let factory_body = if nested {
        IrExpr::Constr {
            tag: 0,
            fields: vec![escaped],
        }
    } else {
        escaped
    };
    let result = if nested {
        IrExpr::Case {
            scrutinee: Box::new(var(1)),
            branches: vec![IrCaseBranch {
                direct: Some(DirectCaseTarget {
                    func_id: 4,
                    arity: 1,
                    captures: vec![],
                }),
                fallback: IrExpr::Error,
            }],
        }
    } else {
        apply(var(1), IrExpr::Unit)
    };
    IrModule {
        entry: 0,
        constants: vec![],
        functions: vec![
            func(
                0,
                FuncKind::Entry,
                0,
                4,
                bind(
                    0,
                    closure(1, vec![]),
                    bind(
                        1,
                        apply(var(0), IrExpr::Fixnum(42)),
                        bind(
                            2,
                            closure(3, vec![]),
                            bind(3, apply(var(2), IrExpr::Unit), result),
                        ),
                    ),
                ),
            ),
            func(1, FuncKind::Closure, 0, 1, factory_body),
            func(2, FuncKind::Closure, 1, 1, IrExpr::Var(VarRef::Env(0))),
            func(
                3,
                FuncKind::Closure,
                0,
                2,
                bind(
                    1,
                    builtin(
                        Builtin::ReplicateByte,
                        vec![IrExpr::Fixnum(8192), IrExpr::Fixnum(255)],
                    ),
                    IrExpr::Unit,
                ),
            ),
            func(
                4,
                FuncKind::CaseTarget(1),
                0,
                1,
                apply(var(0), IrExpr::Unit),
            ),
        ],
    }
}

#[test]
fn returned_closure_keeps_its_capture_after_scalar_call() {
    run(
        escaping_factory(false),
        "assert(x.run_entry() === 84n, 'escaped closure/capture was reclaimed');",
    );
}

#[test]
fn returned_constructor_keeps_a_new_closure_child_after_scalar_call() {
    run(
        escaping_factory(true),
        "assert(x.run_entry() === 84n, 'escaped constructor child was reclaimed');",
    );
}

#[test]
fn nested_scalar_calls_preserve_outer_live_objects() {
    let mut ir = escaping_factory(true);
    // The outer factory keeps a fresh object live across an inner scalar call,
    // then returns that object to its caller.
    ir.functions[1].num_locals = 4;
    ir.functions[1].body = bind(
        1,
        IrExpr::Constr {
            tag: 0,
            fields: vec![closure(2, vec![VarRef::Local(0)])],
        },
        bind(
            2,
            closure(3, vec![]),
            bind(3, apply(var(2), IrExpr::Unit), var(1)),
        ),
    );
    run(
        ir,
        "assert(x.run_entry() === 84n, 'nested scalar call reclaimed an outer root');",
    );
}

#[test]
fn scalar_call_temporaries_do_not_accumulate_across_loop_iterations() {
    let body = IrExpr::IfThenElse {
        cond: Box::new(builtin(
            Builtin::EqualsInteger,
            vec![var(0), IrExpr::Fixnum(0)],
        )),
        then_branch: Box::new(IrExpr::Fixnum(42)),
        else_branch: Box::new(bind(
            1,
            closure(2, vec![]),
            bind(
                2,
                apply(var(1), IrExpr::Unit),
                IrExpr::LoopContinue {
                    args: vec![builtin(
                        Builtin::SubtractInteger,
                        vec![var(0), IrExpr::Fixnum(1)],
                    )],
                    steps: 0,
                },
            ),
        )),
        steps: 0,
    };
    let ir = IrModule {
        entry: 0,
        constants: vec![],
        functions: vec![
            func(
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
            func(1, FuncKind::Loop(1), 0, 3, body),
            func(
                2,
                FuncKind::Closure,
                0,
                2,
                bind(
                    1,
                    builtin(
                        Builtin::ReplicateByte,
                        vec![IrExpr::Fixnum(8192), IrExpr::Fixnum(0)],
                    ),
                    IrExpr::Fixnum(42),
                ),
            ),
        ],
    };
    run(
        ir,
        "assert(x.run_entry() === 84n, 'loop result'); assert(x.memory.buffer.byteLength < 128 * 1024 * 1024, `temporary arena grew to ${x.memory.buffer.byteLength}`);",
    );
}

#[test]
fn direct_call_reclaims_temporaries_when_returning_a_fresh_argument() {
    // The argument closure is younger than the outer apply checkpoint but
    // older than the callee's temporary bytestring. Only the post-argument
    // checkpoint can release the bytestring while preserving that closure.
    let body = IrExpr::IfThenElse {
        cond: Box::new(builtin(Builtin::EqualsInteger, vec![var(0), IrExpr::Fixnum(0)])),
        then_branch: Box::new(IrExpr::Fixnum(42)),
        else_branch: Box::new(bind(1, closure(2, vec![]),
            bind(2, apply(var(1), closure(3, vec![VarRef::Local(0)])),
                bind(3, apply(var(2), IrExpr::Unit), IrExpr::LoopContinue {
                    args: vec![builtin(Builtin::SubtractInteger, vec![var(3), IrExpr::Fixnum(1)])],
                    steps: 0,
                })))), steps: 0,
    };
    let ir = IrModule { entry: 0, constants: vec![], functions: vec![
        func(0, FuncKind::Entry, 0, 0, IrExpr::CallLoop { func_id: 1,
            env_captures: vec![], self_call: false, args: vec![IrExpr::Fixnum(20_000)], steps: 0 }),
        func(1, FuncKind::Loop(1), 0, 4, body),
        func(2, FuncKind::Closure, 0, 2, bind(1,
            builtin(Builtin::ReplicateByte, vec![IrExpr::Fixnum(8192), IrExpr::Fixnum(0)]), var(0))),
        func(3, FuncKind::Closure, 1, 1, IrExpr::Var(VarRef::Env(0))),
    ] };
    run(ir, "assert(x.run_entry() === 84n, 'returned argument lost its capture'); assert(x.memory.buffer.byteLength < 128 * 1024 * 1024, `callee temporaries retained: ${x.memory.buffer.byteLength}`);");
}
