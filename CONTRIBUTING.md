# Contributing to Verve

Thank you for your interest in contributing to Verve!

## Prerequisites

- **Rust 1.99.1** (pinned in CI workflows).
- **Node.js 22+** (only needed for packaging scripts under `crates/verve-electron-npm/` or running side-by-side comparisons).
- **Linux system libraries** (for building `verve-gpui`):
  ```sh
  sudo apt-get install -y libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev pkg-config
  ```

## Building & Testing

```sh
# Keep parallel build jobs reasonable for fat LTO / large crates
export CARGO_BUILD_JOBS=6

# Core runtime & CLI tests
cargo test --locked

# Headless Electron tests (no GPU / display needed)
cargo test --locked -p verve-electron

# DOM, Layout, ASAR, and GPUI unit tests
cargo test --locked -p verve-dom -p verve-layout -p verve-asar
cargo test --locked -p verve-gpui --lib

# Release binaries (with Cranelift JIT)
cargo build --locked --release -p verve --bin verve --features jit
cargo build --locked --release -p verve-gpui --bin electron --features jit
```

## Code Quality Gates

Before opening a pull request, make sure all four checks pass:

```sh
cargo fmt --all --check
bash scripts/style-check.sh
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Key rules enforced by `scripts/style-check.sh` and [`docs/electron/style.md`](docs/electron/style.md):
- **Pure Rust APIs**: Do not implement Node, Web, DOM, or Electron APIs via JavaScript polyfills.
- **File size discipline**: New source files must stay under 1,500 lines; split responsibilities cleanly into modules.
- **One native toolkit**: Reuse `verve::native` and `verve::encoding` instead of duplicating helpers.
- **No `dbg!`, `todo!`, or `unimplemented!`** in library code, and avoid `unwrap()` in workspace crates that enable `[lints] workspace = true`.
- **Binary size cap**: The stripped Windows x64 `electron.exe` release binary (with JIT) must stay under **40 MiB** (`41,943,040` bytes).
- **Boa changes**: Any edit under `crates/boa/` must be recorded in [`crates/boa/SU.md`](crates/boa/SU.md).

## Licensing

By contributing, you agree that your contributions will be dual-licensed under **MIT OR Apache-2.0**.
