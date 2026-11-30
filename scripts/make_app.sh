#!/bin/bash
# Build a macOS Mirage.app around the release binary: double-click it to open
# the live dashboard in a Terminal window, drop .torrent files on it to add
# them. No GUI code: the .app is a thin AppleScript launcher around the TUI.
#
# Usage:  cargo build --release && scripts/make_app.sh [--install]
#   --install : also copy the resulting Mirage.app into /Applications
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release/mirage"
APP="$ROOT/Mirage.app"

# Read the version from Cargo.toml so the bundle stays in sync with the crate
# (the release workflow rewrites Cargo.toml from the git tag before calling us).
VERSION="$(grep -m1 '^version = ' "$ROOT/Cargo.toml" | sed -E 's/version = "([^"]*)"/\1/')"

if [[ ! -x "$BIN" ]]; then
  echo "error: release binary not found at $BIN" >&2
  echo "run: cargo build --release" >&2
  exit 1
fi

echo "Building $APP ..."
rm -rf "$APP"

# 1. The bundle's main executable is an AppleScript applet: a double-click
#    opens the dashboard in Terminal; .torrent files dropped on the icon (or
#    opened with Mirage from Finder) are copied into the torrent folder first,
#    and handed to the dashboard already running, if any.
#
#    The dashboard runs under `exec`, so closing its window delivers SIGHUP and
#    Mirage shuts down cleanly (stopped announced, state saved). Terminal opens
#    one empty window when it starts, so that window is reused rather than
#    leaving two.
SCRIPT="$(mktemp -d)/Mirage.applescript"
cat > "$SCRIPT" <<'APPLESCRIPT'
on run
	openDashboard()
end run

on open droppedItems
	set args to ""
	repeat with anItem in droppedItems
		set args to args & " " & quoted form of POSIX path of anItem
	end repeat
	try
		do shell script quoted form of binPath() & " --add" & args
	on error message
		display notification message with title "Mirage"
	end try
	if not dashboardRunning() then openDashboard()
end open

on binPath()
	return POSIX path of (path to me) & "Contents/MacOS/mirage-bin"
end binPath

on dashboardRunning()
	try
		do shell script "pgrep -xq mirage-bin"
		return true
	on error
		return false
	end try
end dashboardRunning

on openDashboard()
	set command to "clear; cd ~; exec " & quoted form of binPath()
	tell application "Terminal"
		set wasRunning to running
		activate
		if wasRunning then
			do script command
		else
			do script command in window 1
		end if
		set custom title of front window to "Mirage"
		set number of columns of front window to 92
		set number of rows of front window to 28
	end tell
end openDashboard
APPLESCRIPT
osacompile -o "$APP" "$SCRIPT"

# 2. The real binary, next to the applet.
cp "$BIN" "$APP/Contents/MacOS/mirage-bin"
chmod +x "$APP/Contents/MacOS/mirage-bin"

# 3. Info.plist: identity, version, and .torrent files as documents Mirage can
#    open. "Alternate" rank: Mirage appears in "Open With" and accepts drops,
#    without taking over the default torrent app.
PLIST="$APP/Contents/Info.plist"
pb() { /usr/libexec/PlistBuddy -c "$1" "$PLIST" >/dev/null 2>&1 || true; }
pb "Delete :CFBundleDocumentTypes"
pb "Delete :UTImportedTypeDeclarations"
for key in CFBundleIdentifier CFBundleName CFBundleDisplayName CFBundleVersion \
           CFBundleShortVersionString LSMinimumSystemVersion; do
  pb "Delete :$key"
done
pb "Add :CFBundleIdentifier string coop.assembleurs.mirage"
pb "Add :CFBundleName string Mirage"
pb "Add :CFBundleDisplayName string Mirage"
pb "Add :CFBundleVersion string $VERSION"
pb "Add :CFBundleShortVersionString string $VERSION"
pb "Add :LSMinimumSystemVersion string 10.13"
pb "Add :UTImportedTypeDeclarations array"
pb "Add :UTImportedTypeDeclarations:0 dict"
pb "Add :UTImportedTypeDeclarations:0:UTTypeIdentifier string org.bittorrent.torrent"
pb "Add :UTImportedTypeDeclarations:0:UTTypeDescription string BitTorrent document"
pb "Add :UTImportedTypeDeclarations:0:UTTypeConformsTo array"
pb "Add :UTImportedTypeDeclarations:0:UTTypeConformsTo:0 string public.data"
pb "Add :UTImportedTypeDeclarations:0:UTTypeTagSpecification dict"
pb "Add :UTImportedTypeDeclarations:0:UTTypeTagSpecification:public.filename-extension array"
pb "Add :UTImportedTypeDeclarations:0:UTTypeTagSpecification:public.filename-extension:0 string torrent"
pb "Add :UTImportedTypeDeclarations:0:UTTypeTagSpecification:public.mime-type array"
pb "Add :UTImportedTypeDeclarations:0:UTTypeTagSpecification:public.mime-type:0 string application/x-bittorrent"
pb "Add :CFBundleDocumentTypes array"
pb "Add :CFBundleDocumentTypes:0 dict"
pb "Add :CFBundleDocumentTypes:0:CFBundleTypeName string BitTorrent document"
pb "Add :CFBundleDocumentTypes:0:CFBundleTypeRole string Viewer"
pb "Add :CFBundleDocumentTypes:0:LSHandlerRank string Alternate"
pb "Add :CFBundleDocumentTypes:0:LSItemContentTypes array"
pb "Add :CFBundleDocumentTypes:0:LSItemContentTypes:0 string org.bittorrent.torrent"

# 4. Icon: the committed assets/Mirage.icns (scripts/make_icon.sh), or
#    assets/Mirage.png rasterized into one, replaces osacompile's default icon
#    (its asset catalog would otherwise win over the .icns).
ICNS_SRC="$ROOT/assets/Mirage.icns"
PNG_SRC="$ROOT/assets/Mirage.png"
ICNS_DST="$APP/Contents/Resources/Mirage.icns"
rm -f "$APP/Contents/Resources/"{applet,droplet}.icns "$APP/Contents/Resources/Assets.car"
pb "Delete :CFBundleIconName"
pb "Delete :CFBundleIconFile"
pb "Add :CFBundleIconFile string Mirage"
if [[ -f "$ICNS_SRC" ]]; then
  cp "$ICNS_SRC" "$ICNS_DST"
elif [[ -f "$PNG_SRC" ]] && command -v sips >/dev/null && command -v iconutil >/dev/null; then
  TMP_ICONSET="$(mktemp -d)/Mirage.iconset"
  mkdir -p "$TMP_ICONSET"
  for sz in 16 32 64 128 256 512; do
    sips -z $sz $sz "$PNG_SRC" --out "$TMP_ICONSET/icon_${sz}x${sz}.png" >/dev/null
    sips -z $((sz*2)) $((sz*2)) "$PNG_SRC" --out "$TMP_ICONSET/icon_${sz}x${sz}@2x.png" >/dev/null
  done
  iconutil -c icns "$TMP_ICONSET" -o "$ICNS_DST" 2>/dev/null || true
fi

# 5. Sign the finished bundle (ad hoc): editing an applet breaks the signature
#    osacompile gave it, and Apple silicon refuses to launch a broken one.
codesign --force --deep --sign - "$APP" 2>/dev/null

echo "Done: $APP"
if [[ "${1:-}" == "--install" ]]; then
  echo "Installing to /Applications ..."
  rm -rf "/Applications/Mirage.app"
  cp -R "$APP" "/Applications/Mirage.app"
  echo "Installed. Find it in Launchpad / Spotlight as 'Mirage'."
fi
