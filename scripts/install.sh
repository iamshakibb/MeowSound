#!/usr/bin/env bash
# Builds SoundMix.app (release), installs it atomically to /Applications/SoundMix.app
# (or SOUNDMIX_APP_DEST), and links the `sound-mix` CLI safely on PATH.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
RAW_APP_DEST="${SOUNDMIX_APP_DEST:-/Applications/SoundMix.app}"

# Reject relative paths and non-.app bundle destinations so a typo like "$HOME/Applications"
# can never move or overwrite an unrelated directory.
case "${RAW_APP_DEST}" in
  /*) ;;
  *)
    echo "Error: SOUNDMIX_APP_DEST must be an absolute path ending in .app (got '${RAW_APP_DEST}')" >&2
    exit 1
    ;;
esac
APP_DEST="${RAW_APP_DEST%/}"
case "${APP_DEST}" in
  *.app) ;;
  *)
    echo "Error: SOUNDMIX_APP_DEST must end with .app (e.g. /Applications/SoundMix.app; got '${RAW_APP_DEST}')" >&2
    exit 1
    ;;
esac

if [[ -L "${APP_DEST}" ]]; then
  echo "Error: refusing to overwrite symlink at '${APP_DEST}'" >&2
  exit 1
fi

APP_PARENT_RAW="$(dirname "${APP_DEST}")"
if [[ ! -d "${APP_PARENT_RAW}" ]]; then
  mkdir -p "${APP_PARENT_RAW}"
fi
if [[ ! -w "${APP_PARENT_RAW}" ]]; then
  echo "Error: '${APP_PARENT_RAW}' is not writable by $(id -un)." >&2
  echo "Run with a writable per-user destination instead:" >&2
  echo "  SOUNDMIX_APP_DEST=\"\${HOME}/Applications/SoundMix.app\" ./scripts/install.sh" >&2
  exit 1
fi

# Canonicalize parent directory so CLI symlinks and running-process matching use exact paths.
APP_PARENT="$(cd "${APP_PARENT_RAW}" && pwd -P)"
APP_DEST="${APP_PARENT}/$(basename "${APP_DEST}")"

# If destination already exists, verify it is actually a SoundMix bundle before touching anything.
if [[ -e "${APP_DEST}" ]]; then
  if [[ ! -d "${APP_DEST}" || ! -f "${APP_DEST}/Contents/Info.plist" ]]; then
    echo "Error: '${APP_DEST}' exists and is not a valid macOS app bundle; refusing to overwrite." >&2
    exit 1
  fi
  EXISTING_BID="$(plutil -extract CFBundleIdentifier raw "${APP_DEST}/Contents/Info.plist" 2>/dev/null || true)"
  if [[ "${EXISTING_BID}" != "dev.soundmix.app" ]]; then
    echo "Error: '${APP_DEST}' belongs to '${EXISTING_BID:-unknown}' (expected 'dev.soundmix.app'); refusing to overwrite." >&2
    exit 1
  fi
fi

# Serialize concurrent installs targeting the same directory.
LOCK_DIR="${APP_PARENT}/.soundmix-install.lock"
if ! mkdir "${LOCK_DIR}" 2>/dev/null; then
  echo "Error: another SoundMix install appears to be in progress (${LOCK_DIR})." >&2
  exit 1
fi

STAGE_DIR=""
cleanup() {
  if [[ -n "${STAGE_DIR}" && -d "${STAGE_DIR}" ]]; then
    rm -rf "${STAGE_DIR}"
  fi
  rmdir "${LOCK_DIR}" 2>/dev/null || true
}
trap cleanup EXIT

bash "${ROOT_DIR}/scripts/bundle.sh" release

# Stage privately on the destination volume and verify signature BEFORE touching any running app.
STAGE_DIR="$(mktemp -d "${APP_PARENT}/.SoundMix.staging.XXXXXX")"
STAGED_APP="${STAGE_DIR}/SoundMix.app"
echo "Staging SoundMix.app -> ${STAGED_APP}..."
ditto "${ROOT_DIR}/target/release/SoundMix.app" "${STAGED_APP}"
codesign --verify --deep --strict "${STAGED_APP}"

# Gracefully stop ONLY running SoundMix processes matching this exact destination executable.
TARGET_EXEC="${APP_DEST}/Contents/MacOS/SoundMix"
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

RUNNING_PIDS="$(find_target_pids "${TARGET_EXEC}")"
if [[ -n "${RUNNING_PIDS}" ]]; then
  echo "Stopping running SoundMix instance at ${APP_DEST}..."
  osascript -e 'tell application id "dev.soundmix.app" to quit' >/dev/null 2>&1 || true
  for _ in 1 2 3 4 5 6; do
    if [[ -z "$(find_target_pids "${TARGET_EXEC}")" ]]; then
      break
    fi
    sleep 0.5
  done
  REMAINING="$(find_target_pids "${TARGET_EXEC}")"
  if [[ -n "${REMAINING}" ]]; then
    for pid in ${REMAINING}; do
      kill -TERM "${pid}" >/dev/null 2>&1 || true
    done
    for _ in 1 2 3 4; do
      if [[ -z "$(find_target_pids "${TARGET_EXEC}")" ]]; then
        break
      fi
      sleep 0.5
    done
  fi
  if [[ -n "$(find_target_pids "${TARGET_EXEC}")" ]]; then
    echo "Error: SoundMix at '${APP_DEST}' is still running; quit it first and re-run install.sh." >&2
    exit 1
  fi
fi

# Atomic same-volume replacement (renamex_np RENAME_SWAP when upgrading, rename when fresh).
echo "Installing SoundMix.app -> ${APP_DEST}..."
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

# Safely migrate Launch-at-Login plist if it currently points at a dev target/ build.
LAUNCH_PLIST="${HOME}/Library/LaunchAgents/dev.soundmix.app.plist"
if [[ -f "${LAUNCH_PLIST}" ]]; then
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

# Safely install the `sound-mix` CLI symlink without overwriting unrelated files or directory symlinks.
CLI_SRC="${APP_DEST}/Contents/MacOS/sound-mix"
if [[ -d "/opt/homebrew/bin" && -w "/opt/homebrew/bin" ]]; then
  CLI_DIR="/opt/homebrew/bin"
elif [[ -d "/usr/local/bin" && -w "/usr/local/bin" ]]; then
  CLI_DIR="/usr/local/bin"
else
  CLI_DIR="${HOME}/.local/bin"
  mkdir -p "${CLI_DIR}"
fi
CLI_DEST="${CLI_DIR}/sound-mix"

CAN_LINK=1
if [[ -L "${CLI_DEST}" ]]; then
  EXISTING_TARGET="$(readlink "${CLI_DEST}" || true)"
  case "${EXISTING_TARGET}" in
    */Contents/MacOS/sound-mix) ;;
    *)
      echo "Warning: '${CLI_DEST}' is an existing symlink to '${EXISTING_TARGET}' (not SoundMix); leaving it untouched." >&2
      CAN_LINK=0
      ;;
  esac
elif [[ -e "${CLI_DEST}" ]]; then
  echo "Warning: '${CLI_DEST}' already exists and is not a SoundMix symlink; leaving it untouched." >&2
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
