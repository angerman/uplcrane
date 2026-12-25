#!/bin/sh
# run_productized.sh — native oracle vs UPLCrane Tier-2 comparison
# for the productized guest: mixed C99 (productized_c.c) + C++17
# (cpp_productized.cpp) through uplccxx with -Os, --gc-sections,
# and a custom --export set, using the standard freestanding
# headers (<new>, <cstdint>, <cstring>, <algorithm>,
# uplcxx_fixed.hpp, uplcxx_fb.hpp).
set -eu
cd "$(dirname "$0")/../.."
mkdir -p uplcxx/build

NATIVE_CLANG="${NATIVE_CLANG:-/usr/bin/clang++}"
[ -x "$NATIVE_CLANG" ] || NATIVE_CLANG=clang++
echo "== native oracle ($NATIVE_CLANG)"
# Compile the C99 TU with the C driver: clang++ would otherwise
# treat .c as C++ under -std=c++17 and mangle uplc_c_probe.
NATIVE_CC=$(dirname "$NATIVE_CLANG")/clang
[ -x "$NATIVE_CC" ] || NATIVE_CC=clang
"$NATIVE_CC" -O2 -std=c11 -fno-builtin -w -I uplcxx/include \
    -c uplcxx/tests/productized_c.c -o uplcxx/build/productized_c.o
"$NATIVE_CLANG" -O2 -std=c++17 -fno-exceptions -fno-rtti \
    -fno-threadsafe-statics -fno-builtin -w -I uplcxx/include \
    uplcxx/build/productized_c.o uplcxx/tests/cpp_productized.cpp \
    uplcxx/tests/cpp_productized_main.cpp \
    uplcxx/src/uplcxx_rt.cpp -o uplcxx/build/cpp_productized_ref
NATIVE_OUT=$(./uplcxx/build/cpp_productized_ref)
echo "native: $NATIVE_OUT"

echo "== wasm32 -> .flat (uplccxx, mixed C/C++, -Os, gc-sections)"
./uplcxx/uplccxx uplcxx/tests/productized_c.c uplcxx/tests/cpp_productized.cpp \
    -o uplcxx/build/cpp_productized.flat \
    -I uplcxx/include -DUPLCXX_PRODUCTIZED=1 -Os --gc-sections \
    --export doom_guest_init --export doom_guest_tick \
    --export doom_guest_fb_ptr --export doom_guest_gametic \
    --export uplc_extra_probe --emit-stats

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
    uplcxx/build/cpp_productized.flat 100 33554432 2>/dev/null)
echo "$WASM_OUT"
WASM_LINE=$(echo "$WASM_OUT" | grep '^gametic=')
echo "wasm:   $WASM_LINE"
[ "$NATIVE_OUT" = "$WASM_LINE" ] || {
    echo "run_productized: FAIL native != wasm" >&2; exit 1;
}
echo "run_productized: PASS (native == UPLCrane Tier-2, bit-identical)"
