#!/usr/bin/env bash
#
# Fetch the pinned godotengine/webrtc-native GDExtension into
# client/addons/webrtc_native/. The native binaries are NOT committed (see
# client/.gitignore) — CI and developers run this once before opening or
# exporting the Godot client. Idempotent: re-run is a no-op once the pinned
# version is installed, and replaces any other version.
#
# Without this extension, Godot's built-in WebRtcPeerConnection is
# interface-only (WebRtcPeerConnection.Create() returns null), so no peer
# connection can be made. See docs/planning/multiplayer-client-stages.md.
set -euo pipefail

# 1.2.1, not 1.2.2: 1.2.2 can hang forever on exit once a peer has connected
# (godotengine/webrtc-native#206, reported on macOS). 1.2.1 can instead crash on
# exit now and then (#195); the launcher records that in the game log.
VERSION="1.2.1-stable"          # webrtc-native release tag (Godot 4.3+)
ASSET="godot-extension-webrtc_native.zip"
URL="https://github.com/godotengine/webrtc-native/releases/download/${VERSION}/${ASSET}"
# SHA-256 of the pinned asset — verified before extraction since this binary is
# bundled into shipped game builds. Update alongside VERSION on an upgrade.
EXPECTED_SHA256="f37d03da03da3ff0d092542a04586644f889135cb7a1c3566ad57513203a553b"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CLIENT_DIR="${SCRIPT_DIR}/../client"
DEST="${CLIENT_DIR}/addons/webrtc_native"
MARKER="${DEST}/webrtc_native.gdextension"
# Records which release is installed, so bumping VERSION re-fetches.
STAMP="${DEST}/.fetched-version"
# Folder used up to 1.1.x. Left in place, Godot would load both copies.
LEGACY_DEST="${CLIENT_DIR}/addons/webrtc"

if [ -f "${LEGACY_DEST}/webrtc.gdextension" ]; then
  echo "Removing the old webrtc-native addon at ${LEGACY_DEST}"
  rm -rf "$LEGACY_DEST"
fi

if [ -f "$MARKER" ] && [ "$(cat "$STAMP" 2>/dev/null)" = "$VERSION" ]; then
  echo "webrtc-native ${VERSION} already present at ${DEST} — skipping (delete the dir to re-fetch)."
  exit 0
fi

echo "Fetching webrtc-native ${VERSION}…"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

curl -fsSL -o "${TMP}/webrtc.zip" "$URL"

# Verify integrity before extracting.
if command -v sha256sum >/dev/null 2>&1; then
  actual_sha="$(sha256sum "${TMP}/webrtc.zip" | awk '{print $1}')"
else
  actual_sha="$(shasum -a 256 "${TMP}/webrtc.zip" | awk '{print $1}')"
fi
if [ "$actual_sha" != "$EXPECTED_SHA256" ]; then
  echo "ERROR: webrtc-native checksum mismatch — refusing to extract." >&2
  echo "  expected ${EXPECTED_SHA256}" >&2
  echo "  actual   ${actual_sha}" >&2
  exit 1
fi

# The archive's top-level folder is `addons/`, so extracting into CLIENT_DIR
# produces client/addons/webrtc_native/. The zip has no symlinks, so either tool is
# safe; prefer unzip when available, fall back to Python's zipfile.
rm -rf "$DEST"
if command -v unzip >/dev/null 2>&1; then
  unzip -q -o "${TMP}/webrtc.zip" -d "$CLIENT_DIR"
else
  python3 -m zipfile -e "${TMP}/webrtc.zip" "$CLIENT_DIR"
fi

if [ ! -f "$MARKER" ]; then
  echo "ERROR: expected ${MARKER} after extraction — did the archive layout change?" >&2
  exit 1
fi

echo "$VERSION" > "$STAMP"
echo "webrtc-native ${VERSION} installed at ${DEST}"
