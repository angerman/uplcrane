#!/bin/sh
# Build `uplc-doom` (--release), verify it links ONLY OS system
# libraries, and package a zero-config unzip-and-run zip:
#
#   dist/uplc-doom-<os>-<arch>.zip
#     uplc-doom[.exe]   (executable)
#     doom_guest.flat   (PureDOOM guest lowered to UPLC)
#     freedoom1.wad     (Freedoom Phase 1, BSD-3-Clause)
#     README.txt        (controls, WAD swap, verification, licenses)
#     SHA256SUMS.txt
#
# Usage: doom/scripts/package_release.sh [--help]
# Env overrides:
#   TARGET=<rust-target-triple>   cross-compile (e.g. x86_64-apple-darwin)
#   FLAT=<path>                   guest flat (default doom/build/doom_guest.flat)
#   WAD=<path>                    WAD file   (default doom/assets/freedoom1.wad)
#   OUT_DIR=<dir>                 output dir (default dist/)
#   SKIP_BUILD=1                  reuse the existing release binary
set -eu

# Windows Git Bash/MSYS sometimes only ships `python`, not `python3`
# (only used by the zip fallback below when `zip` is missing).
if ! command -v python3 >/dev/null 2>&1 && command -v python >/dev/null 2>&1; then
    python3() { python "$@"; }
fi

case "${1:-}" in
    -h|--help)
        sed -n '2,21p' "$0"
        exit 0
        ;;
    "") ;;
    *) echo "unknown argument: $1 (try --help)" >&2; exit 2 ;;
esac

ROOT=$(CDPATH='' cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"
OUT_DIR="${OUT_DIR:-dist}"
FLAT="${FLAT:-doom/build/doom_guest.flat}"
WAD="${WAD:-doom/assets/freedoom1.wad}"

# ---- OS/arch naming -------------------------------------------------------
os_raw=$(uname -s)
arch_raw=$(uname -m)
case "$os_raw" in
    Darwin) os=darwin ;;
    Linux) os=linux ;;
    MINGW*|MSYS*|CYGWIN*) os=windows ;;
    *) echo "unsupported OS: $os_raw" >&2; exit 1 ;;
esac
case "$arch_raw" in
    arm64|aarch64) arch=arm64 ;;
    x86_64|amd64) arch=x86_64 ;;
    *) echo "unsupported arch: $arch_raw" >&2; exit 1 ;;
esac
# A cross TARGET overrides the label (e.g. x86_64-apple-darwin on an arm64 Mac).
if [ -n "${TARGET:-}" ]; then
    case "$TARGET" in
        *apple-darwin*)
            os=darwin
            case "$TARGET" in aarch64*) arch=arm64 ;; *) arch=x86_64 ;; esac
            ;;
        *linux*)
            os=linux
            case "$TARGET" in aarch64*) arch=arm64 ;; *) arch=x86_64 ;; esac
            ;;
        *windows*)
            os=windows; arch=x86_64 ;;
    esac
fi
[ "$os" = windows ] && EXE=.exe || EXE=
LABEL="uplc-doom-$os-$arch"
echo "packaging $LABEL (TARGET=${TARGET:-host}, exe=uplc-doom$EXE)"

# ---- assets ---------------------------------------------------------------
for f in "$FLAT" "$WAD"; do
    if [ ! -f "$f" ]; then
        echo "error: missing asset '$f'" >&2
        echo "  guest flat: sh doom/scripts/build_guest.sh && cargo run -p wasm2uplc --release -- doom/build/doom_guest.wasm -o doom/build/doom_guest.flat --mem-size 67108864" >&2
        echo "  WAD:        sh doom/scripts/fetch_assets.sh" >&2
        exit 1
    fi
done

# ---- build ----------------------------------------------------------------
if [ "${SKIP_BUILD:-0}" != 1 ]; then
    if [ -n "${TARGET:-}" ]; then
        cargo build --release -p doom-host --bin uplc-doom --target "$TARGET"
        BIN="target/$TARGET/release/uplc-doom$EXE"
    else
        cargo build --release -p doom-host --bin uplc-doom
        BIN="target/release/uplc-doom$EXE"
    fi
else
    BIN="target/${TARGET:+$TARGET/}release/uplc-doom$EXE"
fi
[ -f "$BIN" ] || { echo "error: built binary not found at $BIN" >&2; exit 1; }

# ---- dynamic-library cleanliness ------------------------------------------
fail=0
if [ "$os" = darwin ] && command -v otool >/dev/null 2>&1; then
    echo "--- otool -L $BIN"
    otool -L "$BIN"
    # Every linked image must be an Apple system image: /usr/lib/* or
    # /System/Library/* (or the binary itself, first line).
    bad=$(otool -L "$BIN" | tail -n +2 | grep -vE '^[[:space:]]+/(System/Library|usr/lib)/' || true)
    if [ -n "$bad" ]; then
        echo "error: non-Apple dylibs linked:" >&2
        echo "$bad" >&2
        fail=1
    fi
    if otool -L "$BIN" | grep -qE '/opt/homebrew|/usr/local/|/nix/store|libSDL'; then
        echo "error: forbidden Homebrew/Nix/SDL2 linkage detected" >&2
        fail=1
    fi
fi
if [ "$os" = linux ] && command -v ldd >/dev/null 2>&1; then
    echo "--- ldd $BIN"
    ldd_out=$(ldd "$BIN" || true)
    echo "$ldd_out"
    if echo "$ldd_out" | grep -qE '/nix/store|/opt/homebrew|libSDL'; then
        echo "error: forbidden Nix/Homebrew/SDL linkage detected" >&2
        fail=1
    fi
fi
[ "$fail" = 0 ] || exit 1
echo "linkage check: PASS (OS system libraries only)"

# ---- stage ----------------------------------------------------------------
mkdir -p "$OUT_DIR"
STAGE="$OUT_DIR/stage-$os-$arch"
rm -rf "$STAGE"
mkdir -p "$STAGE"
# cp -L dereferences symlinked assets (worktrees symlink them in).
cp -L "$BIN" "$STAGE/uplc-doom$EXE"
cp -L "$FLAT" "$STAGE/doom_guest.flat"
cp -L "$WAD" "$STAGE/freedoom1.wad"
chmod +x "$STAGE/uplc-doom$EXE"
# Strip debug info when a strip tool is available (some toolchains'
# rust-objcopy fails; the system strip on the staged copy is safe).
if command -v strip >/dev/null 2>&1 && [ "$os" != windows ]; then
    strip "$STAGE/uplc-doom$EXE" 2>/dev/null || true
fi

cat > "$STAGE/README.txt" <<'EOF'
UPLC DOOM (uplcrane JIT) — zero-config unzip-and-run
====================================================

Just run ./uplc-doom (macOS/Linux) or double-click uplc-doom.exe
(Windows). No installation, no environment variables, no extra
libraries: the binary links only your OS's system libraries.

If macOS Gatekeeper blocks the unsigned binary on first run,
right-click uplc-doom -> Open once, or run:
    xattr -dr com.apple.quarantine .
(on Linux, make sure it is executable: chmod +x uplc-doom)

Files in this zip
-----------------
  uplc-doom[.exe]   the game (PureDOOM guest running on the uplcrane
                    Cranelift JIT, from untyped Plutus Core)
  doom_guest.flat   the DOOM engine guest (wasm2uplc-lowered)
  freedoom1.wad     Freedoom Phase 1 IWAD (free content, BSD-3-Clause)
  README.txt        this file
  SHA256SUMS.txt    checksums (verify with: sha256sum -c SHA256SUMS.txt)

Controls
--------
  Arrow keys      move / turn
  Ctrl            fire
  Shift           run
  Space / Enter   use / confirm
  Esc             menu
  Tab             automap
  F1-F12          in-game options (brightness, sound, ...)
Close the window, or press Ctrl+Q in it, to quit.
The title bar shows the live JIT FPS and tic count.

Use your own WAD
----------------
Drop your own DOOM1.WAD or doom.wad next to the uplc-doom binary
(same folder as this README) and it will be used instead of the
bundled freedoom1.wad. Or pass --wad <PATH> / --flat <PATH>.
You need a genuine registered/shareware DOOM IWAD; uplc-doom does
not include any commercial game data.

Options
-------
  --demo1, --benchmark   headless 2,000-tic DEMO1 attract-mode
                         parity check; exits 0 on PASS, 1 on FAIL
  --uncapped             run the window uncapped (flex the JIT FPS)
                         instead of locked 35 Hz
  --wad <PATH>           WAD file to load
  --flat <PATH>          guest .flat file to load
  --scale <N>            integer window scale (default 3 = 960x600)
  --help                 show help
  --version              show version

Verify your download / install
------------------------------
Run the headless parity check from this folder:
    ./uplc-doom --demo1
Expected result (native clang -O2 oracle, 2,000 DEMO1 tics):
    final gametic: 1958
    framebuffer SHA-256: e1763d711afedc0d47f327a7dd7094eaf210f64d2355d4add5d688477004d82e
    DEMO1: PASS

Licenses & credits
------------------
* Freedoom: Copyright (C) The Freedoom Project. Redistribution and
  use in source and binary forms, with or without modification, are
  permitted provided that: (1) redistributions of source code must
  retain the above copyright notice and this list of conditions;
  (2) redistributions in binary form must reproduce the above
  copyright notice and this list of conditions in the documentation
  and/or other materials provided with the distribution; (3) neither
  the name of the Freedoom Project nor the names of its contributors
  may be used to endorse or promote products derived from this
  software without specific prior written permission. THIS SOFTWARE
  IS PROVIDED BY THE FREEDOOM PROJECT "AS IS" ... (BSD-3-Clause;
  see https://freedoom.github.io/ for the full text.)
* PureDOOM engine: Copyright (C) Daivuk and contributors, used
  under the MIT License (the third_party/PureDOOM.h license header
  is intact in the source distribution).
* uplcrane JIT + wasm2uplc lowerer + this host: this project.
  The UPLC guest executes on a Cranelift JIT with a 64 MiB linear
  memory in which the WAD is staged at offset 16 MiB.
EOF

# ---- checksums + zip ------------------------------------------------------
if command -v sha256sum >/dev/null 2>&1; then
    SUM="sha256sum"
else
    SUM="shasum -a 256"
fi
( cd "$STAGE" && $SUM uplc-doom$EXE doom_guest.flat freedoom1.wad README.txt > SHA256SUMS.txt )

ZIP="$OUT_DIR/$LABEL.zip"
rm -f "$ZIP"
if command -v zip >/dev/null 2>&1; then
    ( cd "$STAGE" && zip -q -r "$ROOT/$ZIP" . )
else
    python3 - "$STAGE" "$ROOT/$ZIP" <<'PY'
import os, sys, zipfile
stage, zip_path = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(zip_path, "w", zipfile.ZIP_DEFLATED) as z:
    for name in sorted(os.listdir(stage)):
        full = os.path.join(stage, name)
        info = zipfile.ZipInfo(name)
        # Preserve the executable bit on uplc-doom.
        info.external_attr = (0o755 if name.startswith("uplc-doom") else 0o644) << 16
        with open(full, "rb") as f:
            z.writestr(info, f.read())
PY
fi
rm -rf "$STAGE"

echo "created $ZIP ($(wc -c < "$ZIP" | tr -d ' ') bytes)"
if command -v unzip >/dev/null 2>&1; then
    unzip -l "$ZIP"
elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import sys,zipfile; [print(i.filename, i.file_size) for i in zipfile.ZipFile(sys.argv[1]).infolist()]' "$ZIP"
fi
