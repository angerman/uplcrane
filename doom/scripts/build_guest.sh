#!/bin/sh
# Build doom/c/doom_guest.c -> doom/build/doom_guest.wasm (wasm32, -nostdlib)
# and doom/build/doom_ref (native clang -O2), then print wasm stats.
# Toolchain discovery: $CLANG/wasm-ld on PATH, else the nix-store
# emscripten LLVM, else nix-shell. Override with CLANG=/path/to/clang
# MEM_BYTES=67108864 (default 33554432 = 32 MiB, the uplcrane linear mem).
set -eu
cd "$(dirname "$0")/.."
mkdir -p build

WASM_LD=""
if [ -n "${CLANG:-}" ]; then
    CLANG_BIN="$CLANG"
elif command -v clang >/dev/null 2>&1 && command -v wasm-ld >/dev/null 2>&1; then
    CLANG_BIN=clang
else
    for d in /nix/store/*emscripten-llvm*/bin /nix/store/*clang-*/bin; do
        if [ -x "$d/clang" ] && [ -x "$d/wasm-ld" ]; then
            CLANG_BIN="$d/clang"; WASM_LD="$d"; break
        fi
    done
fi
if [ -z "${CLANG_BIN:-}" ]; then
    echo "no wasm32 clang found; trying nix-shell..." >&2
    exec nix-shell -p llvmPackages.clang-unwrapped lld --run "sh $0 $*"
fi
[ -n "$WASM_LD" ] && PATH="$WASM_LD:$PATH" && export PATH
echo "clang: $CLANG_BIN ($($CLANG_BIN --version | head -1))"

MEM_BYTES="${MEM_BYTES:-33554432}"
echo "building doom/build/doom_guest.wasm (initial=max=${MEM_BYTES} bytes)"
"$CLANG_BIN" --target=wasm32 -O2 -std=gnu11 -fno-builtin -w -nostdlib \
    -Wl,--no-entry -Wl,--export-memory \
    -Wl,--export=doom_guest_init -Wl,--export=doom_guest_tick \
    -Wl,--export=doom_guest_fb_ptr -Wl,--export=doom_guest_gametic \
    -Wl,--export=doom_guest_sound_ptr \
    -Wl,--export=doom_guest_key_down -Wl,--export=doom_guest_key_up -Wl,--export=doom_guest_init_net -Wl,--export=doom_guest_net_tick \
    -Wl,--initial-memory="$MEM_BYTES" -Wl,--max-memory="$MEM_BYTES" \
    -Wl,-z,stack-size=65536 -Wl,--stack-first \
    c/doom_guest.c -o build/doom_guest.wasm

echo "building doom/build/doom_ref (native clang -O2)"
NATIVE_CLANG="${NATIVE_CLANG:-/usr/bin/clang}"
[ -x "$NATIVE_CLANG" ] || NATIVE_CLANG=clang
"$NATIVE_CLANG" -O2 -std=gnu11 -fno-builtin -w c/doom_guest.c c/doom_ref_main.c -o build/doom_ref

python3 scripts/wasm_stats.py build/doom_guest.wasm
