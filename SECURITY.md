# Security Policy

## Reporting a vulnerability

Please **do not** open a public issue for a security problem. Report it privately on GitHub:

1. Open the **Security** tab of this repository.
2. Click **Report a vulnerability**.
3. Describe the problem, the steps to reproduce it, and your macOS version and hardware.

MeowSound is maintained by one person in their spare time. Only the latest version of `main` gets fixes.

## Security and privacy model

- **Local only:** audio is processed on your Mac. MeowSound does not save audio to disk or send it over the network.
- **No microphone capture:** Process Taps read the output of other apps, not the microphone.
- **Local logs:** `~/Library/Logs/MeowSound` holds app names, device names and errors. Read a log before you attach it to a public issue.
- **One entitlement:** the app uses the macOS Hardened Runtime with only `com.apple.security.cs.disable-library-validation`, which third-party Audio Unit effects need. An Audio Unit you turn on runs inside MeowSound with its permissions, so use only ones you trust.
- **Isolated `unsafe` code:** `crates/rnnoise`, `crates/dsp`, `crates/engine` and `crates/cli` use `#![forbid(unsafe_code)]`. Core Audio calls live in `crates/audio-hal` and macOS UI calls in `crates/app`.
- **Local signing key:** `./scripts/make_cert.sh` imports a non-exportable key without giving `codesign` access to it. Choose **Allow**, not **Always Allow**, when macOS asks during a build.
