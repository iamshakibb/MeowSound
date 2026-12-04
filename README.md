# MeowSound

Lightweight, native macOS menu bar audio controller written in Rust using [GPUI Kit](https://gpui-kit.com/) and Apple's native Core Audio Process Taps (`cidre`).

## Features

- **Zero HAL plugins, zero persistent daemon:** No `AudioServerPlugIn` injected into `coreaudiod` and no `KeepAlive` LaunchAgent. Never intercepts microphone input. Quitting or crashing immediately restores untouched direct hardware audio.
- **Lazy Process Taps & Fail-Open Watchdog:** Apps stay on untouched direct macOS hardware output until you change their volume, mute, balance, mono, EQ, or output route. Automatically handles Bluetooth A2DP ↔ HFP sample-rate switches and restores direct audio if a tap stalls.
- **Per-App Volume, 400% (+12 dB) Boost, Balance & Mono Downmix:** Perceptual power-2.5 loudness taper across `0%–100%` with a split-scale slider (center `100%` unity marker, right-half `100%–400%` boost zone), click-free 5 ms gain/pan/mono ramps, soft-knee limiter protecting output hardware on boost or positive EQ gain, L/R balance (`-100%..+100%`), and dual-mono downmix.
- **Per-App Output Noise Cancellation (Voice Denoise):** Real-time pure-Rust RNNoise neural denoiser inside each app's `FX` drawer to strip fan, air/wind, AC, and background hiss from incoming call or media audio (WhatsApp, Teams, Zoom, browsers, etc.) with a live `0%–100%` strength blend, native `48 kHz` and automatic `16 kHz` Bluetooth HFP / `44.1 kHz` / `96 kHz` resampling, and zero idle RAM when disabled.
- **10-Band Per-App & Per-Device EQ + Built-In & Custom Presets:** Lock-free, zero-allocation RBJ biquad EQ (32 Hz – 16 kHz, ±12 dB) with automatic Nyquist bypass on 16 kHz Bluetooth HFP, 6 built-in presets (`Flat`, `Bass Boost`, `Vocal Clarity`, `Late Night`, `Treble Boost`, `Podcast`), saveable/deletable custom user presets, and automatic Per-Device/Headphone EQ profiles applied per output device.
- **Bluetooth-Resilient Multi-Device Output Groups & Priority Auto-Switching:** Stacked Core Audio `AggregateDevice` groups keyed by stable `DeviceUID` (never transient `AudioObjectID`), hardware clock-master ranking, drift compensation on secondary members, automatic offline member eviction, 16 kHz BT HFP warning badges, non-nested Process Tap routing, plus opt-in Output & Input Device Priority Auto-Switching on plug/unplug.
- **Call Un-Ducking (`AudioDeviceDuck`) & Call App Volume Control:** Keeps media apps at full volume during FaceTime / WhatsApp / Teams / Zoom calls while letting you directly adjust calling app output volume, mute, EQ, and routing (never touches your microphone; untouched call apps at 100% stay on direct hardware audio, with opt-in `Auto-bypass` in Settings).
- **Focused Applications List & Pin/Start Favorites:** By default shows only apps actively outputting sustained sound plus your starred (`★`) favorites (hiding mic-only utilities and brief notification dings, with an opt-in toggle in Settings for silent apps). Click **`+ Add`** to search and pin or launch any installed macOS app ahead of time so its volume, EQ, and route are ready before audio starts.
- **Audio Unit (AU) Effects Hosting:** Discover and host installed macOS Audio Unit effects (`aufx` / `aumf`, such as Apple `AULowpass`, `AUDynamicsProcessor`, `AUPeakLimiter`, `AUDelay`, and third-party plugins) per app in an ordered fail-open chain with live lock-free bypass and real-time parameter sliders.
- **Super Volume Keys (HDMI / USB DAC Software Volume):** Automatic software volume & mute control for fixed-volume mono/stereo HDMI/DisplayPort displays, USB DACs, and Multi-Device Output Groups (applied across tapped user apps without installing a HAL driver), controllable via zero-permission global volume hotkeys (`⌃⌥⌘↑` / `⌃⌥⌘↓`) or opt-in hardware `F10`/`F11`/`F12` media key interception (including `Option+Shift` fine steps) in Settings.
- **Menu Bar Polish & Customizable Global Hotkeys:** Native macOS app icons in popover rows, live menu bar output-mute / mic-mute / call status icon, hide noisy virtual devices from pickers, opt-in Launch at Login (`KeepAlive = false`), and customizable zero-permission Carbon global hotkeys (defaults: `⌃⌥⌘S` toggle popover, `⌃⌥⌘M` toggle output mute, `⌃⌥⌘I` toggle microphone mute, `⌃⌥⌘↑`/`⌃⌥⌘↓` output volume up/down — rebindable or toggleable anytime in Settings).
- **Low RAM & 0 FPS Idle:** Menu bar popover is created lazily on first click and renders zero frames when hidden (~53 MB idle RSS, 0.0% idle CPU).

## Requirements

- macOS 14.2+ (tested on macOS 26.6.2, Apple Silicon)
- Rust 1.91+ (tested on Rust 1.99.0)
- Xcode Command Line Tools (`swift` + `iconutil` for generating `MeowSound.icns`; bundling continues cleanly without an icon if `swift` is absent)

## Quick Start & Install

```bash
# 1. One-time local code-signing cert (keeps macOS System Audio Recording TCC stable across rebuilds)
./scripts/make_cert.sh
# In Keychain Access -> login -> "MeowSound Local Dev" -> Trust -> Code Signing: Always Trust

# 2. Build, sign, and install to /Applications/MeowSound.app + meow-sound CLI symlink
#    (For standard non-admin accounts: MEOWSOUND_APP_DEST="$HOME/Applications/MeowSound.app" ./scripts/install.sh)
./scripts/install.sh

# 3. Launch MeowSound in the menu bar
open /Applications/MeowSound.app
```

> **Note:** Do not run two system audio capture apps simultaneously (e.g. SoundSource + MeowSound). Run `meow-sound doctor` to check for active `ARK.driver` / `arkaudiod` conflicts.

## CLI (`meow-sound`)

Compatible with [`nriley/SoundSource`](https://github.com/nriley/SoundSource) flags plus modern inspection and verification commands:

```bash
meow-sound                 # Summary of Output, Input, and System devices + volumes
meow-sound -o              # Print default output device
meow-sound -o "Speakers"   # Switch default output device (by name or UID)
meow-sound -O 0.75         # Set output volume (0.0..1.0)
meow-sound -M / -m         # Mute / unmute output
meow-sound -i / -I / -s / -S
meow-sound devices --json  # All live devices with stable UIDs & sample rates
meow-sound apps --json     # Audio apps grouped by responsible parent app
meow-sound groups          # Configured Multi-Device Output Groups and live/offline status
meow-sound presets         # Built-in and user-saved custom 10-band EQ presets
meow-sound effects --json  # Installed macOS Audio Unit effects (aufx / aumf)
meow-sound doctor          # Check HAL conflicts, sample rates, active voice calls
meow-sound tap-test Zen --volume 0.5 --preset bass_boost --seconds 5 --unduck
meow-sound group-test "MacBook Pro Speakers" "AirPods" --seconds 3
```

## Workspace Architecture

- `crates/dsp` (`#![forbid(unsafe_code)]`) — Lock-free gain/balance/mono smoothing, 10-band RBJ biquad EQ, soft-knee limiter, peak VU meter.
- `crates/audio-hal` — Isolated `unsafe` FFI over `cidre` (UID devices, process-tree grouping, RAII `ProcessTapSession`, `OutputGroupSession`, `CallDuckingGuard`, HAL listeners).
- `crates/engine` (`#![forbid(unsafe_code)]`) — Lazy tap orchestration, Output Group lifecycle, BT/sample-rate recovery, watchdog fail-open, TOML config (`~/Library/Application Support/dev.meowsound.app/config.toml`).
- `crates/cli` (`#![forbid(unsafe_code)]`) — `nriley/SoundSource`-compatible CLI + `groups` / `presets` / `doctor` / `tap-test` / `group-test`.
- `crates/app` — `gpui-kit` menu bar popover (`LSUIElement`, `NSStatusItem`, floating/pinned panel, native app icons, Carbon global hotkeys, opt-in `CGEventTap` Super Volume Keys, Launch at Login).
