#!/usr/bin/env bash
# Package uplcrane-player for one of the 5 release targets.
#
# Usage:
#   player/scripts/package.sh <id> <rust-target> <pkg> <version> <dist-dir>
#
#   id          one of macos-arm64 macos-x86_64 linux-x86_64 linux-arm64 windows-x86_64
#   rust-target e.g. aarch64-apple-darwin
#   pkg         dmg | tar.gz | zip
#   version     e.g. 0.1.0 (without leading v)
#   dist-dir    output directory for the finished artifact
#
# Expects the release binary at $CARGO_TARGET_DIR/<rust-target>/release/
# (defaults to <repo>/target). Signing/notarization on macOS is gated
# behind optional secrets: when APPLE_CERT_P12 is unset the bundle is
# ad-hoc signed only (unsigned for distribution, Gatekeeper applies).
set -euo pipefail

ID="${1:?id required (macos-arm64|macos-x86_64|linux-x86_64|linux-arm64|windows-x86_64)}"
TARGET="${2:?rust target required}"
PKG="${3:?pkg required (dmg|tar.gz|zip)}"
VERSION="${4:?version required}"
DIST="${5:?dist dir required}"

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="$TARGET_DIR/$TARGET/release/uplcrane-player"
case "$ID" in
  windows-*) BIN="$BIN.exe" ;;
esac
[ -f "$BIN" ] || { echo "error: binary not found: $BIN (build with: cargo build --release --locked -p uplcrane-player --target $TARGET)" >&2; exit 1; }

mkdir -p "$DIST"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

# --- icons: rasterize the exact UPLC badge (stdlib-only python) ---
# The five filled paths are pure straight-line polygons, so the
# rasterizer fills the exact vertex geometry at each size.
mkdir -p "$STAGE/icons"
SVG="$ROOT/../uplc-dev/site/public/3a-cek88.svg"
if [ -f "$SVG" ]; then
  echo "note: exact badge source present: $SVG" >&2
fi
python3 - "$STAGE/icons" <<'PY'
import struct, sys, zlib
outdir = sys.argv[1]
# Exact vertex data from 3a-cek88.svg (viewBox 0 0 512 512).
POLYS = [
    ((0x0b,0x2f,0xd8), [(512,0),(512,512),(0,512),(0,0)]),
    ((0xff,0xff,0xff), [(155,340),(200,400),(304,400),(379,340),(436,112),(356,112),(304.5,318),(292,328),(248,328),(240.5,318),(292,112),(212,112)]),
    ((0xff,0x3b,0x2b), [(212,112),(200,160),(64,160),(76,112)]),
    ((0xff,0x8c,0x1c), [(196,176),(184,224),(80,224),(92,176)]),
    ((0xff,0xc7,0x1f), [(180,240),(168,288),(96,288),(108,240)]),
]
def fill(poly, W, H):
    px = bytearray(W*H*3)
    xs = [p[0]*W/512.0 for p in poly]; ys=[p[1]*H/512.0 for p in poly]
    n = len(xs)
    for y in range(H):
        yc = y+0.5
        nodes=[]
        j=n-1
        for i in range(n):
            if ((ys[i]>yc)!=(ys[j]>yc)):
                x=xs[i]+(yc-ys[i])/(ys[j]-ys[i])*(xs[j]-xs[i])
                nodes.append(x)
            j=i
        nodes.sort()
        for k in range(0,len(nodes)-1,2):
            a=max(0,int(nodes[k]+0.5)); b=min(W,int(nodes[k+1]+0.5))
            for x in range(a,b):
                px[(y*W+x)*3:(y*W+x)*3+3]=bytes((0,0,0))
    return px
def png(path, W, H, paint):
    raw=b''.join(b'\x00'+bytes(paint[y*W*3:(y+1)*W*3]) for y in range(H))
    def chunk(t,d):
        c=t+d; return struct.pack('>I',len(d))+c+struct.pack('>I',zlib.crc32(c)&0xffffffff)
    data=(b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',struct.pack('>IIBBBBB',W,H,8,2,0,0,0))
          +chunk(b'IDAT',zlib.compress(raw,9))+chunk(b'IEND',b''))
    open(path,'wb').write(data)
for size in (16,32,64,128,256,512,1024):
    buf=bytearray(size*size*3)
    for (rgb,poly) in POLYS:
        xs=[p[0]*size/512.0 for p in poly]; ys=[p[1]*size/512.0 for p in poly]
        n=len(xs)
        for y in range(size):
            yc=y+0.5; nodes=[]; j=n-1
            for i in range(n):
                if ((ys[i]>yc)!=(ys[j]>yc)):
                    nodes.append(xs[i]+(yc-ys[i])/(ys[j]-ys[i])*(xs[j]-xs[i]))
                j=i
            nodes.sort()
            for k in range(0,len(nodes)-1,2):
                a=max(0,int(nodes[k]+0.5)); b=min(size,int(nodes[k+1]+0.5))
                for x in range(a,b):
                    o=(y*size+x)*3; buf[o:o+3]=bytes(rgb)
    png(f"{outdir}/icon_{size}.png",size,size,buf)
print("icons written", flush=True)
PY

case "$ID" in
  macos-*)
    APP="$STAGE/uplcrane player.app"
    CONTENTS="$APP/Contents"
    mkdir -p "$CONTENTS/MacOS" "$CONTENTS/Resources"
    cp "$BIN" "$CONTENTS/MacOS/uplcrane-player"
    chmod +x "$CONTENTS/MacOS/uplcrane-player"
    if command -v iconutil >/dev/null 2>&1 && [ -f "$STAGE/icons/icon_512.png" ]; then
      ICONSET="$STAGE/uplcrane-player.iconset"
      mkdir -p "$ICONSET"
      cp "$STAGE/icons/icon_16.png"  "$ICONSET/icon_16x16.png"
      cp "$STAGE/icons/icon_32.png"  "$ICONSET/icon_16x16@2x.png"
      cp "$STAGE/icons/icon_32.png"  "$ICONSET/icon_32x32.png"
      cp "$STAGE/icons/icon_64.png"  "$ICONSET/icon_32x32@2x.png"
      cp "$STAGE/icons/icon_128.png" "$ICONSET/icon_128x128.png"
      cp "$STAGE/icons/icon_256.png" "$ICONSET/icon_128x128@2x.png"
      cp "$STAGE/icons/icon_256.png" "$ICONSET/icon_256x256.png"
      cp "$STAGE/icons/icon_512.png" "$ICONSET/icon_256x256@2x.png"
      cp "$STAGE/icons/icon_512.png" "$ICONSET/icon_512x512.png"
      cp "$STAGE/icons/icon_1024.png" "$ICONSET/icon_512x512@2x.png" 2>/dev/null || cp "$STAGE/icons/icon_512.png" "$ICONSET/icon_512x512@2x.png"
      iconutil -c icns "$ICONSET" -o "$CONTENTS/Resources/uplcrane-player.icns"
    else
      echo "note: iconutil unavailable; bundling without .icns" >&2
    fi
    cat > "$CONTENTS/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key>
	<string>uplcrane player</string>
	<key>CFBundleDisplayName</key>
	<string>uplcrane player</string>
	<key>CFBundleIdentifier</key>
	<string>com.zw3rk.uplcrane.player</string>
	<key>CFBundleExecutable</key>
	<string>uplcrane-player</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$VERSION</string>
	<key>CFBundleVersion</key>
	<string>1</string>
	<key>LSMinimumSystemVersion</key>
	<string>13.0</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>CFBundleIconFile</key>
	<string>uplcrane-player</string>
	<key>CFBundleDocumentTypes</key>
	<array>
		<dict>
			<key>CFBundleTypeName</key>
			<string>UPLC Game Cartridge</string>
			<key>CFBundleTypeRole</key>
			<string>Viewer</string>
			<key>LSHandlerRank</key>
			<string>Owner</string>
			<key>LSItemContentTypes</key>
			<array>
				<string>com.zw3rk.uplcrane.zflat</string>
			</array>
			<key>CFBundleTypeExtensions</key>
			<array>
				<string>zflat</string>
				<string>flatz</string>
			</array>
		</dict>
		<dict>
			<key>CFBundleTypeName</key>
			<string>UPLC Flat Program</string>
			<key>CFBundleTypeRole</key>
			<string>Viewer</string>
			<key>LSHandlerRank</key>
			<string>Owner</string>
			<key>LSItemContentTypes</key>
			<array>
				<string>com.zw3rk.uplcrane.flat</string>
			</array>
			<key>CFBundleTypeExtensions</key>
			<array>
				<string>flat</string>
			</array>
		</dict>
	</array>
</dict>
</plist>
PLIST
    if [ -n "${APPLE_CERT_P12:-}" ]; then
      echo "==> signing with Developer ID (notarization follows)" >&2
      echo "$APPLE_CERT_P12" | base64 --decode > "$STAGE/cert.p12"
      KC="$STAGE/build.keychain"; KCPW="$(openssl rand -base64 24)"
      security create-keychain -p "$KCPW" "$KC"
      security set-keychain-settings -lut 21600 "$KC"
      security unlock-keychain -p "$KCPW" "$KC"
      security import "$STAGE/cert.p12" -k "$KC" -P "${APPLE_CERT_PASSWORD:?}" -T /usr/bin/codesign
      security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$KCPW" "$KC"
      IDENTITY="$(security find-identity -v -p codesigning "$KC" | head -1 | sed -E 's/.*"([^"]+)".*/\1/')"
      codesign --force --deep --options runtime --timestamp --sign "$IDENTITY" "$APP"
      ditto -c -k --keepParent "$APP" "$STAGE/app.zip"
      xcrun notarytool submit "$STAGE/app.zip" --apple-id "${APPLE_ID:?}" --team-id "${APPLE_TEAM_ID:?}" --password "${APPLE_APP_PASSWORD:?}" --wait
      xcrun stapler staple "$APP"
      security delete-keychain "$KC" || true
    elif command -v codesign >/dev/null 2>&1; then
      echo "==> ad-hoc signing (unsigned distribution build)" >&2
      codesign --force --deep --sign - "$APP" || echo "warning: ad-hoc codesign failed" >&2
    fi
    OUT="$DIST/uplcrane-player-$VERSION-$ID.dmg"
    rm -f "$OUT"
    if ! command -v hdiutil >/dev/null 2>&1; then
      echo "error: hdiutil required for $PKG on this host" >&2; exit 1
    fi
    hdiutil create -volname "uplcrane player" -srcfolder "$APP" -ov -format UDZO "$OUT"
    ;;
  linux-*)
    PKGDIR="$STAGE/uplcrane-player-$VERSION-$ID"
    mkdir -p "$PKGDIR/icons/hicolor"
    cp "$BIN" "$PKGDIR/uplcrane-player"
    chmod +x "$PKGDIR/uplcrane-player"
    for s in 16 32 64 128 256; do
      d="$PKGDIR/icons/hicolor/${s}x${s}/apps"
      mkdir -p "$d"
      cp "$STAGE/icons/icon_${s}.png" "$d/uplcrane-player.png"
    done
    cat > "$PKGDIR/uplcrane-player.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=uplcrane player
Comment=Desktop player for UPLC game cartridges
Exec=uplcrane-player %f
Icon=uplcrane-player
Categories=Game;
MimeType=application/vnd.zw3rk.uplcrane.zflat;
DESKTOP
    if [ -f "$ROOT/LICENSE" ]; then cp "$ROOT/LICENSE" "$PKGDIR/LICENSE"; fi
    cp "$ROOT/player/assets/fonts/OFL.txt" "$PKGDIR/OFL.txt"
    OUT="$DIST/uplcrane-player-$VERSION-$ID.tar.gz"
    rm -f "$OUT"
    tar -czf "$OUT" -C "$STAGE" "$(basename "$PKGDIR")"
    ;;
  windows-*)
    PKGDIR="$STAGE/uplcrane-player-$VERSION-$ID"
    mkdir -p "$PKGDIR"
    cp "$BIN" "$PKGDIR/uplcrane-player.exe"
    if [ -f "$ROOT/LICENSE" ]; then cp "$ROOT/LICENSE" "$PKGDIR/LICENSE"; fi
    cp "$ROOT/player/assets/fonts/OFL.txt" "$PKGDIR/OFL.txt"
    OUT="$DIST/uplcrane-player-$VERSION-$ID.zip"
    rm -f "$OUT"
    python3 - "$PKGDIR" "$OUT" <<'PY'
import os, sys, zipfile
srcdir, out = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
    for root, _, files in os.walk(srcdir):
        for f in files:
            p = os.path.join(root, f)
            z.write(p, os.path.relpath(p, srcdir))
print("zip written", flush=True)
PY
    ;;
  *)
    echo "error: unknown id $ID" >&2; exit 1
    ;;
esac

echo "wrote $OUT"
ls -lh "$OUT"
