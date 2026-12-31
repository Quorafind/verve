# Contributing to Verve

The [roadmap](ROADMAP.md) describes the problems we want to solve and the
scenarios we use to check a fix. For a bug report, include a small example,
the result you expected, and what happened instead.

## Prerequisites

CI uses **Rust 1.99.1**. Use **Node.js 22+** for Electron packaging and
benchmarks that run Node.js. For the browser, follow the [build guide](docs/building.md#browser).

On Ubuntu, install the system libraries used by the GPUI build in CI.

```sh
sudo apt-get install -y libfontconfig-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev libxcb-randr0-dev libxcb-xfixes0-dev pkg-config
```

## Build and test

From the repository root, preview the affected tests with
`scripts/test.ps1 changed --dry-run` or `bash scripts/test.sh changed --dry-run`.
The [testing guide](docs/testing.md) lists module and feature selectors.
For browser performance and window checks, see [AGENTS.md](AGENTS.md).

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

# Release binaries with the JIT enabled
cargo build --locked --release -p verve --bin verve --features jit
cargo build --locked --release -p verve-gpui --bin electron --features jit
```

## Before opening a pull request

Run the affected tests and the three checks in the [style workflow](.github/workflows/style.yml).

```sh
cargo fmt --all --check
bash scripts/style-check.sh
cargo clippy --locked --workspace --all-targets -- -D warnings
```

The [style guide](docs/electron/style.md) and [style check](scripts/style-check.sh)
cover these conventions.

- Implement Node.js, Web, DOM, and Electron APIs in Rust. Do not use JavaScript polyfills for these APIs.
- Keep new source files at or below 1,500 lines. Split modules by responsibility.
- Reuse `verve::native` and `verve::encoding` for shared helpers.
- Keep `dbg!`, `todo!`, and `unimplemented!` out of library code. Avoid `unwrap()` in crates that enable workspace lints.
- Record changes under `crates/boa/` in [`crates/boa/SU.md`](crates/boa/SU.md).

The [Electron release workflow](.github/workflows/electron-release.yml) checks
each target's executable against a **64 MiB** limit (67,108,864 bytes).

## Licensing

By contributing, you agree that your contributions will be dual-licensed under **MIT OR Apache-2.0**.
