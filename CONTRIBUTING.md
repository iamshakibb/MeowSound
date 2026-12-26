# Contributing to MeowSound

Thanks for your interest in contributing to MeowSound!

## Prerequisites

- **macOS 14.2+** (Core Audio Process Taps API)
- **Rust 1.98+** (automatically selected by [`rust-toolchain.toml`](rust-toolchain.toml))
- **Xcode Command Line Tools** (`xcode-select --install`)

## Development Workflow

1. Fork the repository and create a feature branch from `main`.
2. Make your changes, keeping real-time audio callback paths allocation-free and lock-free.
3. Run the same checks that CI enforces before opening a pull request:

```bash
# Formatting
cargo fmt --all --check

# Clippy (zero warnings allowed)
cargo clippy --workspace --all-targets --locked -- -D warnings

# Unit and real-time zero-allocation tests
cargo test --workspace --locked

# Dependency & license audit (requires `cargo-deny`)
cargo deny --locked check advisories bans licenses sources
```

## Guidelines

- **Real-time safety:** Never allocate, lock mutexes, or perform I/O inside Core Audio IO callbacks (`crates/dsp`, `crates/rnnoise`, `crates/audio-hal/src/tap/io_proc.rs`).
- **Unsafe isolation:** `crates/rnnoise`, `crates/dsp`, `crates/engine`, and `crates/cli` use `#![forbid(unsafe_code)]`. Any new `unsafe` block in `crates/audio-hal` or `crates/app` must include a `// SAFETY:` comment explaining the invariant.
- **Tests:** Add unit tests (using the fake HAL seam in `crates/engine` where appropriate) for bug fixes and new behavior.
- **License:** By submitting a contribution, you agree that your contribution will be licensed under the repository's [MIT License](LICENSE) (or `BSD-3-Clause` for changes within `crates/rnnoise`).
