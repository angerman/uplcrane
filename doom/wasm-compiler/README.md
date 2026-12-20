# uplcrane-wasm-compiler

Browser-loadable build of the uplcrane UPLC-to-WASM compiler
(`wasm32-unknown-unknown` cdylib). Exports `alloc`, `dealloc`,
`compile_flat(ptr, len) -> out_len`, `out_ptr()`, `last_err_ptr()`,
`last_err_len()` — see `src/lib.rs` for the host protocol.

Build (needs nightly `rust-src` for `-Z build-std`; the large
stack is required because flat decoding + IR lowering recurse
thousands of frames deep and wasm32 has no threads):

```sh
export PATH="/Users/angerman/.rustup/toolchains/nightly-2026-09-04-aarch64-apple-darwin/bin:/run/current-system/sw/bin:$PATH"
export DYLD_LIBRARY_PATH="/Users/angerman/.rustup/toolchains/nightly-2026-09-04-aarch64-apple-darwin/lib:$DYLD_LIBRARY_PATH"
export RUSTFLAGS="-C link-arg=-zstack-size=67108864"
cargo build --release --target wasm32-unknown-unknown \
  -Z build-std=core,alloc,std -p uplcrane-wasm-compiler
cp target/wasm32-unknown-unknown/release/uplcrane_wasm_compiler.wasm \
  doom/web/uplcrane_wasm.wasm
```

(`DYLD_LIBRARY_PATH` works around a toolchain-local
`rust-lld`/`libLLVM.dylib` rpath issue on this machine.)
