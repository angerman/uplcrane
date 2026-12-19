#!/bin/sh
# Build all 7 Hydra DOOM polyglot modules (v0.9.0 M4) into
# doom/build/hydra_modules/ (gitignored: *.flat/*.uplc binaries are
# never committed; sources are checked in under doom/hydra_modules/).
#
# Sources: checked-in copies of CABOL M3 `feat/v09-m3-hydra-doom-suite`
# examples/hydra_doom/* (plus examples/uplc_c/ledger.uph for uplC).
# If a checked-in source is missing, it is re-extracted read-only from
# the CABOL repo via `git -C $CABOL_DIR show $CABOL_BRANCH:<path>`
# (the CABOL tree is never modified).
#
# Compilers: pre-built CABOL-family binaries under
#   $CABOL_DIR/_build/default/src/...
# (override with CABOL_EXE, PASCARD_EXE, CARDALOG_EXE, CARDAQL_EXE,
#  UPLCC_EXE, KARDA_EXE, ADABASIC_EXE). Validators compile in the
# checked track (--checked=all -O3) to .uplc + .flat. The two
# off-chain uplcrane-v1-ext modules (Karda, AdaBasic) compile to
# .uplc; their .flat is produced by uplcrane's own encoder via
# `hydra-doom-host --encode-flat` because the CABOL flat encoder
# refuses uplcrane-ext builtins (ffiCall).
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
SRC="$ROOT/doom/hydra_modules"
OUT="$ROOT/doom/build/hydra_modules"
CABOL_DIR=${CABOL_DIR:-"$ROOT/../cabol"}
CABOL_BRANCH=${CABOL_BRANCH:-feat/v09-m3-hydra-doom-suite}
B="$CABOL_DIR/_build/default/src"

CABOL_EXE=${CABOL_EXE:-"$B/cabol.exe"}
PASCARD_EXE=${PASCARD_EXE:-"$B/pascard/pascard_main.exe"}
CARDALOG_EXE=${CARDALOG_EXE:-"$B/cardalog/cardalog_main.exe"}
CARDAQL_EXE=${CARDAQL_EXE:-"$B/cardaql/cardaql_main.exe"}
UPLCC_EXE=${UPLCC_EXE:-"$B/uplc_c/uplcc_main.exe"}
KARDA_EXE=${KARDA_EXE:-"$B/karda/karda_main.exe"}
ADABASIC_EXE=${ADABASIC_EXE:-"$B/adabasic/adabasic_main.exe"}

mkdir -p "$SRC" "$OUT"

# Re-extract any missing checked-in source from the CABOL M3 branch.
extract() { # <branch-path> <dest>
    if [ ! -f "$SRC/$2" ]; then
        echo "extracting $2 from $CABOL_DIR@$CABOL_BRANCH"
        git -C "$CABOL_DIR" show "$CABOL_BRANCH:$1" > "$SRC/$2"
    fi
}
extract examples/hydra_doom/hydra_doom_schema.json hydra_doom_schema.json
extract examples/hydra_doom/escrow_settlement.cabol escrow_settlement.cabol
extract examples/hydra_doom/match_lobby.pascard match_lobby.pascard
extract examples/hydra_doom/referee_anticheat.clog referee_anticheat.clog
extract examples/hydra_doom/ticbatch_codec.upc ticbatch_codec.upc
extract examples/hydra_doom/treasury_auditor.upql treasury_auditor.upql
extract examples/hydra_doom/telemetry_forensics.karda telemetry_forensics.karda
extract examples/hydra_doom/match_orchestrator.abas match_orchestrator.abas
extract examples/uplc_c/ledger.uph ledger.uph

for exe in "$CABOL_EXE" "$PASCARD_EXE" "$CARDALOG_EXE" "$CARDAQL_EXE" "$UPLCC_EXE" "$KARDA_EXE" "$ADABASIC_EXE"; do
    if [ ! -x "$exe" ]; then
        echo "error: compiler not found/executable: $exe" >&2
        echo "build CABOL first or override the *_EXE env vars" >&2
        exit 1
    fi
done

echo "== CABOL escrow_settlement (Spending)"
"$CABOL_EXE" compile --checked=all -O3 -o "$OUT/escrow_settlement.uplc" "$SRC/escrow_settlement.cabol"
"$CABOL_EXE" compile --checked=all --flat -O3 -o "$OUT/escrow_settlement.flat" "$SRC/escrow_settlement.cabol"

echo "== PasCard match_lobby (Spending)"
"$PASCARD_EXE" compile "$SRC/match_lobby.pascard" -o "$OUT/match_lobby.uplc" --checked=all -O3
"$PASCARD_EXE" compile "$SRC/match_lobby.pascard" -o "$OUT/match_lobby.flat" --flat --checked=all -O3

echo "== CardaLog referee_anticheat (Rewarding)"
"$CARDALOG_EXE" compile "$SRC/referee_anticheat.clog" -o "$OUT/referee_anticheat.uplc" --checked=all -O3
"$CARDALOG_EXE" compile "$SRC/referee_anticheat.clog" -o "$OUT/referee_anticheat.flat" --flat --checked=all -O3

echo "== CardaQL treasury_auditor (Rewarding)"
"$CARDAQL_EXE" compile "$SRC/treasury_auditor.upql" -o "$OUT/treasury_auditor.uplc" --checked=all -O3
"$CARDAQL_EXE" compile "$SRC/treasury_auditor.upql" -o "$OUT/treasury_auditor.flat" --flat --checked=all -O3

echo "== uplC ticbatch_codec (Rewarding)"
( cd "$SRC" && "$UPLCC_EXE" compile ticbatch_codec.upc -o "$OUT/ticbatch_codec.uplc" --checked=all -O3 -I "$SRC" )
( cd "$SRC" && "$UPLCC_EXE" compile ticbatch_codec.upc -o "$OUT/ticbatch_codec.flat" --flat --checked=all -O3 -I "$SRC" )

echo "== Karda telemetry_forensics (Main, uplcrane-v1-ext)"
"$KARDA_EXE" compile "$SRC/telemetry_forensics.karda" -o "$OUT/telemetry_forensics.uplc"

echo "== AdaBasic match_orchestrator (Main, uplcrane-v1-ext)"
"$ADABASIC_EXE" compile "$SRC/match_orchestrator.abas" -o "$OUT/match_orchestrator.uplc"

# .flat for the two uplcrane-ext modules via uplcrane's own encoder.
HYDRA_BIN="$ROOT/target/release/hydra-doom-host"
if [ ! -x "$HYDRA_BIN" ]; then
    echo "== building hydra-doom-host for --encode-flat"
    if command -v cargo >/dev/null 2>&1; then
        ( cd "$ROOT" && cargo build --release -j 2 -p doom-host --bin hydra-doom-host )
    else
        ( cd "$ROOT" && nix develop "$CABOL_DIR#midnight-proof-adapter" -c cargo build --release -j 2 -p doom-host --bin hydra-doom-host )
    fi
fi
"$HYDRA_BIN" --encode-flat "$OUT/telemetry_forensics.uplc" "$OUT/telemetry_forensics.flat"
"$HYDRA_BIN" --encode-flat "$OUT/match_orchestrator.uplc" "$OUT/match_orchestrator.flat"

# DOOM engine module alias (built by scripts/build_guest.sh + wasm2uplc).
if [ -f "$ROOT/doom/build/doom_guest.flat" ]; then
    cp "$ROOT/doom/build/doom_guest.flat" "$OUT/doom_engine.flat"
    echo "doom_engine.flat <- doom/build/doom_guest.flat"
else
    echo "warning: doom/build/doom_guest.flat absent; run doom/scripts/build_guest.sh + wasm2uplc first" >&2
fi

rm -f "$OUT"/*.map
echo "== built modules in $OUT:"
ls -l "$OUT"
