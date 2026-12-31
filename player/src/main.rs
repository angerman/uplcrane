//! `uplcrane-player` binary entry point: CLI parsing, the
//! `pack` subcommand, headless capture mode, and the GUI.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use uplcrane_player::runtime::{ClockMode, ReplayVerification, run_headless};
use uplcrane_player::zflat::{PackOptions, pack_zflat, sha256_hex};

/// Framebuffer shader mode selected on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ShaderArg {
    Pixel,
    Scanlines,
    Crt,
}

/// Tic clock selected on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ClockArg {
    Native,
    #[value(name = "35")]
    Hz35,
    #[value(name = "60")]
    Hz60,
    Uncapped,
}

impl From<ClockArg> for ClockMode {
    fn from(arg: ClockArg) -> Self {
        match arg {
            ClockArg::Native => ClockMode::Native,
            ClockArg::Hz35 => ClockMode::Hz35,
            ClockArg::Hz60 => ClockMode::Hz60,
            ClockArg::Uncapped => ClockMode::Uncapped,
        }
    }
}

/// Arguments for `uplcrane-player pack`.
#[derive(Debug, Clone, clap::Args)]
pub struct PackArgs {
    #[arg(long)]
    pub program: PathBuf,
    #[arg(long)]
    pub asset: Option<PathBuf>,
    #[arg(long)]
    pub title: Option<String>,
    #[arg(long)]
    pub abi: Option<String>,
    #[arg(long)]
    pub asset_addr: Option<usize>,
    #[arg(long)]
    pub mem_mib: Option<usize>,
    #[arg(long)]
    pub width: Option<u32>,
    #[arg(long)]
    pub height: Option<u32>,
    #[arg(long)]
    pub clock_hz: Option<u32>,
    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new([
        "doom", "descent", "snes", "redalert", "clayfighter", "default"
    ]))]
    pub keymap: Option<String>,
    #[arg(short = 'o', long)]
    pub output: PathBuf,
}

/// Subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Pack a raw `.flat` program (+ optional asset) into a
    /// `.zflat` v1 cartridge.
    Pack(PackArgs),
}

/// UPLCrane player for `.flat` programs and `.zflat` cartridges.
#[derive(Debug, Clone, Parser)]
#[command(name = "uplcrane-player", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Cartridge to load (`.zflat` or `.flat`).
    pub cartridge: Option<PathBuf>,

    /// Optional game asset pack (`.wad`, `.sfc`, `.dhb1`, …).
    #[arg(long)]
    pub asset: Option<PathBuf>,

    /// Headless capture: run tics and write a PNG, no window.
    #[arg(long)]
    pub headless_shot: Option<PathBuf>,

    /// Tic count for headless mode.
    #[arg(long, default_value_t = 120)]
    pub tics: u64,

    /// Deterministic self-test: boot the real engine headless
    /// (no GPU, no window), run tics, require a non-zero
    /// framebuffer and bit-exact rebuild parity, print one
    /// summary line, exit 0 on pass.
    #[arg(long, value_name = "CART")]
    pub self_test: Option<PathBuf>,

    /// Tic count for `--self-test` (60 covers SNES attract and
    /// DOOM demo paths deterministically).
    #[arg(long, default_value_t = 60)]
    pub self_test_tics: u64,

    /// Headless mode: reboot from tic 0 and assert bit-exact
    /// SHA-256 parity with the first run.
    #[arg(long)]
    pub verify_replay: bool,

    /// Initial shader mode for the GUI.
    #[arg(long, value_enum)]
    pub shader: Option<ShaderArg>,

    /// Initial tic clock for the GUI.
    #[arg(long, value_enum)]
    pub clock: Option<ClockArg>,
}

fn strip_macos_psn(args: Vec<String>) -> Vec<String> {
    // Finder launches pass a `-psn_<pid>_<n>` argument; the
    // cartridge path (if any) follows it.
    let mut out = Vec::with_capacity(args.len());
    for (i, arg) in args.into_iter().enumerate() {
        if i > 0 && arg.starts_with("-psn_") {
            continue;
        }
        out.push(arg);
    }
    out
}

fn main() -> ExitCode {
    let argv = strip_macos_psn(std::env::args().collect());
    let cli = Cli::parse_from(argv);

    if let Some(Command::Pack(args)) = &cli.command {
        return run_pack(args);
    }

    if let Some(png) = &cli.headless_shot {
        return run_headless_cli(&cli, png);
    }

    if let Some(cart) = &cli.self_test {
        return run_self_test(cart, cli.self_test_tics);
    }

    let shader = cli.shader.map(|s| match s {
        ShaderArg::Pixel => uplcrane_player::gpu::ShaderMode::Pixel,
        ShaderArg::Scanlines => uplcrane_player::gpu::ShaderMode::Scanlines,
        ShaderArg::Crt => uplcrane_player::gpu::ShaderMode::Crt,
    });
    match uplcrane_player::gui::run_gui(
        cli.cartridge.clone(),
        cli.asset.clone(),
        shader,
        cli.clock.map(ClockMode::from),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("uplcrane-player: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run_pack(args: &PackArgs) -> ExitCode {
    let opts = PackOptions {
        program: args.program.clone(),
        asset: args.asset.clone(),
        output: args.output.clone(),
        title: args.title.clone(),
        abi: args.abi.clone(),
        asset_addr: args.asset_addr,
        mem_mib: args.mem_mib,
        width: args.width,
        height: args.height,
        clock_hz: args.clock_hz,
        keymap: args.keymap.clone(),
    };
    match pack_zflat(&opts) {
        Ok(report) => {
            println!("wrote {}", report.output_path.display());
            println!("title: {}", report.manifest.title.as_deref().unwrap_or(""));
            println!("program: {} bytes sha256={}", report.program_size, report.program_sha256);
            match (report.asset_size, &report.asset_sha256) {
                (Some(size), Some(sha)) => {
                    println!("asset: {} bytes sha256={sha} ({} bytes)", report.manifest.asset.as_deref().unwrap_or(""), size);
                }
                _ => println!("asset: none"),
            }
            println!("compressed: {} bytes", report.compressed_size);
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("uplcrane-player pack: {msg}");
            ExitCode::FAILURE
        }
    }
}

/// `--self-test <cart>`: deterministic smoke test on the real
/// engine. Boots headless, runs `tics` tics, requires a
/// non-blank framebuffer/state record and bit-exact parity
/// with a fresh rebuild from tic 0, then prints one summary
/// line. Exit 0 only when every check passes.
fn run_self_test(cart: &PathBuf, tics: u64) -> ExitCode {
    match run_headless(cart, None, tics, None, true) {
        Ok(report) => {
            // A blank guest proves nothing: the frame (or state
            // record) hash must differ from the empty hash and
            // from the all-zeroes hash at the frame size.
            let zero_len = report.width as usize * report.height as usize * 4;
            let zero_hash = sha256_hex(&vec![0u8; zero_len.max(1)]);
            let empty_hash = sha256_hex(&[]);
            let nonzero = !report.frame_sha256.is_empty()
                && report.frame_sha256 != zero_hash
                && report.frame_sha256 != empty_hash;
            match (&report.verify, nonzero) {
                (Some(ReplayVerification::Match { sha256, .. }), true) => {
                    println!(
                        "SELF-TEST PASS title={:?} kind={} tics={} gametic={} frame_sha256={sha256} {}x{}",
                        report.title,
                        report.kind,
                        report.tics,
                        report.gametic,
                        report.width,
                        report.height,
                    );
                    ExitCode::SUCCESS
                }
                (Some(ReplayVerification::Mismatch { expected, actual, .. }), _) => {
                    eprintln!(
                        "SELF-TEST FAIL title={:?}: replay mismatch after {tics} tics (expected {expected}, actual {actual})",
                        report.title
                    );
                    ExitCode::FAILURE
                }
                (_, false) => {
                    eprintln!(
                        "SELF-TEST FAIL title={:?}: blank framebuffer after {tics} tics (frame_sha256={})",
                        report.title, report.frame_sha256
                    );
                    ExitCode::FAILURE
                }
                (other, _) => {
                    eprintln!(
                        "SELF-TEST FAIL title={:?}: no replay verdict ({other:?})",
                        report.title
                    );
                    ExitCode::FAILURE
                }
            }
        }
        Err(msg) => {
            eprintln!("SELF-TEST FAIL {}: {msg}", cart.display());
            ExitCode::FAILURE
        }
    }
}

fn run_headless_cli(cli: &Cli, png: &PathBuf) -> ExitCode {
    let Some(cartridge) = &cli.cartridge else {
        eprintln!("uplcrane-player: --headless-shot requires a cartridge path");
        return ExitCode::from(2);
    };
    match run_headless(
        cartridge,
        cli.asset.as_deref(),
        cli.tics,
        Some(png),
        cli.verify_replay,
    ) {
        Ok(report) => {
            println!("cartridge: {} ({})", report.cartridge_path.display(), report.source_format);
            println!("title: {}", report.title);
            println!("kind: {} {}x{}", report.kind, report.width, report.height);
            if report.is_state_snapshot {
                println!("snapshot: state record (diagnostic PNG)");
            }
            println!("tics: {} gametic: {}", report.tics, report.gametic);
            println!("frame_sha256: {}", report.frame_sha256);
            if let Some(path) = &report.png_path {
                println!("png: {} ({} bytes, {} distinct colors)", path.display(), report.png_bytes, report.distinct_colors);
            }
            println!(
                "timings ms: decode={:.1} ir_lower={:.1} jit_init={:.1} guest_init={:.1}",
                report.decode_ms, report.ir_lower_ms, report.jit_init_ms, report.guest_init_ms
            );
            println!(
                "jit: {}/{} funcs, {} code bytes",
                report.compiled_funcs, report.total_funcs, report.code_bytes
            );
            match &report.verify {
                Some(ReplayVerification::Match { tics, sha256, elapsed_ms }) => {
                    println!("verify-replay: MATCH tics={tics} sha256={sha256} elapsed_ms={elapsed_ms:.1}");
                    ExitCode::SUCCESS
                }
                Some(ReplayVerification::Mismatch { tics, expected, actual }) => {
                    println!("verify-replay: MISMATCH tics={tics}");
                    println!("  expected sha256={expected}");
                    println!("  actual   sha256={actual}");
                    ExitCode::FAILURE
                }
                None => ExitCode::SUCCESS,
            }
        }
        Err(msg) => {
            eprintln!("uplcrane-player: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pack_subcommand() {
        let cli = Cli::try_parse_from([
            "uplcrane-player", "pack", "--program", "game.flat", "--asset", "game.wad",
            "--keymap", "doom", "-o", "game.zflat",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Pack(args)) => {
                assert_eq!(args.program, PathBuf::from("game.flat"));
                assert_eq!(args.asset, Some(PathBuf::from("game.wad")));
                assert_eq!(args.keymap.as_deref(), Some("doom"));
                assert_eq!(args.output, PathBuf::from("game.zflat"));
            }
            other => panic!("expected pack subcommand, got {other:?}"),
        }
    }

    #[test]
    fn parses_player_positional_and_flags() {
        let cli = Cli::try_parse_from([
            "uplcrane-player", "game.zflat", "--asset", "x.wad", "--tics", "75",
            "--verify-replay", "--shader", "crt", "--clock", "60",
        ])
        .unwrap();
        assert_eq!(cli.cartridge, Some(PathBuf::from("game.zflat")));
        assert_eq!(cli.tics, 75);
        assert!(cli.verify_replay);
        assert_eq!(cli.shader, Some(ShaderArg::Crt));
        assert_eq!(cli.clock, Some(ClockArg::Hz60));
    }

    #[test]
    fn parses_every_shader_mode() {
        for (name, want) in [
            ("pixel", ShaderArg::Pixel),
            ("scanlines", ShaderArg::Scanlines),
            ("crt", ShaderArg::Crt),
        ] {
            let cli = Cli::try_parse_from(["uplcrane-player", "--shader", name]).unwrap();
            assert_eq!(cli.shader, Some(want));
        }
        assert!(Cli::try_parse_from(["uplcrane-player", "--shader", "blur"]).is_err());
    }

    #[test]
    fn parses_self_test_flag_with_default_tics() {
        let cli = Cli::try_parse_from(["uplcrane-player", "--self-test", "game.zflat"]).unwrap();
        assert_eq!(cli.self_test, Some(PathBuf::from("game.zflat")));
        assert_eq!(cli.self_test_tics, 60);
        let cli = Cli::try_parse_from([
            "uplcrane-player",
            "--self-test",
            "game.zflat",
            "--self-test-tics",
            "35",
        ])
        .unwrap();
        assert_eq!(cli.self_test_tics, 35);
    }

    #[test]
    fn strips_macos_psn_arg() {
        let argv = strip_macos_psn(vec![
            "uplcrane-player".to_string(),
            "-psn_0_12345".to_string(),
            "/tmp/game.zflat".to_string(),
        ]);
        let cli = Cli::try_parse_from(argv).unwrap();
        assert_eq!(cli.cartridge, Some(PathBuf::from("/tmp/game.zflat")));
    }
}
