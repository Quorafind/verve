# verve-wasm

WebAssembly build of the pure-Rust Verve browser engine (Bushtit JS + Immix GC + `verve` + `verve-dom` + `verve-layout` + `verve-page` + `verve-webview` software `tiny-skia` rasterizer + bundled OFL fonts), powering the on-demand live engine sandbox on `https://verve.rs/#sandbox`.

## Build

```sh
cargo build --manifest-path crates/verve-wasm/Cargo.toml --target wasm32-unknown-unknown --release
wasm-bindgen --target web --no-typescript --out-dir website/wasm crates/verve-wasm/target/wasm32-unknown-unknown/release/verve_wasm.wasm
wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-mutable-globals --enable-reference-types --enable-multivalue -o website/wasm/verve_wasm_bg.wasm website/wasm/verve_wasm_bg.wasm
```

## Viewport and display density

The constructor and `resize(width, height, scale)` take logical CSS dimensions.
The optional scale is the number of device pixels per logical pixel, including
any transform on the host preview. Pointer coordinates stay in CSS pixels.
Use `pixel_width` and `pixel_height` from the frame report to display a dirty
frame. The renderer reuses its pixel buffer and limits it to 12 MiB per view.

After building the web module, run `node crates/verve-wasm/tests/viewport.mjs`
from the repository root to check scaling, hit testing, CSS resolution queries
and the framebuffer budget.

## Bundled Fonts

`fonts/` contains Latin WOFF2 subsets of IBM Plex Sans (400/600), IBM Plex Mono (400), and Newsreader (400), all licensed under the SIL Open Font License 1.1.
