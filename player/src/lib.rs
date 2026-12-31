//! `uplcrane-player` library: `.zflat` v1 cartridges, the
//! unified `.flat` loader, input translation, the JIT worker
//! runtime, and headless capture. Every rendered frame comes
//! from executing the real `.flat` program on uplcrane's
//! Cranelift Lazy Tier-2 JIT.

pub mod audio;
pub mod cartridge;
pub mod gpu;
pub mod gui;
pub mod input;
pub mod logo;
pub mod runtime;
pub mod shelf;
pub mod swiss;
pub mod theme;
pub mod ui;
pub mod zflat;
