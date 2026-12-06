#!/usr/bin/env bash
# Builds MeowSound.app (release), installs it atomically to /Applications/MeowSound.app
# (or MEOWSOUND_APP_DEST), migrates any legacy SoundMix config/LaunchAgent, and links `meow-sound` on PATH.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
RAW_APP_DEST="${MEOWSOUND_APP_DEST:-/Applications/MeowSound.app}"

# Reject relative paths and non-.app bundle destinations so a typo like "$HOME/Applications"
# can never move or overwrite an unrelated directory.
case "${RAW_APP_DEST}" in
  /*) ;;
  *)
    echo "Error: MEOWSOUND_APP_DEST must be an absolute path ending in .app (got '${RAW_APP_DEST}')" >&2
    exit 1
    ;;
esac
APP_DEST="${RAW_APP_DEST%/}"
case "${APP_DEST}" in
  *.app) ;;
  *)
    echo "Error: MEOWSOUND_APP_DEST must end with .app (e.g. /Applications/MeowSound.app; got '${RAW_APP_DEST}')" >&2
    exit 1
    ;;
esac

if [[ -L "${APP_DEST}" ]]; then
  echo "Error: refusing to overwrite symlink at '${APP_DEST}'" >&2
  exit 1
fi

APP_PARENT_RAW="$(dirname "${APP_DEST}")"
EXISTING_ANCESTOR="${APP_PARENT_RAW}"
while [[ ! -d "${EXISTING_ANCESTOR}" ]]; do
  EXISTING_ANCESTOR="$(dirname "${EXISTING_ANCESTOR}")"
done
if [[ ! -w "${EXISTING_ANCESTOR}" ]]; then
  echo "Error: '${EXISTING_ANCESTOR}' is not writable by $(id -un)." >&2
  echo "Run with a writable per-user destination instead:" >&2
  echo "  MEOWSOUND_APP_DEST=\"\${HOME}/Applications/MeowSound.app\" ./scripts/install.sh" >&2
  exit 1
fi
mkdir -p "${APP_PARENT_RAW}"

# Canonicalize parent directory so CLI symlinks and running-process matching use exact paths.
APP_PARENT="$(cd "${APP_PARENT_RAW}" && pwd -P)"
APP_DEST="${APP_PARENT}/$(basename "${APP_DEST}")"

# If destination already exists, verify it is actually a MeowSound bundle before touching anything.
if [[ -e "${APP_DEST}" ]]; then
  if [[ ! -d "${APP_DEST}" || ! -f "${APP_DEST}/Contents/Info.plist" ]]; then
    echo "Error: '${APP_DEST}' exists and is not a valid macOS app bundle; refusing to overwrite." >&2
    exit 1
  fi
  EXISTING_BID="$(plutil -extract CFBundleIdentifier raw "${APP_DEST}/Contents/Info.plist" 2>/dev/null || true)"
  if [[ "${EXISTING_BID}" != "dev.meowsound.app" ]]; then
    echo "Error: '${APP_DEST}' belongs to '${EXISTING_BID:-unknown}' (expected 'dev.meowsound.app'); refusing to overwrite." >&2
    exit 1
  fi
fi

# Serialize installs with kernel flocks on the destination folder and on this checkout (whose
# target/release bundle is shared). Locking directory descriptors creates no file and follows no
# planted symlink; the kernel releases the locks when this script and its children exit.
lock_dir_fd() {
  perl -MFcntl=:flock -e 'open(my $fh, "<&=", $ARGV[0]) or exit 2; flock($fh, LOCK_EX | LOCK_NB) or exit 1' "$1"
}
exec 8<"${APP_PARENT}" 9<"${ROOT_DIR}"
if ! lock_dir_fd 8 || ! lock_dir_fd 9; then
  echo "Error: another MeowSound install is in progress for ${APP_PARENT} or ${ROOT_DIR}." >&2
  exit 1
fi

STAGE_DIR=""
cleanup() {
  if [[ -n "${STAGE_DIR}" && -d "${STAGE_DIR}" ]]; then
    rm -rf "${STAGE_DIR}"
  fi
}
trap cleanup EXIT

bash "${ROOT_DIR}/scripts/bundle.sh" release

# Stage privately on the destination volume and verify signature BEFORE touching any running app.
STAGE_DIR="$(mktemp -d "${APP_PARENT}/.MeowSound.staging.XXXXXX")"
STAGED_APP="${STAGE_DIR}/MeowSound.app"
echo "Staging MeowSound.app -> ${STAGED_APP}..."
ditto "${ROOT_DIR}/target/release/MeowSound.app" "${STAGED_APP}"
codesign --verify --deep --strict "${STAGED_APP}"

# Gracefully stop running MeowSound (and legacy SoundMix) processes before swapping.
TARGET_EXEC="${APP_DEST}/Contents/MacOS/MeowSound"
find_target_pids() {
  python3 - "$1" <<'PY'
import os, subprocess, sys
target = sys.argv[1]
out = subprocess.check_output(["ps", "-u", str(os.getuid()), "-o", "pid=,command="], text=True)
for line in out.splitlines():
    parts = line.strip().split(None, 1)
    if len(parts) == 2 and (parts[1] == target or parts[1].startswith(target + " ")):
        print(parts[0])
PY
}

stop_instance() {
  local exec_path="$1"
  local bid="$2"
  local label="$3"
  local running_pids
  running_pids="$(find_target_pids "${exec_path}")"
  if [[ -n "${running_pids}" ]]; then
    echo "Stopping running ${label} instance..."
    osascript -e "tell application id \"${bid}\" to quit" >/dev/null 2>&1 || true
    for _ in 1 2 3 4 5 6; do
      if [[ -z "$(find_target_pids "${exec_path}")" ]]; then
        break
      fi
      sleep 0.5
    done
    local remaining
    remaining="$(find_target_pids "${exec_path}")"
    if [[ -n "${remaining}" ]]; then
      for pid in ${remaining}; do
        kill -TERM "${pid}" >/dev/null 2>&1 || true
      done
      for _ in 1 2 3 4; do
        if [[ -z "$(find_target_pids "${exec_path}")" ]]; then
          break
        fi
        sleep 0.5
      done
    fi
    if [[ -n "$(find_target_pids "${exec_path}")" ]]; then
      echo "Error: ${label} at '${exec_path}' is still running; quit it first and re-run install.sh." >&2
      exit 1
    fi
  fi
}

stop_instance "${TARGET_EXEC}" "dev.meowsound.app" "MeowSound"
stop_instance "${APP_PARENT}/SoundMix.app/Contents/MacOS/SoundMix" "dev.soundmix.app" "legacy SoundMix"

# Atomic same-volume replacement (renamex_np RENAME_SWAP when upgrading, rename when fresh).
echo "Installing MeowSound.app -> ${APP_DEST}..."
python3 - "${STAGED_APP}" "${APP_DEST}" <<'PY'
import ctypes, os, sys
staged, dest = sys.argv[1], sys.argv[2]
if os.path.exists(dest):
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    renamex_np = libc.renamex_np
    renamex_np.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint]
    renamex_np.restype = ctypes.c_int
    RENAME_SWAP = 0x00000002
    rc = renamex_np(os.fsencode(staged), os.fsencode(dest), RENAME_SWAP)
    if rc != 0:
        err = ctypes.get_errno()
        raise OSError(err, os.strerror(err))
else:
    os.rename(staged, dest)
PY
# `cleanup` trap removes the private staging dir (which now holds the swapped-out old bundle).

# Migrate existing SoundMix config.toml to MeowSound's config directory if not already present.
NEW_CFG_DIR="${HOME}/Library/Application Support/dev.meowsound.app"
NEW_CFG="${NEW_CFG_DIR}/config.toml"
LEGACY_CFG="${HOME}/Library/Application Support/dev.soundmix.app/config.toml"
if [[ ! -f "${NEW_CFG}" && -f "${LEGACY_CFG}" ]]; then
  mkdir -p "${NEW_CFG_DIR}"
  cp "${LEGACY_CFG}" "${NEW_CFG}"
  echo "Migrated config: ${LEGACY_CFG} -> ${NEW_CFG}"
fi

# Safely migrate Launch-at-Login plist (including legacy dev.soundmix.app.plist).
LAUNCH_PLIST="${HOME}/Library/LaunchAgents/dev.meowsound.app.plist"
LEGACY_LAUNCH_PLIST="${HOME}/Library/LaunchAgents/dev.soundmix.app.plist"
if [[ ! -f "${LAUNCH_PLIST}" && -f "${LEGACY_LAUNCH_PLIST}" ]]; then
  python3 - "${LEGACY_LAUNCH_PLIST}" "${LAUNCH_PLIST}" "${TARGET_EXEC}" <<'PY'
import os, plistlib, sys
legacy_path, new_path, new_exec = sys.argv[1], sys.argv[2], sys.argv[3]
try:
    with open(legacy_path, "rb") as f:
        data = plistlib.load(f)
    data["Label"] = "dev.meowsound.app"
    data["ProgramArguments"] = [new_exec]
    tmp_path = new_path + ".tmp." + str(os.getpid())
    with open(tmp_path, "wb") as f:
        plistlib.dump(data, f, fmt=plistlib.FMT_XML)
    os.replace(tmp_path, new_path)
    os.remove(legacy_path)
    print(f"Migrated Launch-at-Login plist -> {new_path}")
except Exception as exc:
    print(f"Warning: could not migrate {legacy_path}: {exc}", file=sys.stderr)
PY
elif [[ -f "${LAUNCH_PLIST}" ]]; then
  python3 - "${LAUNCH_PLIST}" "${TARGET_EXEC}" <<'PY'
import os, plistlib, sys
plist_path, new_exec = sys.argv[1], sys.argv[2]
try:
    with open(plist_path, "rb") as f:
        data = plistlib.load(f)
    args = data.get("ProgramArguments")
    if isinstance(args, list) and args and isinstance(args[0], str) and "/target/" in args[0]:
        args[0] = new_exec
        tmp_path = plist_path + ".tmp." + str(os.getpid())
        with open(tmp_path, "wb") as f:
            plistlib.dump(data, f, fmt=plistlib.FMT_XML)
        os.replace(tmp_path, plist_path)
        with open(plist_path, "rb") as f:
            verified = plistlib.load(f)
        if verified.get("ProgramArguments", [None])[0] == new_exec:
            print(f"Updated Launch-at-Login plist -> {new_exec}")
except Exception as exc:
    print(f"Warning: could not update {plist_path}: {exc}", file=sys.stderr)
PY
fi

# Safely install the `meow-sound` CLI symlink without overwriting unrelated files or directory symlinks.
CLI_SRC="${APP_DEST}/Contents/MacOS/meow-sound"
if [[ -d "/opt/homebrew/bin" && -w "/opt/homebrew/bin" ]]; then
  CLI_DIR="/opt/homebrew/bin"
elif [[ -d "/usr/local/bin" && -w "/usr/local/bin" ]]; then
  CLI_DIR="/usr/local/bin"
else
  CLI_DIR="${HOME}/.local/bin"
  mkdir -p "${CLI_DIR}"
fi
CLI_DEST="${CLI_DIR}/meow-sound"

CAN_LINK=1
if [[ -L "${CLI_DEST}" ]]; then
  EXISTING_TARGET="$(readlink "${CLI_DEST}" || true)"
  case "${EXISTING_TARGET}" in
    */Contents/MacOS/meow-sound) ;;
    *)
      echo "Warning: '${CLI_DEST}' is an existing symlink to '${EXISTING_TARGET}' (not MeowSound); leaving it untouched." >&2
      CAN_LINK=0
      ;;
  esac
elif [[ -e "${CLI_DEST}" ]]; then
  echo "Warning: '${CLI_DEST}' already exists and is not a MeowSound symlink; leaving it untouched." >&2
  CAN_LINK=0
fi

if [[ "${CAN_LINK}" -eq 1 ]]; then
  ln -sfn "${CLI_SRC}" "${CLI_DEST}"
  RESOLVED_DEST="$(python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "${CLI_DEST}")"
  RESOLVED_SRC="$(python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "${CLI_SRC}")"
  if [[ "${RESOLVED_DEST}" != "${RESOLVED_SRC}" ]]; then
    echo "Error: failed to verify CLI symlink at ${CLI_DEST} (resolved to '${RESOLVED_DEST}', expected '${RESOLVED_SRC}')" >&2
    exit 1
  fi
  echo "Installed CLI: ${CLI_DEST} -> ${CLI_SRC}"
  case ":${PATH}:" in
    *":${CLI_DIR}:"*) ;;
    *)
      echo "Note: '${CLI_DIR}' is not in your PATH. Add it to ~/.zshrc:"
      echo "  export PATH=\"${CLI_DIR}:\$PATH\""
      ;;
  esac
fi

echo "Installed app: ${APP_DEST}"
"${CLI_SRC}" doctor || true
echo ""
echo "Launch with: open \"${APP_DEST}\""
