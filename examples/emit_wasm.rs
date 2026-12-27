//! Emit a real browser guest: cargo run --release --features wasm-backend
//! --example emit_wasm -- INPUT.flat OUTPUT.wasm [--timings]

#[cfg(feature = "wasm-backend")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Instant;
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() < 2 || args.len() > 3 || (args.len() == 3 && args[2] != "--timings") {
        return Err("usage: emit_wasm INPUT.flat OUTPUT.wasm [--timings]".into());
    }
    let timings = args.len() == 3;
    let mut start = Instant::now();
    let mut phase = |name: &str| {
        if timings { eprintln!("{name}_ms={:.3}", start.elapsed().as_secs_f64() * 1000.0); }
        start = Instant::now();
    };
    let bytes = std::fs::read(&args[0])?;
    phase("read");
    let program = uplcrane::decode_program(&bytes)?;
    phase("decode");
    let ir = uplcrane::lower_program(&program)?;
    phase("lower");
    let wasm = uplcrane::compile_ir_to_wasm(&ir)?;
    phase("emit");
    std::fs::write(&args[1], &wasm)?;
    phase("write");
    eprintln!("{} bytes -> {}", wasm.len(), args[1]);
    Ok(())
}

#[cfg(not(feature = "wasm-backend"))]
fn main() {
    eprintln!("emit_wasm requires --features wasm-backend");
    std::process::exit(1);
}
