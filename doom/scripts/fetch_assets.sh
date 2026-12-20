#!/bin/sh
# Fetch gitignored local assets for doom/ (never commit the WAD):
#   doom/third_party/PureDOOM.h  (MIT, tracked vendored copy also fetched here)
#   doom/assets/freedoom1.wad   (BSD-3-Clause, gitignored, ~17 MiB)
# Idempotent: skips downloads already present unless FORCE=1.
set -eu
# Windows Git Bash/MSYS sometimes only ships `python`, not `python3`.
if ! command -v python3 >/dev/null 2>&1 && command -v python >/dev/null 2>&1; then
    python3() { python "$@"; }
fi
cd "$(dirname "$0")/.."
mkdir -p third_party assets

PUREHOOM_URL="https://raw.githubusercontent.com/Daivuk/PureDOOM/master/PureDOOM.h"
FREEDOOM_VERSION="0.13.0"
FREEDOOM_ZIP="freedoom-${FREEDOOM_VERSION}.zip"
FREEDOOM_URL="https://github.com/freedoom/freedoom/releases/download/v${FREEDOOM_VERSION}/${FREEDOOM_ZIP}"

if [ ! -f third_party/PureDOOM.h ] || [ "${FORCE:-0}" = "1" ]; then
    echo "fetching PureDOOM.h"
    curl -fsSL -o third_party/PureDOOM.h.tmp "$PUREHOOM_URL"
    mv third_party/PureDOOM.h.tmp third_party/PureDOOM.h
fi

if [ ! -f assets/freedoom1.wad ] || [ "${FORCE:-0}" = "1" ]; then
    echo "fetching freedoom1.wad (Freedoom ${FREEDOOM_VERSION}, BSD-3-Clause)"
    tmpzip="$(mktemp -t freedoom.XXXXXX.zip)"
    trap 'rm -f "$tmpzip"' EXIT INT TERM
    curl -fsSL -o "$tmpzip" "$FREEDOOM_URL"
    python3 - "$tmpzip" assets/freedoom1.wad <<'PY'
import sys, zipfile
src, dst = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(src) as z:
    names = [n for n in z.namelist() if n.endswith("freedoom1.wad")]
    if not names:
        sys.exit(f"freedoom1.wad not in zip: {z.namelist()}")
    with z.open(names[0]) as f, open(dst, "wb") as out:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            out.write(chunk)
PY
fi

# Sanity: WAD magic (IWAD/PWAD) + non-trivial size.
python3 - <<'PY'
data = open("assets/freedoom1.wad", "rb").read(4)
assert data in (b"IWAD", b"PWAD"), data
print(f"freedoom1.wad OK magic={data.decode()} size={__import__('os').path.getsize('assets/freedoom1.wad')}")
PY
ls -lh third_party/PureDOOM.h assets/freedoom1.wad
