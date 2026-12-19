//! `wasm2uplc <input.wasm> -o <output.flat> [--mem-size BYTES]`
//!
//! `--mem-size` sets the linear-memory size the generated code assumes
//! for its spill region (globals + shadow stack at the top of memory).
//! It must match the host `RuntimeCtx` size. For `doom_guest.wasm`
//! with the full 28.8 MB `freedoom1.wad` placed at 16 MiB, use
//! `--mem-size 67108864` (64 MiB) to match a 64 MiB host context.

use std::process::ExitCode;

use wasm2uplc::compile::{LowerConfig, lower_module};
use wasm2uplc::module::parse_module;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut input: Option<String> = None;
    let mut output: Option<String> = None;
    let mut mem_size: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--output" => {
                i += 1;
                output = args.get(i).cloned();
            }
            "--mem-size" => {
                i += 1;
                mem_size = args.get(i).and_then(|s| s.parse().ok());
                if mem_size.is_none() {
                    eprintln!("wasm2uplc: --mem-size needs a byte count");
                    return ExitCode::from(2);
                }
            }
            "-h" | "--help" => {
                println!("usage: wasm2uplc <input.wasm> -o <output.flat> [--mem-size BYTES]");
                return ExitCode::SUCCESS;
            }
            other if other.starts_with('-') => {
                eprintln!("wasm2uplc: unknown option {other}");
                return ExitCode::from(2);
            }
            other => input = Some(other.to_string()),
        }
        i += 1;
    }
    let (Some(input), Some(output)) = (input, output) else {
        eprintln!("usage: wasm2uplc <input.wasm> -o <output.flat> [--mem-size BYTES]");
        return ExitCode::from(2);
    };
    let bytes = match std::fs::read(&input) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("wasm2uplc: cannot read {input}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let module = match parse_module(&bytes) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("wasm2uplc: {e}");
            return ExitCode::FAILURE;
        }
    };
    let cfg = LowerConfig {
        mem_bytes: mem_size,
    };
    let prog = match lower_module(&module, &cfg) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("wasm2uplc: {e}");
            return ExitCode::FAILURE;
        }
    };
    let flat = uplcrane::encode_program(&prog);
    if let Err(e) = std::fs::write(&output, &flat) {
        eprintln!("wasm2uplc: cannot write {output}: {e}");
        return ExitCode::FAILURE;
    }
    eprintln!(
        "wasm2uplc: {} functions, {} -> {} bytes flat ({output})",
        module.code.len(),
        bytes.len(),
        flat.len()
    );
    ExitCode::SUCCESS
}
