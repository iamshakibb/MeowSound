#!/usr/bin/env bash
# Builds and signs MeowSound.app with LSUIElement=true and NSAudioCaptureUsageDescription.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="${1:-release}"
CERT_NAME="${MEOWSOUND_CERT_NAME:-MeowSound Local Dev}"

if [[ "${PROFILE}" == "release" ]]; then
  cargo build --manifest-path "${ROOT_DIR}/Cargo.toml" --release -p meow-sound-app -p meow-sound-cli
  BIN_DIR="${ROOT_DIR}/target/release"
else
  cargo build --manifest-path "${ROOT_DIR}/Cargo.toml" -p meow-sound-app -p meow-sound-cli
  BIN_DIR="${ROOT_DIR}/target/debug"
fi

APP_DIR="${BIN_DIR}/MeowSound.app"
rm -rf "${APP_DIR}"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

cp "${BIN_DIR}/meow-sound-app" "${APP_DIR}/Contents/MacOS/MeowSound"
cp "${BIN_DIR}/meow-sound" "${APP_DIR}/Contents/MacOS/meow-sound"
python3 "${ROOT_DIR}/scripts/third_party_notices.py" "${APP_DIR}/Contents/Resources/THIRD_PARTY_NOTICES.txt"

APP_VERSION="$(awk -F'"' '/^\[workspace\.package\]/ { in_pkg = 1; next } /^\[/ { in_pkg = 0 } in_pkg && /^version *=/ { print $2; exit }' "${ROOT_DIR}/Cargo.toml")"
if [[ -z "${APP_VERSION}" ]]; then
  echo "Error: could not read [workspace.package] version from ${ROOT_DIR}/Cargo.toml" >&2
  exit 1
fi

ICON_PATH="${ROOT_DIR}/target/MeowSound.icns"
ICON_ART="${ROOT_DIR}/assets/MeowSoundIcon.png"
USE_ICON=1
if [[ ! -f "${ICON_PATH}" || "${ROOT_DIR}/scripts/make_icon.sh" -nt "${ICON_PATH}" || "${ICON_ART}" -nt "${ICON_PATH}" ]]; then
  ICON_TMP="${ROOT_DIR}/target/MeowSound.tmp.$$.icns"
  if bash "${ROOT_DIR}/scripts/make_icon.sh" "${ICON_TMP}" "${ICON_ART}"; then
    mv -f "${ICON_TMP}" "${ICON_PATH}"
  else
    rm -f "${ICON_TMP}"
    echo "Warning: failed to generate fresh MeowSound.icns (omitting app icon from this bundle)." >&2
    USE_ICON=0
  fi
fi

ICON_PLIST_ENTRY=""
if [[ "${USE_ICON}" -eq 1 && -f "${ICON_PATH}" ]]; then
  cp "${ICON_PATH}" "${APP_DIR}/Contents/Resources/MeowSound.icns"
  ICON_PLIST_ENTRY=$'  <key>CFBundleIconFile</key>\n  <string>MeowSound</string>\n'
fi

cat > "${APP_DIR}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>MeowSound</string>
${ICON_PLIST_ENTRY}  <key>CFBundleIdentifier</key>
  <string>dev.meowsound.app</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>MeowSound</string>
  <key>CFBundleDisplayName</key>
  <string>MeowSound</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${APP_VERSION}</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSMinimumSystemVersion</key>
  <string>14.2</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSAudioCaptureUsageDescription</key>
  <string>MeowSound uses local System Audio Recording solely for real-time per-app volume, mute, 10-band EQ, and output routing. No audio is recorded or transmitted.</string>
</dict>
</plist>
EOF

SIGN_ID="${MEOWSOUND_SIGN_ID:-}"
if [[ -z "${SIGN_ID}" ]]; then
  # Only auto-select a valid/trusted identity (`-v`) so unattended builds never hang in Keychain UI.
  CERT_HASH="$(security find-identity -v -p codesigning | grep -F "\"${CERT_NAME}\"" | head -n 1 | awk '{print $2}' || true)"
  if [[ -n "${CERT_HASH}" ]]; then
    SIGN_ID="${CERT_HASH}"
  else
    SIGN_ID="-"
    UNTRUSTED_HASH="$(security find-identity -p codesigning | grep -F "\"${CERT_NAME}\"" | head -n 1 | awk '{print $2}' || true)"
    {
      echo "********************************************************************************"
      echo "WARNING: AD-HOC SIGNING. The ad-hoc signature changes on every rebuild, so macOS"
      echo "         resets the System Audio Recording permission each time and taps stream"
      echo "         silence until you re-enable MeowSound in System Settings."
      if [[ -n "${UNTRUSTED_HASH}" ]]; then
        echo "         '${CERT_NAME}' (${UNTRUSTED_HASH}) exists but is not yet marked Always Trust for Code Signing."
        echo "         Mark it Always Trust in Keychain Access (or pass MEOWSOUND_SIGN_ID=${UNTRUSTED_HASH})."
      else
        echo "         '${CERT_NAME}' not found; run ./scripts/make_cert.sh for stable TCC permissions."
      fi
      echo "********************************************************************************"
    } >&2
  fi
fi

codesign --force --options runtime --identifier dev.meowsound.cli --sign "${SIGN_ID}" "${APP_DIR}/Contents/MacOS/meow-sound"
codesign --force --options runtime --entitlements "${ROOT_DIR}/scripts/MeowSound.entitlements" --sign "${SIGN_ID}" "${APP_DIR}"
codesign --verify --deep --strict "${APP_DIR}"
echo "Built and signed: ${APP_DIR} (identity: ${SIGN_ID})"
