// 使用实际发布的 WASM，检查布局、命中和像素缓冲在变焦时是否保持一致。
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import init, { VerveSandbox } from "../../../website/wasm/verve_wasm.js";

const module_or_path = await readFile(new URL("../../../website/wasm/verve_wasm_bg.wasm", import.meta.url));
const wasm = await init({ module_or_path });
const view = new VerveSandbox(540, 430, 1);
const html = `<style>
  body { margin: 0; background: white }
  div { position: absolute; left: 100px; top: 50px; width: 40px; height: 24px; background: red }
  @media (min-resolution: 2dppx) { div { background: blue } }
</style>
<div id="button"></div>
<script>
  let clicks = 0;
  document.getElementById("button").addEventListener("click", () => {
    console.log([++clicks, innerWidth, innerHeight, devicePixelRatio].join("/"));
  });
</script>`;

function frame(json, w, h) {
  const result = JSON.parse(json);
  assert.ok(result.ok && result.dirty);
  assert.deepEqual([result.width, result.height], [540, 430]);
  assert.deepEqual([result.pixel_width, result.pixel_height], [w, h]);
  assert.equal(view.framebuffer_len(), w * h * 4);
  const bytes = new Uint8Array(wasm.memory.buffer, view.framebuffer_ptr(), w * h * 4);
  return (x, y) => [...bytes.slice((y * w + x) * 4, (y * w + x + 1) * 4)];
}

function click() {
  view.pointer_down(120, 60, 0, 1, 1);
  return JSON.parse(view.pointer_up(120, 60, 0, 0, 1)).console.at(-1)?.text;
}

try {
  const initial = frame(view.load_html(html), 540, 430);
  assert.deepEqual(initial(120, 60), [255, 0, 0, 255]);
  const ptr = view.framebuffer_ptr();
  assert.equal(click(), "1/540/430/1");
  assert.equal(view.framebuffer_ptr(), ptr);
  const dense = frame(view.resize(540, 430, 2), 1080, 860);
  assert.deepEqual(dense(199, 120), [255, 255, 255, 255]);
  assert.deepEqual(dense(200, 120), [0, 0, 255, 255]);
  assert.equal(click(), "2/540/430/2");
  assert.equal(JSON.parse(view.resize(540, 430, 2)).dirty, false);
  frame(view.resize(540, 430, 1.25), 675, 538);
  assert.equal(click(), "3/540/430/1.25");
  frame(view.resize(540, 430, 0.5), 270, 215);
  const large = JSON.parse(view.resize(1920, 1440, 8));
  assert.ok(large.ok && large.dirty && large.pixel_width >= 1920);
  assert.ok(view.framebuffer_len() <= 12 * 1024 * 1024);
  console.log("Viewport, DPR, hit testing and framebuffer budget passed.");
} finally {
  view.free();
}
