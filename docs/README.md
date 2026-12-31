# Verve documentation

[Download Verve Browser](https://github.com/Quorafind/verve/releases?q=browser-v) · [Try it online](https://verve.rs/#sandbox) · [Build from source](building.md) · [Roadmap](../ROADMAP.md)

## Browser

- [Install and run Verve](browser-start.md#english) ([简体中文](browser-start.md#简体中文)).
- [Manage workspaces](browser-workspaces.md) ([简体中文](browser-workspaces.zh-CN.md)). Organize tabs, switch profiles, and split the window.
- [Configure website protection](browser-protection.md). Block ads and trackers or import local rules.
- [Load extensions](browser-start.md#extensions) and check [supported extension APIs](browser-extensions.md).
- [Copy and read a feedback report](browser-feedback.md). Diagnose a slow or unresponsive tab before reloading it.
- [Automate the browser](browser-automation.md). Control the browser and inspect pages from scripts.
- [Customize window components](browser-components.zh-CN.md) and [test Rune and GPUI windows](browser-gui.zh-CN.md) (both in Chinese).

## JavaScript and desktop apps

- [Verve CLI](verve-cli.md). Run JavaScript or TypeScript, install packages, and configure permissions, caching, and proxies.
- [Examples and self-tests](../examples/showcase/README.md) ([简体中文](../examples/showcase/README.zh-CN.md)). Try CLI workloads and packaged desktop apps.
- [Run an installed Electron app](electron/replace-installed-app.md). Test a copy and review [known compatibility gaps](electron/compat.md).
- [Package an app with `@verve/electron`](../crates/verve-electron-npm/electron/README.md). Configure npm aliases, packaging tools, and download mirrors.
- [Embed Verve in Rust](building.md#embedding) or use a [web view](../crates/verve-webview/).

## Performance

[Browser results](../Performance-Browser.md) · [Electron results](../Performance-Electron.md) · [CLI results](../Performance-CLI.md)

- [Measure page startup](browser-performance.md) ([简体中文](browser-performance.zh-CN.md)). Compare first and repeat visits and inspect rendering timings.
- [Profile desktop apps](electron/perf.md). Measure startup, memory, IPC, and scrolling.
- [Benchmark JavaScript](electron/perf-js.md). Run the throughput and scaling tests.
- [Track binary size](electron/size.md). See how build profiles and features affect the executable.

## Development

- [Contributing](../CONTRIBUTING.md) · [Running tests](testing.md) · [Reporting security issues](../SECURITY.md)
- [Rendering architecture](building.md#architecture) · [Taffy layout algorithms](../crates/taffy/README.md) · [CSS compatibility results](css-compat-progress.md) (Chinese)
- [Startup and code caching](startup.md) · [Boa changes](../crates/boa/SU.md) · [Experimental JavaScript interpreter](../crates/verve-js/README.md)
- [Early Cranelift JIT design](jit.md) · [JIT v2 design](jit-v2/README.md) (Chinese)
- [Coding style](electron/style.md) · [Development conventions](electron/conventions.md) (both in Chinese)

## Engineering archive

The [Electron architecture notes](electron/README.md) and [implementation specs](electron/packages/)
cover earlier design decisions and milestones. The code once under `boa/` and
`patches/taffy/` now lives in [`crates/boa/`](../crates/boa/) and
[`crates/taffy/`](../crates/taffy/).
