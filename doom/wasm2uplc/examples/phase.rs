use std::time::Instant;
use uplcrane::ir::FuncKind;
use uplcrane::{ExBudget, JitConfig, JitEngine, OptLevel, lower_program};
use wasm2uplc::compile::{LowerConfig, lower_module};
use wasm2uplc::module::parse_module;

fn log(msg: &str) { eprintln!("PHASE {msg}"); }

fn main() {
    let handle = std::thread::Builder::new().stack_size(std::env::var("STACK_MB").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(2) * 1024 * 1024).spawn(|| run()).unwrap();
    match handle.join() { Ok(()) => log("DONE"), Err(_) => { log("PANIC"); std::process::exit(2); } }
}

fn term_depth(t: &uplcrane::Term) -> usize {
    let mut stack: Vec<(&uplcrane::Term, usize)> = vec![(t, 0)];
    let mut m = 0usize;
    while let Some((c, d)) = stack.pop() {
        m = m.max(d);
        match c {
            uplcrane::Term::Delay(i) | uplcrane::Term::Force(i) => stack.push((i, d + 1)),
            uplcrane::Term::Lam { body, .. } => stack.push((body, d + 1)),
            uplcrane::Term::Apply(f, a) => { stack.push((f, d + 1)); stack.push((a, d + 1)); }
            uplcrane::Term::Constr { fields, .. } => for f in fields { stack.push((f, d + 1)); },
            uplcrane::Term::Case { scrutinee, branches } => { stack.push((scrutinee, d + 1)); for b in branches { stack.push((b, d + 1)); } }
            _ => {}
        }
    }
    m
}

fn run() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../doom/build/doom_guest.wasm");
    let bytes = std::fs::read(&path).unwrap();
    let t0 = Instant::now();
    log(&format!("start parse {} bytes", bytes.len()));
    let m = parse_module(&bytes).expect("parse");
    log(&format!("parsed {:?} census-parse-drop-later", t0.elapsed()));
    let census = wasm2uplc::module::census(&m);
    assert_eq!(census.len(), 75);
    log("census ok");
    let cfg = LowerConfig { mem_bytes: Some(64 * 1024 * 1024) };
    let prog = lower_module(&m, &cfg).expect("lower");
    log(&format!("lowered {:?} depth {}", t0.elapsed(), term_depth(&prog.term)));
    drop(m);
    log("dropped module");
    let flat = uplcrane::encode_program(&prog);
    log(&format!("encoded {} bytes {:?}", flat.len(), t0.elapsed()));
    let decoded = uplcrane::decode_program(&flat).expect("decode");
    log(&format!("decoded depth {} {:?}", term_depth(&decoded.term), t0.elapsed()));
    assert_eq!(uplcrane::encode_program(&decoded), flat);
    log("re-encode eq ok");
    drop(prog);
    log("dropped prog");
    let t1 = Instant::now();
    let ir = lower_program(&decoded).expect("ir");
    log(&format!("ir lowered {:?} funcs {} loops {}", t1.elapsed(), ir.functions.len(), ir.functions.iter().filter(|f| matches!(f.kind, FuncKind::Loop(_))).count()));
    drop(decoded);
    log("dropped decoded");
    let lazy = JitEngine::new().expect("engine").compile_lazy(ir, JitConfig { track_budget: false, capture_clif: false, opt_level: OptLevel::Speed }).expect("lazy");
    log(&format!("lazy compiled {:?}", t1.elapsed()));
    log("before new_ctx");
    let mut ctx = lazy.new_ctx(ExBudget::unlimited());
    log("after new_ctx");
    ctx.resize_linear_mem(64 * 1024 * 1024);
    log("after resize");
    let mut lazy = lazy;
    log("before execute");
    let root = lazy.execute_val_in_ctx(&mut ctx).expect("entry");
    log("after execute");
    let (tag, fields) = ctx.raw_constr_fields(root).expect("root");
    assert_eq!(tag, 0); assert_eq!(fields.len(), 3);
    log("executed entry ok");
    drop(lazy);
    log("dropped lazy");
    drop(ctx);
    log("dropped ctx");
    // Explicitly drop flat
    drop(flat);
    log("all dropped DONE");
}
