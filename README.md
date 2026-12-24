<p align="center">
  <img src="assets/MeowSoundIcon.png" alt="MeowSound App Icon" width="128" height="128" />
</p>

<h1 align="center">MeowSound</h1>

<p align="center">
  Lightweight, native macOS menu bar audio controller written in Rust using <a href="https://gpui-kit.com/">GPUI Kit</a> and Apple's native Core Audio Process Taps (<code>cidre</code>).
</p>

<p align="center">
  <strong>Private / Proprietary Software — All Rights Reserved (Non-Commercial)</strong>
</p>

---

## Overview

**MeowSound** gives you full per-application and per-device audio control directly from the macOS menu bar — per-app volume & 400% boost, output routing, neural voice noise cancellation, 10-band EQ, Audio Unit effects hosting, Multi-Device Output Groups, and call un-ducking — **without installing any kernel extension, `AudioServerPlugIn` HAL driver, or persistent background daemon**.

Every untouched application stays on direct macOS hardware output. Process Taps are attached lazily only when an app has an active modification (volume, mute, balance, mono, EQ, Voice Denoise, AU effects, custom route, or call un-ducking), and quitting or crashing immediately restores untouched direct hardware audio.

---

## Key Features

- **Zero HAL Plugins, Zero Persistent Daemon:** No `AudioServerPlugIn` injected into `coreaudiod` and no `KeepAlive` LaunchAgent. Never intercepts microphone input.
- **Lazy Process Taps, Instant Wake & Fail-Open Watchdog:** Apps stay on untouched direct hardware output until modified. Real-time Core Audio process activity notifications (`kAudioProcessPropertyIsRunning` / `kAudioProcessPropertyDevices`) re-attach taps within milliseconds on pause/unpause, automatically recover across Bluetooth A2DP ↔ HFP sample-rate switches, reset disconnected per-app output routes back to *Follow System Output* after a 5 s grace period, point out in an app's row when its saved route keeps it off the current system output, and fail open if a tap stalls.
- **Per-App Volume, 400% (+12 dB) Boost, Balance & Mono Downmix:** Perceptual power-2.5 loudness taper across `0%–100%` with a split-scale slider (center `100%` unity marker, right-half `100%–400%` boost zone), click-free 5 ms gain/pan/mono ramps, a soft-knee limiter protecting output hardware on boost or positive EQ gain, L/R balance (`-100%..+100%`), and dual-mono downmix.
- **Per-App Voice Noise Cancellation (Voice Denoise):** Real-time incoming audio denoising inside each app's `FX` drawer (for WhatsApp, Teams, Zoom, browsers, etc.) powered by **Apple's native `AUSoundIsolation`** (`aufx/vois/appl`, Voice mode, live `0%–100%` wet/dry mix) to strip mouse clicks, traffic, water, fans, and ambient noise, with an automatic allocation-free pure-Rust **RNNoise** fallback for unsupported sample rates/formats and zero idle RAM when disabled.
- **10-Band Per-App & Per-Device EQ + Presets:** Lock-free, zero-allocation RBJ biquad EQ (`32 Hz – 16 kHz`, `±12 dB`) with automatic Nyquist bypass on 16 kHz Bluetooth HFP, 6 built-in presets (`Flat`, `Bass Boost`, `Vocal Clarity`, `Late Night`, `Treble Boost`, `Podcast`), saveable/deletable custom presets, and automatic Per-Device / Headphone EQ profiles.
- **Audio Unit (AU) Effects Hosting:** Discover and host installed macOS Audio Unit effects (`aufx` / `aumf`, including Apple's built-in `AULowpass`, `AUDynamicsProcessor`, `AUPeakLimiter`, `AUDelay`, and third-party plugins) per app in an ordered fail-open chain with live lock-free bypass and real-time parameter sliders.
- **Bluetooth-Resilient Multi-Device Output Groups & Priority Auto-Switching:** Stacked Core Audio `AggregateDevice` groups keyed by stable `DeviceUID` (never transient `AudioObjectID`), wired clock-master ranking, high-quality drift compensation on secondary members, automatic offline member eviction, 16 kHz BT HFP warning badges, plus opt-in Output & Input Device Priority Auto-Switching on plug/unplug.
- **Call Un-Ducking (`AudioDeviceDuck`) & Call Controls:** Keeps media apps at full volume during FaceTime, WhatsApp, Teams, and Zoom calls while letting you independently adjust call app output volume, mute, EQ, Voice Denoise, and routing (with optional `Auto-bypass` in Settings).
- **Bluetooth Call Quality:** An opt-in setting keeps your current mic each time a Bluetooth headset connects, and Settings shows the mic in use and whether it muffles the headset, with a button to switch between it and the headset's.
- **Super Volume Keys (HDMI / USB DAC / Group Software Volume):** Automatic software volume & mute control for fixed-volume HDMI/DisplayPort displays, USB DACs, and Multi-Device Output Groups, controllable via zero-permission global volume hotkeys (`⌃⌥⌘↑` / `⌃⌥⌘↓`) or opt-in hardware `F10`/`F11`/`F12` media key interception (with `Option+Shift` fine steps).
- **Focused Applications List & Pin/Launch Favorites:** By default shows apps actively outputting sustained audio plus your starred (`★`) favorites (filtering out mic-only utilities and brief notification dings, with a Settings toggle to show silent apps). Use **`+ Add`** to search, pin, or launch installed macOS apps ahead of time.
- **Menu Bar Polish, Global Hotkeys & Low Overhead:** Native macOS app icons, live menu bar output-mute / mic-mute / call status indicator, hideable noisy virtual devices, opt-in Launch at Login (`KeepAlive = false`), customizable zero-permission Carbon global hotkeys (defaults: `⌃⌥⌘S` popover, `⌃⌥⌘M` output mute, `⌃⌥⌘I` mic mute, `⌃⌥⌘↑`/`⌃⌥⌘↓` output volume), lazy popover creation, and 0 FPS idle (~53 MB idle RSS, 0.0% idle CPU).

---

## Requirements

- **macOS 14.2+** (Core Audio Process Taps API; tested on macOS 26.x, Apple Silicon)
- **Rust 1.98+** (tested on Rust 1.100.1)
- **Xcode Command Line Tools** (`xcode-select --install`; provides `clang` and `codesign`)

---

## Installation

### 1. Clone the repository

```bash
git clone https://github.com/iamshakibb/MeowSound.git
cd MeowSound
```

### 2. Create a one-time local code-signing certificate (Recommended)

macOS ties **System Audio Recording** TCC permissions to an app's code-signing identity. Ad-hoc signatures change hash on every rebuild and cause Process Taps to receive silence until permission is toggled again. Creating a local self-signed certificate once keeps your permission valid across rebuilds:

```bash
./scripts/make_cert.sh
```

Then trust the certificate for code signing:
- Open **Keychain Access** → **login** keychain → double-click **`MeowSound Local Dev`** → expand **Trust** → set **Code Signing** to **Always Trust**.
- *(Or via CLI: export the cert and run `security add-trusted-cert -r trustRoot -p codeSign`.)*

The private key is imported as non-exportable and `codesign` is not on its access list (only `/usr/bin/security`, which imported it), so every build asks for your login keychain password to let `codesign` use the **`MeowSound Local Dev`** key. Click **Allow**, not **Always Allow**: "Always Allow" lets any process running as your user silently sign code as MeowSound through `codesign` and inherit its System Audio Recording permission.

If you created the certificate with an older version of `make_cert.sh` (which pre-authorized `/usr/bin/codesign`), delete it (matched by exact name, so similarly named identities are kept) with `KC="$HOME/Library/Keychains/login.keychain-db"; security find-identity -p codesigning "$KC" | grep -E '^ *[0-9]+\) [0-9A-F]{40} "MeowSound Local Dev"( \([A-Za-z_]+\))?$' | awk '{print $2}' | sort -u | while read -r h; do security delete-identity -t -Z "$h" "$KC"; done` and run `./scripts/make_cert.sh` again.

### 3. Build, sign, and install

```bash
./scripts/install.sh
```

This builds `MeowSound.app` in release mode, signs it with `MeowSound Local Dev` (hardened runtime; the only entitlement is `com.apple.security.cs.disable-library-validation`, which lets MeowSound load third-party Audio Unit effects in-process), bundles `Contents/Resources/THIRD_PARTY_NOTICES.txt`, atomically installs it to `/Applications/MeowSound.app`, and symlinks the `meow-sound` CLI into `/opt/homebrew/bin` (falling back to `/usr/local/bin` or `~/.local/bin`).

For standard non-admin accounts, install into your user Applications folder instead:

```bash
MEOWSOUND_APP_DEST="$HOME/Applications/MeowSound.app" ./scripts/install.sh
```

### 4. Launch & grant permission

```bash
open /Applications/MeowSound.app
```

When prompted by macOS (or if MeowSound displays the permission banner), enable **MeowSound** under:
**System Settings → Privacy & Security → Screen & System Audio Recording → System Audio Recording Only**.

---

## CLI Reference (`meow-sound`)

Compatible with [`nriley/SoundSource`](https://github.com/nriley/SoundSource) flags plus inspection, diagnostics, and smoke-test subcommands:

```bash
# Quick status & default device controls
meow-sound                 # Summary of Output, Input, and System Alert devices + volumes
meow-sound -o              # Print default output device
meow-sound -o "Speakers"   # Switch default output device (by name or UID)
meow-sound -O 0.75         # Set default output volume (0.0..1.0)
meow-sound -M / -m         # Mute / unmute default output
meow-sound -i [device]     # Display or set default input device
meow-sound -I [0..1]       # Display or set default input volume
meow-sound -s [device]     # Display or set system alert output device
meow-sound -S [0..1]       # Display or set system alert volume

# Inspection & diagnostics
meow-sound devices [--json]         # All live devices with stable UIDs, sample rates, transport
meow-sound apps [--active] [--json] # Audio apps grouped by responsible parent app
meow-sound groups                   # Configured Multi-Device Output Groups and member status
meow-sound presets                  # Built-in and custom 10-band EQ presets
meow-sound effects [--json]         # Installed macOS Audio Unit effects (aufx / aumf)
meow-sound doctor                   # Check HAL driver conflicts, sample rates, active voice calls

# Live verification smoke tests (automatically clean up on exit)
meow-sound tap-test Zen --volume 0.5 --preset bass_boost --seconds 5 --unduck
meow-sound tap-test WhatsApp --denoise --seconds 5
meow-sound group-test "MacBook Pro Speakers" "AirPods" --seconds 3
```

---

## Configuration, Troubleshooting & Uninstall

- **Configuration file:** `~/Library/Application Support/dev.meowsound.app/config.toml`
- **Log files:** `~/Library/Logs/MeowSound/` (current and previous log, about 1 MB each)
- **Launch-at-Login plist (when enabled in Settings):** `~/Library/LaunchAgents/dev.meowsound.app.plist`
- **Conflicting capture tools:** Avoid running two system-audio capture apps at once (such as Rogue Amoeba SoundSource + MeowSound). Run `meow-sound doctor` to check for active `ARK.driver` / `arkaudiod` conflicts.
- **Silent taps after rebuilding:** Confirm `MeowSound Local Dev` is set to *Always Trust* for Code Signing in Keychain Access, rebuild with `./scripts/install.sh`, and toggle MeowSound off/on in **System Audio Recording Only**.

To uninstall completely:

```bash
osascript -e 'tell application id "dev.meowsound.app" to quit' 2>/dev/null || true
rm -rf /Applications/MeowSound.app
rm -f /opt/homebrew/bin/meow-sound /usr/local/bin/meow-sound "$HOME/.local/bin/meow-sound"
rm -f "$HOME/Library/LaunchAgents/dev.meowsound.app.plist"
# Optional: remove saved preferences
rm -rf "$HOME/Library/Application Support/dev.meowsound.app"
# Optional: remove logs
rm -rf "$HOME/Library/Logs/MeowSound"
# Optional: remove the local code-signing certificate, its private key, and its trust setting
KC="$HOME/Library/Keychains/login.keychain-db"; security find-identity -p codesigning "$KC" | grep -E '^ *[0-9]+\) [0-9A-F]{40} "MeowSound Local Dev"( \([A-Za-z_]+\))?$' | awk '{print $2}' | sort -u | while read -r h; do security delete-identity -t -Z "$h" "$KC"; done
```

---

## Workspace Architecture & Development

| Crate | Purpose |
|---|---|
| `crates/rnnoise` | Allocation-free real-time RNNoise voice denoiser derived from `nnnoiseless` (`BSD-3-Clause`, see `crates/rnnoise/COPYING`). |
| `crates/dsp` | `#![forbid(unsafe_code)]` lock-free gain/balance/mono smoothing, 10-band RBJ biquad EQ, soft-knee limiter, peak VU meter, and resampled RNNoise wrapper. |
| `crates/audio-hal` | Isolated `unsafe` FFI over `cidre` & Core Audio: UID devices, process-tree grouping, RAII `ProcessTapSession`, Apple `AUSoundIsolation` & general AU effect hosting, `OutputGroupSession`, `CallDuckingGuard`, and diff-based HAL property listeners. |
| `crates/engine` | `#![forbid(unsafe_code)]` lazy tap orchestration, two-speed capped HAL event debounce, Output Group lifecycle, Bluetooth/sample-rate recovery, offline route reset, watchdog fail-open, and TOML config persistence. |
| `crates/cli` | `#![forbid(unsafe_code)]` `nriley/SoundSource`-compatible CLI plus `devices`, `apps`, `groups`, `presets`, `effects`, `doctor`, `tap-test`, and `group-test`. |
| `crates/app` | `gpui-kit` menu bar app (`LSUIElement`, `NSStatusItem`, floating/pinned panel, native app icons, Carbon global hotkeys, opt-in `CGEventTap` Super Volume Keys, Launch at Login). |

### Build, Lint & Test

```bash
# Lint (zero warnings, enforced in CI along with cargo fmt --check, tests, and cargo-deny)
cargo clippy --workspace --all-targets -- -D warnings

# Run all workspace unit & real-time zero-allocation tests
cargo test --workspace

# Run directly from source (debug)
cargo run -p meow-sound-app

# Run the CLI from source: the app binary acts as the CLI under any name but its own
ln -sf meow-sound-app target/debug/meow-sound && target/debug/meow-sound doctor
```

---

## License

**Proprietary — All Rights Reserved.**

This repository is **private and proprietary**, not open-source software, and is **not** licensed under the MIT License. See [`LICENSE`](LICENSE) for full terms.

- No permission is granted to copy, modify, redistribute, sublicense, or sell this software or its source code without prior written permission from the copyright holder.
- Even if source code access or builds are shared publicly in the future, **commercial use is strictly prohibited** without a separate written license agreement.
- Third-party components retain their respective licenses: `crates/rnnoise` is licensed under the **BSD-3-Clause License** (see [`crates/rnnoise/COPYING`](crates/rnnoise/COPYING)), and external dependencies listed in `Cargo.lock` remain governed by their respective licenses.
