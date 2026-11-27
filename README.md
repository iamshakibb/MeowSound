# SoundMix

Lightweight, native macOS menu bar audio controller written in Rust using [GPUI Kit](https://gpui-kit.com/) and Apple's native Core Audio Process Taps (`cidre`).

## Why SoundMix

- **Zero HAL plugins, zero persistent daemon:** No `AudioServerPlugIn` injected into `coreaudiod` and no `KeepAlive` LaunchAgent. Quitting or crashing immediately restores untouched direct hardware audio.
- **Bluetooth-resilient:** Tracks devices strictly by stable `DeviceUID` (never transient `AudioObjectID`), handles A2DP ↔ HFP sample-rate switches cleanly, and never intercepts microphone input.
- **Call Un-Ducking (`AudioDeviceDuck`):** Keeps media apps (browsers, music) at full volume during FaceTime / WhatsApp / Zoom calls while automatically bypassing active duplex call apps to preserve echo cancellation.
- **Lazy Process Taps & Fail-Open Watchdog:** Untouched apps (100%, unmuted, default output) are not tapped during normal use. Stalled taps rebuild once and fail open rather than leaving an app silent.
- **Low RAM & 0 FPS Idle:** Menu bar popover is created lazily on first click and renders zero frames when hidden.

## Requirements

- macOS 14.2+ (tested on macOS 26.6.2, Apple Silicon)
- Rust 1.91+ (tested on Rust 1.99.0)

## Quick Start

```bash
# 1. One-time local code-signing cert (keeps macOS System Audio Recording TCC stable across rebuilds)
./scripts/make_cert.sh

# 2. Build and sign SoundMix.app (release)
./scripts/bundle.sh release

# 3. Launch SoundMix in the menu bar
open target/release/SoundMix.app
```

> **Note:** Do not run two system audio capture apps simultaneously (e.g. SoundSource + SoundMix). Run `sound-mix doctor` to check for active `ARK.driver` / `arkaudiod` conflicts.

## CLI (`sound-mix`)

Compatible with [`nriley/SoundSource`](https://github.com/nriley/SoundSource) flags plus modern inspection commands:

```bash
sound-mix                 # Summary of Output, Input, and System devices + volumes
sound-mix -o              # Print default output device
sound-mix -o "Speakers"   # Switch default output device (by name or UID)
sound-mix -O 0.75         # Set output volume (0.0..1.0)
sound-mix -M / -m         # Mute / unmute output
sound-mix -i / -I / -s / -S
sound-mix devices --json  # All live devices with stable UIDs & sample rates
sound-mix apps --json     # Audio apps grouped by responsible parent app
sound-mix doctor          # Check HAL conflicts, sample rates, active voice calls
sound-mix tap-test Zen --volume 0.5 --seconds 5 --unduck
```

## Workspace Architecture

- `crates/dsp` (`#![forbid(unsafe_code)]`) — Lock-free atomic gain smoothing, 200% soft-knee limiter, peak VU meter.
- `crates/audio-hal` — Isolated `unsafe` FFI over `cidre` (UID devices, process-tree grouping, RAII `ProcessTapSession`, `CallDuckingGuard`, HAL listeners).
- `crates/engine` (`#![forbid(unsafe_code)]`) — Lazy tap orchestration, BT/sample-rate recovery, watchdog fail-open, TOML config (`~/Library/Application Support/dev.soundmix.app/config.toml`).
- `crates/cli` (`#![forbid(unsafe_code)]`) — Scriptable CLI + `doctor` + `tap-test`.
- `crates/app` — `gpui-kit` menu bar popover (`LSUIElement`, `NSStatusItem`, floating/pinned panel).
