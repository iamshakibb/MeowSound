<p align="center">
  <img src="assets/readme/overview.png" alt="MeowSound menu bar popover showing per-app volume sliders, live level meters, and EQ and FX toggles for WhatsApp, Music, and Zen." width="100%" />
</p>

<h1 align="center">MeowSound</h1>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License" /></a>
  <img src="https://img.shields.io/badge/macOS-14.2%2B-000000.svg" alt="macOS 14.2+" />
  <img src="https://img.shields.io/badge/rust-1.98%2B-orange.svg" alt="Rust 1.98+" />
</p>

<p align="center">
  <a href="#what-meowsound-does">Features</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#installation">Install</a> ·
  <a href="#command-line-tool-meow-sound">Command line</a> ·
  <a href="#architecture-and-development">Architecture</a> ·
  <a href="#license">License</a>
</p>

MeowSound is a free, open source audio mixer for the Mac menu bar. macOS gives you one volume slider for the whole system, so MeowSound lets you set the volume, output device, equalizer, and effects for each app on its own.

It is written in Rust with [GPUI Kit](https://gpui-kit.com/) and Apple's Core Audio Process Taps through `cidre`. There is no audio driver to install, and all audio processing stays on your Mac.

---

## What MeowSound does

### Per-app volume, boost, and output routing

Every app gets its own volume slider from mute up to 400% (+12 dB). When you boost a quiet call or video above 100%, a soft-knee limiter softens the loud peaks.

You can also pick a separate output device for each app. For example, you can keep calls in your headphones while music plays on your desk speakers at the same time. If you want audio on more than one device at once, you can combine speakers or headphones into a multi-device output group.

<p align="center">
  <img src="assets/readme/outputs.png" alt="MeowSound output picker assigning WhatsApp to Headphones while Music plays on Desk Speakers." width="100%" />
</p>

### Voice Denoise and Audio Unit effects

Voice Denoise cleans up incoming audio from any app, such as WhatsApp, Teams, Zoom, or a browser tab. When the person you are listening to has keyboard clicks, traffic, water, or room noise in the background, turning on Voice Denoise removes that noise in real time.

It uses Apple's built-in `AUSoundIsolation` model on your Mac and falls back automatically to an allocation-free pure-Rust RNNoise denoiser when a stream uses an unsupported sample rate or format. Inside the same `FX` view, you can also load up to 4 installed macOS Audio Unit effects (`aufx` / `aumf`, including Apple's built-in units and third-party plugins) per app with live bypass and parameter sliders.

<p align="center">
  <img src="assets/readme/voice-denoise.png" alt="MeowSound Effects view for WhatsApp showing Voice Denoise active with a strength slider and an AUSoundIsolation Audio Unit slot." width="100%" />
</p>

### 10-band equalizer, balance, and mono

Each app and each output device has its own 10-band equalizer (`32 Hz` to `16 kHz`, `+/-12 dB`). Each app also has left/right stereo balance (`-100%` to `+100%`) and dual-mono downmix. You can start from 6 built-in presets (`Flat`, `Bass Boost`, `Vocal Clarity`, `Late Night`, `Treble Boost`, `Podcast`) or save and delete your own.

<p align="center">
  <img src="assets/readme/equalizer.png" alt="MeowSound EQ and Balance view for Music showing stereo balance, mono toggle, presets, and a 10-band equalizer." width="100%" />
</p>

### Other everyday controls

- **Keep music at full volume during calls:** Prevents macOS from ducking media apps during FaceTime, WhatsApp, Teams, and Zoom calls (`AudioDeviceDuck`), while still letting you adjust each call app's volume, mute, EQ, Voice Denoise, and output. An optional `Auto-bypass call apps` toggle is available in Settings.
- **Bluetooth call quality helper:** An opt-in setting keeps your current microphone when a Bluetooth headset connects so your headset stays out of muffled low-bandwidth mode. Settings shows which microphone is active, whether it affects headset audio quality, and a button to switch.
- **Software volume for fixed-volume outputs:** Adds volume and mute control to HDMI/DisplayPort monitors, USB DACs, and multi-device output groups. You can adjust it with global shortcuts (`⌃⌥⌘↑` / `⌃⌥⌘↓`) or opt-in hardware `F10`/`F11`/`F12` media keys (Super Volume Keys, with `Option+Shift` for fine steps).
- **Focused app list:** Shows apps currently playing sustained audio along with your starred favorites, filtering out brief notification dings and mic-only tools (with a Settings toggle to show silent apps). Use the `+` button to search, pin, or launch installed apps ahead of time.
- **Themes, shortcuts, and menu bar controls:** Includes **macOS Native** and **Soft Minimal** popover themes, collapsible System Audio controls, native app icons, live menu bar mute and call indicators, hideable virtual devices, optional Launch at Login (`KeepAlive = false`), and customizable Carbon global shortcuts (defaults: `⌃⌥⌘S` popover, `⌃⌥⌘M` output mute, `⌃⌥⌘I` mic mute, `⌃⌥⌘↑`/`⌃⌥⌘↓` output volume).

---

## How it works

- **No HAL driver and no persistent daemon:** MeowSound uses Apple's Core Audio Process Taps (`macOS 14.2+`) instead of injecting an `AudioServerPlugIn` into `coreaudiod` or running a `KeepAlive` LaunchAgent.
- **Direct hardware output by default:** Apps you have not modified stay on direct macOS hardware output. A Process Tap attaches lazily only when an app has an active change (volume, mute, balance, mono, EQ, Voice Denoise, Audio Unit effects, custom output route, or call un-ducking).
- **Local only and fail-open:** All audio processing happens on your Mac. Nothing is recorded or transmitted, microphone input is never intercepted, and quitting or crashing restores direct hardware audio immediately.

<details>
<summary>Technical audio engine details</summary>

- **Lazy Process Taps and recovery:** Core Audio process activity notifications (`kAudioProcessPropertyIsRunning` and `kAudioProcessPropertyDevices`) re-attach taps within milliseconds on pause and resume, recover across Bluetooth A2DP and HFP sample-rate switches, reset disconnected per-app output routes back to *Follow System Output* after a 5 s grace period, warn in an app's row when a saved route keeps it off the current system output, and fail open if a tap stalls.
- **Gain, balance, and limiting:** Perceptual power-2.5 loudness taper across `0%..100%` on a split-scale slider (center `100%` unity marker, right half `100%..400%` boost zone), click-free 5 ms gain/pan/mono ramps, and a downstream soft-knee limiter active on boost or positive EQ gain.
- **Zero-allocation DSP and EQ:** Lock-free, allocation-free RBJ biquad 10-band EQ (`32 Hz..16 kHz`, `+/-12 dB`) with automatic Nyquist bypass on 16 kHz Bluetooth HFP streams.
- **Voice Denoise and AU chain:** Prefers Apple's `AUSoundIsolation` (`aufx/vois/appl`, Voice mode, live `0%..100%` wet/dry mix) with an automatic allocation-free pure-Rust RNNoise fallback and zero idle denoiser allocation when disabled. Hosts up to 4 installed `aufx` / `aumf` Audio Units per app in an ordered fail-open chain.
- **Multi-device output groups and priority switching:** Stacked Core Audio `AggregateDevice` groups keyed by stable `DeviceUID` (never transient `AudioObjectID`), wired clock-master ranking, drift compensation on secondary members, automatic offline member eviction, 16 kHz Bluetooth HFP warning badges, and opt-in output and input device priority auto-switching on plug and unplug.
- **Low idle overhead:** Lazy popover creation so no UI frames render while the menu bar panel is closed.

</details>

---

## Requirements

- **macOS 14.2 or later** (required for Core Audio Process Taps; tested on Apple Silicon up through macOS 26.x)
- **Rust 1.98 or later** (`Cargo.toml` sets `rust-version = "1.98"`; [`rust-toolchain.toml`](rust-toolchain.toml) pins `1.100.1`, which `rustup` installs automatically)
- **Xcode Command Line Tools** (`xcode-select --install`, which provides `clang` and `codesign`)

There is no prebuilt `.dmg` download yet, so you currently build MeowSound from source.

---

## Installation

### 1. Clone the repository

```bash
git clone https://github.com/iamshakibb/MeowSound.git
cd MeowSound
```

### 2. Create a one-time local code-signing certificate (Recommended)

macOS ties **System Audio Recording** TCC permissions to an app's code-signing identity. Ad-hoc signatures change hash on every rebuild and cause Process Taps to receive silence until you toggle the permission off and on again. Creating a local self-signed certificate once keeps your permission working across rebuilds:

```bash
./scripts/make_cert.sh
```

Then trust the certificate for code signing:

- Open **Keychain Access** -> **login** keychain -> double-click **`MeowSound Local Dev`** -> expand **Trust** -> set **Code Signing** to **Always Trust**.
- Or via the command line: export the certificate and run `security add-trusted-cert -r trustRoot -p codeSign`.

The private key is imported as non-exportable and `codesign` is not on its access list (only `/usr/bin/security`, which imported it). Because of that, every build asks for your login keychain password so `codesign` can use the **`MeowSound Local Dev`** key. Click **Allow**, not **Always Allow**: choosing **Always Allow** would let any process running as your user silently sign code as MeowSound through `codesign` and inherit its System Audio Recording permission.

### 3. Build, sign, and install

```bash
./scripts/install.sh
```

This builds `MeowSound.app` in release mode, signs it with `MeowSound Local Dev` using the hardened runtime (the only entitlement is `com.apple.security.cs.disable-library-validation`, which lets MeowSound load third-party Audio Unit effects in-process), bundles `Contents/Resources/THIRD_PARTY_NOTICES.txt`, atomically installs the app to `/Applications/MeowSound.app`, and symlinks the `meow-sound` CLI into `/opt/homebrew/bin` (falling back to `/usr/local/bin` or `~/.local/bin`).

On a standard non-admin account, install into your user Applications folder instead:

```bash
MEOWSOUND_APP_DEST="$HOME/Applications/MeowSound.app" ./scripts/install.sh
```

### 4. Launch and grant permission

```bash
open /Applications/MeowSound.app
```

When macOS prompts you (or when MeowSound shows the permission banner), enable **MeowSound** in:
**System Settings -> Privacy & Security -> Screen & System Audio Recording -> System Audio Recording Only**.

---

## Command line tool (`meow-sound`)

The `meow-sound` CLI supports [`nriley/SoundSource`](https://github.com/nriley/SoundSource)-compatible flags along with device inspection, diagnostics, and live smoke-test commands:

```bash
# Quick status and default device controls
meow-sound                 # Summary of Output, Input, and System Alert devices and volumes
meow-sound -o              # Print default output device
meow-sound -o "Speakers"   # Switch default output device (by name or UID)
meow-sound -O 0.75         # Set default output volume (0.0..1.0)
meow-sound -M / -m         # Mute / unmute default output
meow-sound -i [device]     # Display or set default input device
meow-sound -I [0..1]       # Display or set default input volume
meow-sound -s [device]     # Display or set system alert output device
meow-sound -S [0..1]       # Display or set system alert volume

# Inspection and diagnostics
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

## Configuration, troubleshooting, and uninstall

- **Configuration file:** `~/Library/Application Support/dev.meowsound.app/config.toml`
- **Log files:** `~/Library/Logs/MeowSound/` (current and previous log, about 1 MB each)
- **Launch-at-Login plist (when enabled in Settings):** `~/Library/LaunchAgents/dev.meowsound.app.plist`
- **Conflicting capture tools:** Avoid running two system-audio capture apps at once (such as Rogue Amoeba SoundSource and MeowSound). Run `meow-sound doctor` to check for active `ARK.driver` or `arkaudiod` conflicts.
- **Silent taps after rebuilding:** Check that `MeowSound Local Dev` is set to *Always Trust* for Code Signing in Keychain Access, rebuild with `./scripts/install.sh`, and toggle MeowSound off and on in **System Audio Recording Only**.
- **Upgrading an older `make_cert.sh` certificate:** If you created `MeowSound Local Dev` with an older version of `make_cert.sh` (which pre-authorized `/usr/bin/codesign`), delete it and re-run `./scripts/make_cert.sh`:
  ```bash
  KC="$HOME/Library/Keychains/login.keychain-db"; security find-identity -p codesigning "$KC" | grep -E '^ *[0-9]+\) [0-9A-F]{40} "MeowSound Local Dev"( \([A-Za-z_]+\))?$' | awk '{print $2}' | sort -u | while read -r h; do security delete-identity -t -Z "$h" "$KC"; done
  ```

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

## Architecture and development

| Crate | Purpose |
|---|---|
| `crates/rnnoise` | `#![forbid(unsafe_code)]` allocation-free real-time RNNoise voice denoiser derived from `nnnoiseless` (`BSD-3-Clause`, see [`crates/rnnoise/COPYING`](crates/rnnoise/COPYING)). |
| `crates/dsp` | `#![forbid(unsafe_code)]` lock-free gain, balance, and mono smoothing, 10-band RBJ biquad EQ, soft-knee limiter, peak VU meter, and resampled RNNoise wrapper. |
| `crates/audio-hal` | Isolated `unsafe` FFI over `cidre` and Core Audio: UID devices, process-tree grouping, RAII `ProcessTapSession`, Apple `AUSoundIsolation` and general AU effect hosting, `OutputGroupSession`, `CallDuckingGuard`, and diff-based HAL property listeners. |
| `crates/engine` | `#![forbid(unsafe_code)]` lazy tap orchestration, two-speed capped HAL event debounce, Output Group lifecycle, Bluetooth and sample-rate recovery, offline route reset, watchdog fail-open, and TOML config persistence. |
| `crates/cli` | `#![forbid(unsafe_code)]` `nriley/SoundSource`-compatible CLI plus `devices`, `apps`, `groups`, `presets`, `effects`, `doctor`, `tap-test`, and `group-test`. |
| `crates/app` | `gpui-kit` menu bar app (`LSUIElement`, `NSStatusItem`, floating/pinned panel, native app icons, Carbon global hotkeys, opt-in `CGEventTap` Super Volume Keys, Launch at Login). |

### Build, lint, and test

```bash
# Lint (zero warnings, enforced in CI alongside cargo fmt --all --check, tests, and cargo-deny)
cargo clippy --workspace --all-targets -- -D warnings

# Run all workspace unit and real-time zero-allocation tests
cargo test --workspace

# Run directly from source (debug)
cargo run -p meow-sound-app

# Run the CLI from source: the app binary acts as the CLI under any name but its own
ln -sf meow-sound-app target/debug/meow-sound && target/debug/meow-sound doctor
```

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for contribution guidelines and [`SECURITY.md`](SECURITY.md) for security reporting.

---

## License

MeowSound is licensed under the **MIT License**. See [`LICENSE`](LICENSE) for full terms.

Third-party components retain their respective licenses:

- `crates/rnnoise` is derived from `nnnoiseless` / RNNoise and is licensed under the **BSD-3-Clause License** (see [`crates/rnnoise/COPYING`](crates/rnnoise/COPYING)).
- External Rust crates listed in `Cargo.lock` remain governed by their respective licenses (bundled into `MeowSound.app/Contents/Resources/THIRD_PARTY_NOTICES.txt` on build).

MeowSound is not affiliated with or endorsed by Rogue Amoeba or Apple.
