//! Inspect named WASM hotspots: inspect_ir INPUT.flat IR_ID [IR_ID ...].
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        return Err("usage: inspect_ir INPUT.flat IR_ID [IR_ID ...]".into());
    }
    let bytes = std::fs::read(&args[0])?;
    let program = uplcrane::decode_program(&bytes)?;
    let ir = uplcrane::lower_program(&program)?;
    for id in &args[1..] {
        let f = &ir.functions[id.parse::<usize>()?];
        println!(
            "fn{}({:?}, env={}, locals={}, param={:?}):\n{:?}",
            f.id, f.kind, f.env_len, f.num_locals, f.param, f.body
        );
    }
    Ok(())
}
