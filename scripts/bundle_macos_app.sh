#!/usr/bin/env bash
# Build UPLCrane.app (macOS bundle) for uplcrane-player.
#
# Usage: scripts/bundle_macos_app.sh
# Honors $CARGO (default: cargo from $PATH; export the nix
# toolchain PATH prefix before invoking if needed).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

CARGO="${CARGO:-cargo}"
echo "==> cargo build --release -p uplcrane-player ($("$CARGO" --version))"
"$CARGO" build --release -p uplcrane-player

APP="target/release/UPLCrane.app"
BIN="target/release/uplcrane-player"
CONTENTS="$APP/Contents"

echo "==> assembling $APP"
rm -rf "$APP"
mkdir -p "$CONTENTS/MacOS" "$CONTENTS/Resources"
cp "$BIN" "$CONTENTS/MacOS/uplcrane-player"
chmod +x "$CONTENTS/MacOS/uplcrane-player"

cat > "$CONTENTS/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key>
	<string>UPLCrane</string>
	<key>CFBundleDisplayName</key>
	<string>UPLCrane</string>
	<key>CFBundleIdentifier</key>
	<string>com.zw3rk.uplcrane.player</string>
	<key>CFBundleExecutable</key>
	<string>uplcrane-player</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>0.1.0</string>
	<key>CFBundleVersion</key>
	<string>1</string>
	<key>NSHighResolutionCapable</key>
	<true/>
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
