#!/bin/sh
# run_stress.sh — native oracle vs UPLCrane Tier-2 comparison.
# Builds cpp_stress_ref (native), builds cpp_stress.flat via uplccxx,
# runs the flat on Tier-2 (cpp_host example), and asserts the
# checksum / gametic / framebuffer hash match exactly.
set -eu
cd "$(dirname "$0")/../.."
mkdir -p uplcxx/build

NATIVE_CLANG="${NATIVE_CLANG:-/usr/bin/clang++}"
[ -x "$NATIVE_CLANG" ] || NATIVE_CLANG=clang++
echo "== native oracle ($NATIVE_CLANG)"
"$NATIVE_CLANG" -O2 -std=c++17 -fno-exceptions -fno-rtti \
    -fno-threadsafe-statics -fno-builtin -w -I uplcxx/include \
    uplcxx/tests/cpp_stress.cpp uplcxx/tests/cpp_stress_main.cpp \
    uplcxx/src/uplcxx_rt.cpp -o uplcxx/build/cpp_stress_ref
NATIVE_OUT=$(./uplcxx/build/cpp_stress_ref)
echo "native: $NATIVE_OUT"

echo "== wasm32 -> .flat (uplccxx)"
./uplcxx/uplccxx uplcxx/tests/cpp_stress.cpp -o uplcxx/build/cpp_stress.flat

echo "== UPLCrane Tier-2 (cpp_host)"
CARGO_BIN="${CARGO:-}"
if [ -z "$CARGO_BIN" ] && ! command -v cargo >/dev/null 2>&1; then
    for cand in "$HOME"/.rustup/toolchains/*/bin/cargo "$HOME/.cargo/bin/cargo"; do
        if [ -x "$cand" ]; then CARGO_BIN=$cand; break; fi
    done
fi
CARGO_BIN="${CARGO_BIN:-cargo}"
PATH="$(dirname "$(command -v "$CARGO_BIN" 2>/dev/null || echo "$CARGO_BIN")"):$PATH"; export PATH
WASM_OUT=$("$CARGO_BIN" run -p wasm2uplc --release -q --example cpp_host -- \
    uplcxx/build/cpp_stress.flat 100 33554432 2>/dev/null)
echo "$WASM_OUT"
WASM_LINE=$(echo "$WASM_OUT" | grep '^gametic=')
echo "wasm:   $WASM_LINE"
[ "$NATIVE_OUT" = "$WASM_LINE" ] || {
    echo "run_stress: FAIL native != wasm" >&2; exit 1;
}
echo "run_stress: PASS (native == UPLCrane Tier-2, bit-identical)"
