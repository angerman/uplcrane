#!/usr/bin/env bash
# Assemble `uplcrane player.app` (macOS bundle) for uplcrane-player.
#
# Usage: scripts/bundle_macos_app.sh
# Honors $CARGO (default: cargo from $PATH; export the nix
# toolchain PATH prefix if needed). The icon is generated from
# the exact UPLC badge SVG when `player/assets/icon/` PNGs exist
# (see player/scripts/package.sh icon step); otherwise the
# bundle ships without a custom icon.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

CARGO="${CARGO:-cargo}"
VERSION="$(grep -m1 '^version' player/Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/')"
echo "==> cargo build --release -p uplcrane-player ($("$CARGO" --version))"
"$CARGO" build --release -p uplcrane-player

APP="target/release/uplcrane player.app"
BIN="target/release/uplcrane-player"
CONTENTS="$APP/Contents"

echo "==> assembling $APP"
rm -rf "$APP"
mkdir -p "$CONTENTS/MacOS" "$CONTENTS/Resources"
cp "$BIN" "$CONTENTS/MacOS/uplcrane-player"
chmod +x "$CONTENTS/MacOS/uplcrane-player"

ICON_SRC=""
for cand in player/assets/icon/icon_1024.png player/assets/icon.uplc.png; do
  if [ -f "$cand" ]; then ICON_SRC="$cand"; break; fi
done
if [ -n "$ICON_SRC" ] && command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  echo "==> generating uplcrane-player.icns from $ICON_SRC"
  TMPIcon="$(mktemp -d)/uplcrane-player.iconset"
  mkdir -p "$TMPIcon"
  for s in 16 32 64 128 256 512; do
    d=$((s * 2))
    sips -z "$s" "$s" "$ICON_SRC" --out "$TMPIcon/icon_${s}x${s}.png" >/dev/null
    sips -z "$d" "$d" "$ICON_SRC" --out "$TMPIcon/icon_${s}x${s}@2x.png" >/dev/null
  done
  iconutil -c icns "$TMPIcon" -o "$CONTENTS/Resources/uplcrane-player.icns"
  rm -rf "$TMPIcon"
else
  echo "note: no icon PNG (player/assets/icon/icon_1024.png) or no sips/iconutil; skipping .icns" >&2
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
	<key>UTExportedTypeDeclarations</key>
	<array>
		<dict>
			<key>UTTypeIdentifier</key>
			<string>com.zw3rk.uplcrane.zflat</string>
			<key>UTTypeDescription</key>
			<string>UPLC Game Cartridge</string>
			<key>UTTypeConformsTo</key>
			<array>
				<string>public.zip-archive</string>
			</array>
			<key>UTTypeTagSpecification</key>
			<dict>
				<key>public.filename-extension</key>
				<array>
					<string>zflat</string>
					<string>flatz</string>
				</array>
				<key>public.mime-type</key>
				<string>application/vnd.zw3rk.uplcrane.zflat</string>
			</dict>
		</dict>
		<dict>
			<key>UTTypeIdentifier</key>
			<string>com.zw3rk.uplcrane.flat</string>
			<key>UTTypeDescription</key>
			<string>UPLC Flat Program</string>
			<key>UTTypeConformsTo</key>
			<array>
				<string>public.data</string>
			</array>
			<key>UTTypeTagSpecification</key>
			<dict>
				<key>public.filename-extension</key>
				<array>
					<string>flat</string>
				</array>
			</dict>
		</dict>
	</array>
</dict>
</plist>
PLIST

if command -v plutil >/dev/null 2>&1; then
	echo "==> plutil -lint $CONTENTS/Info.plist"
	plutil -lint "$CONTENTS/Info.plist"
else
	echo "warning: plutil not found; skipping Info.plist lint" >&2
fi

if command -v codesign >/dev/null 2>&1; then
	echo "==> codesign --force --deep --sign - $APP"
	codesign --force --deep --sign - "$APP" || echo "warning: ad-hoc codesign failed" >&2
fi

echo "done: $ROOT/$APP"
ls -lh "$CONTENTS/MacOS/uplcrane-player"
