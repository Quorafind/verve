# verve-wasm

WebAssembly build of the pure-Rust Verve browser engine (Bushtit JS + Immix GC + `verve` + `verve-dom` + `verve-layout` + `verve-page` + `verve-webview` software `tiny-skia` rasterizer + bundled OFL fonts), powering the on-demand live engine sandbox on `https://verve.rs/#sandbox`.

## Build

```sh
cargo build --manifest-path crates/verve-wasm/Cargo.toml --target wasm32-unknown-unknown --release
wasm-bindgen --target web --no-typescript --out-dir website/wasm crates/verve-wasm/target/wasm32-unknown-unknown/release/verve_wasm.wasm
wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-mutable-globals --enable-reference-types --enable-multivalue -o website/wasm/verve_wasm_bg.wasm website/wasm/verve_wasm_bg.wasm
```

## Bundled Fonts

`fonts/` contains Latin WOFF2 subsets of IBM Plex Sans (400/600), IBM Plex Mono (400), and Newsreader (400), all licensed under the SIL Open Font License 1.1.
