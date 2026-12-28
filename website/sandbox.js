// Live Verve Engine Playground — lazy-loads the real pure-Rust Verve browser engine
// compiled to WebAssembly (Bushtit JS + verve-dom + verve-layout + tiny-skia + bundled OFL fonts).

import { initPreview } from "./preview.js?v=7";

const PRESETS = {
  app: {
    label: "01 · Interactive App",
    file: "interactive-app.html",
    html: `<!doctype html>
<html>
<head>
<style>
  * { box-sizing: border-box; }
  body {
    margin: 0;
    padding: 20px;
    background: #f9f9f8;
    color: #171717;
    font-family: sans-serif;
    font-size: 13px;
    line-height: 1.5;
  }
  .card {
    background: #ffffff;
    border: 1px solid #d8d8d2;
    border-radius: 6px;
    padding: 16px 18px;
  }
  .card.accent {
    background: #171717;
    color: #f9f9f8;
    border-color: #171717;
  }
  .eyebrow {
    font-family: monospace;
    font-size: 11px;
    color: #717176;
    margin-bottom: 4px;
  }
  .card.accent .eyebrow { color: #a1a1aa; }
  h1 {
    margin: 0 0 10px;
    font-family: serif;
    font-size: 24px;
    font-weight: 400;
    line-height: 1.15;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 12px 0;
  }
  .btn {
    display: inline-block;
    padding: 6px 12px;
    border-radius: 4px;
    border: 1px solid #1c1c1e;
    background: #1c1c1e;
    color: #ffffff;
    font-family: monospace;
    font-size: 12px;
    cursor: pointer;
  }
  .btn:hover { background: #333338; }
  .btn.ghost {
    background: #ffffff;
    color: #171717;
    border-color: #c8c8c2;
  }
  .btn.ghost:hover { background: #f2f2ee; }
  .badge {
    font-family: monospace;
    font-size: 12px;
    padding: 4px 10px;
    border-radius: 4px;
    background: #eef2ff;
    color: #1d4ed8;
    border: 1px solid #c7d2fe;
  }
  .tasks {
    margin-top: 14px;
    border-top: 1px solid #e4e4e0;
    padding-top: 12px;
  }
  .card.accent .tasks { border-top-color: #323238; }
  .item {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 7px 10px;
    margin-bottom: 6px;
    border: 1px solid #e4e4e0;
    border-radius: 4px;
    background: #fbfbfa;
    color: #171717;
    cursor: pointer;
  }
  .item:hover { border-color: #9e9e98; }
  .item.done {
    background: #f0fdf4;
    border-color: #bbf7d0;
    color: #166534;
    text-decoration: line-through;
  }
  .input-row {
    display: flex;
    gap: 6px;
    margin-top: 10px;
  }
  input[type="text"] {
    flex: 1;
    height: 30px;
    padding: 4px 8px;
    border: 1px solid #c8c8c2;
    border-radius: 4px;
    font-family: monospace;
    font-size: 12px;
    background: #ffffff;
    color: #171717;
  }
</style>
</head>
<body>
  <div class="card" id="card">
    <div class="eyebrow">REAL VERVE ENGINE · BUSHTIT JS + VERVE-DOM + TAFFY + TINY-SKIA</div>
    <h1>Interactive Pure-Rust DOM</h1>
    <p style="margin:0 0 8px;">Click any button, toggle tasks, or type in the input below. Every pixel is laid out and rasterized by Verve in WebAssembly.</p>

    <div class="row">
      <button class="btn" id="inc">+1 Click</button>
      <button class="btn ghost" id="theme">Invert Card</button>
      <span class="badge" id="count">clicks: 0</span>
    </div>

    <div class="tasks">
      <div id="list"></div>
      <div class="input-row">
        <input type="text" id="new-task" placeholder="Click here, type & press Add..." />
        <button class="btn" id="add">Add</button>
      </div>
    </div>
  </div>

  <script>
    let clicks = 0;
    const tasks = [
      { text: "Zero Chromium, zero V8 — running in WASM", done: true },
      { text: "Click a task row to toggle completion", done: false },
      { text: "Edit HTML/CSS/JS on the left and press Render", done: false }
    ];

    const listEl = document.getElementById("list");
    const countEl = document.getElementById("count");
    const inputEl = document.getElementById("new-task");

    function renderList() {
      listEl.innerHTML = "";
      tasks.forEach(function (task, idx) {
        const row = document.createElement("div");
        row.className = task.done ? "item done" : "item";
        row.textContent = (task.done ? "[x] " : "[ ] ") + task.text;
        row.addEventListener("click", function () {
          tasks[idx].done = !tasks[idx].done;
          console.log("toggled task #" + idx + " -> " + tasks[idx].done);
          renderList();
        });
        listEl.appendChild(row);
      });
    }

    document.getElementById("inc").addEventListener("click", function () {
      clicks += 1;
      countEl.textContent = "clicks: " + clicks;
      console.log("button clicked -> count=" + clicks);
    });

    document.getElementById("theme").addEventListener("click", function () {
      const card = document.getElementById("card");
      card.classList.toggle("accent");
      console.log("card class -> " + card.className);
    });

    document.getElementById("add").addEventListener("click", function () {
      const val = (inputEl.value || "").trim();
      if (!val) return;
      tasks.push({ text: val, done: false });
      inputEl.value = "";
      console.log("added task: " + val);
      renderList();
    });

    renderList();
    console.log("Verve sandbox booted: " + tasks.length + " tasks mounted");
  </script>
</body>
</html>`
  },
  float: {
    label: "02 · Float & Editorial",
    file: "editorial-float.html",
    html: `<!doctype html>
<html>
<head>
<style>
  * { box-sizing: border-box; }
  body {
    margin: 0;
    padding: 20px 22px;
    background: #f9f9f8;
    color: #171717;
    font-family: sans-serif;
    font-size: 13px;
    line-height: 1.62;
  }
  .kicker {
    font-family: monospace;
    font-size: 11px;
    color: #1d4ed8;
    margin-bottom: 4px;
  }
  h1 {
    margin: 0 0 10px;
    font-family: serif;
    font-size: 26px;
    font-weight: 400;
    border-bottom: 1px solid #d8d8d2;
    padding-bottom: 6px;
  }
  .infobox {
    float: right;
    width: 212px;
    margin: 2px 0 12px 16px;
    background: #ffffff;
    border: 1px solid #d4d4ce;
    border-radius: 4px;
    padding: 10px 12px;
    font-size: 11.5px;
  }
  .infobox.left {
    float: left;
    margin: 2px 16px 12px 0;
  }
  .infobox-title {
    font-family: serif;
    font-size: 15px;
    font-weight: 600;
    border-bottom: 1px solid #e4e4e0;
    padding-bottom: 6px;
    margin-bottom: 8px;
  }
  table {
    width: 100%;
    border-collapse: collapse;
    font-family: monospace;
    font-size: 11px;
  }
  td {
    padding: 4px 0;
    border-bottom: 1px solid #efefe9;
    vertical-align: top;
  }
  td.k { color: #717176; padding-right: 10px; white-space: nowrap; }
  td.v { color: #171717; font-weight: 600; }
  .toolbar {
    margin-bottom: 12px;
  }
  .btn {
    padding: 5px 11px;
    border-radius: 4px;
    border: 1px solid #1c1c1e;
    background: #1c1c1e;
    color: #fff;
    font-family: monospace;
    font-size: 11.5px;
    cursor: pointer;
  }
  p { margin: 0 0 10px; color: #303034; }
  .cards {
    clear: both;
    display: flex;
    gap: 10px;
    margin-top: 14px;
    padding-top: 12px;
    border-top: 1px solid #e4e4e0;
  }
  .mini {
    flex: 1;
    background: #ffffff;
    border: 1px solid #e4e4e0;
    border-radius: 4px;
    padding: 10px;
    font-size: 11.5px;
  }
  .mini strong {
    display: block;
    font-family: monospace;
    margin-bottom: 4px;
    color: #171717;
  }
</style>
</head>
<body>
  <div class="kicker">WPT CSS LAYOUT · FLOAT EXCLUSION + TABLE + FLEXBOX (SCROLLABLE)</div>
  <h1>Pure-Rust Web Layout</h1>

  <div class="toolbar">
    <button class="btn" id="flip">Flip Float (right / left)</button>
  </div>

  <aside class="infobox" id="box">
    <div class="infobox-title">Verve Engine</div>
    <table>
      <tr><td class="k">Language</td><td class="v">100% Rust</td></tr>
      <tr><td class="k">JS Engine</td><td class="v">Bushtit + Immix</td></tr>
      <tr><td class="k">Layout</td><td class="v">Taffy + Floats</td></tr>
      <tr><td class="k">WPT CSS</td><td class="v">60,038 / 88,783</td></tr>
      <tr><td class="k">Chromium</td><td class="v">0 bytes</td></tr>
    </table>
  </aside>

  <p>
    Wikipedia-style infoboxes rely on CSS floats clearing and wrapping adjacent inline text without overlapping paragraphs. Verve's layout engine computes float intrusion rects per line box so every sentence wraps cleanly around the side panel.
  </p>
  <p>
    Click the <strong>Flip Float</strong> button above to switch the panel between <code>float: right</code> and <code>float: left</code> live inside WebAssembly, or scroll with your mouse wheel to inspect the Flexbox cards below.
  </p>
  <p>
    Every font glyph is shaped with <code>rustybuzz</code>, outlined with <code>skrifa</code>, and composited onto a RGBA framebuffer via <code>tiny-skia</code> — without calling a single browser DOM or text API.
  </p>

  <div class="cards">
    <div class="mini">
      <strong>CSSOM 92.3%</strong>
      W3C WPT serialization, shorthand expansion &amp; custom properties.
    </div>
    <div class="mini">
      <strong>CSS Color 97.7%</strong>
      sRGB, HSL, HWB, Lab, OKLab, OKLCH &amp; color-mix().
    </div>
    <div class="mini">
      <strong>Selectors 87.7%</strong>
      :is(), :where(), :has(), @scope &amp; @container queries.
    </div>
  </div>

  <script>
    const box = document.getElementById("box");
    document.getElementById("flip").addEventListener("click", function () {
      box.classList.toggle("left");
      console.log("infobox float -> " + (box.classList.contains("left") ? "left" : "right"));
    });
    console.log("Editorial float layout ready");
  </script>
</body>
</html>`
  },
  graphics: {
    label: "03 · Grid, Canvas & SVG",
    file: "grid-canvas-svg.html",
    html: `<!doctype html>
<html>
<head>
<style>
  * { box-sizing: border-box; }
  body {
    margin: 0;
    padding: 18px 20px;
    background: #f9f9f8;
    color: #171717;
    font-family: sans-serif;
    font-size: 12.5px;
  }
  .top-grid {
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    gap: 10px;
    margin-bottom: 14px;
  }
  .stat {
    padding: 12px;
    border-radius: 6px;
    border: 1px solid #d8d8d2;
    background: linear-gradient(135deg, #ffffff 0%, #f3f4f6 100%);
    box-shadow: 0 2px 6px rgba(0, 0, 0, 0.05);
  }
  .stat .n {
    font-family: serif;
    font-size: 22px;
    color: #171717;
  }
  .stat .l {
    font-family: monospace;
    font-size: 10.5px;
    color: #717176;
  }
  .split {
    display: grid;
    grid-template-columns: 1.45fr 1fr;
    gap: 12px;
  }
  .panel {
    background: #ffffff;
    border: 1px solid #d8d8d2;
    border-radius: 6px;
    padding: 12px;
  }
  .panel-head {
    display: flex;
    justify-content: space-between;
    align-items: center;
    margin-bottom: 8px;
    font-family: monospace;
    font-size: 11px;
    color: #4a4a4d;
  }
  .btn {
    padding: 4px 9px;
    border-radius: 4px;
    border: 1px solid #1c1c1e;
    background: #1c1c1e;
    color: #fff;
    font-family: monospace;
    font-size: 11px;
    cursor: pointer;
  }
  canvas {
    display: block;
    border: 1px solid #ecece6;
    border-radius: 4px;
  }
</style>
</head>
<body>
  <div class="top-grid">
    <div class="stat"><div class="n">27.2 ms</div><div class="l">3.6x faster than Node</div></div>
    <div class="stat"><div class="n">10.9 MB</div><div class="l">Idle runtime RSS</div></div>
    <div class="stat"><div class="n">100%</div><div class="l">test262 JIT parity</div></div>
  </div>

  <div class="split">
    <div class="panel">
      <div class="panel-head">
        <span>Canvas 2D (JS + tiny-skia)</span>
        <button class="btn" id="reroll">Redraw</button>
      </div>
      <canvas id="plot" width="268" height="172"></canvas>
    </div>

    <div class="panel">
      <div class="panel-head">
        <span>Inline SVG (resvg)</span>
      </div>
      <svg width="168" height="172" viewBox="0 0 168 172">
        <defs>
          <linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
            <stop offset="0%" stop-color="#1d4ed8"/>
            <stop offset="100%" stop-color="#0f766e"/>
          </linearGradient>
        </defs>
        <rect x="6" y="6" width="156" height="160" rx="10" fill="#f9f9f8" stroke="#d4d4ce"/>
        <circle cx="84" cy="76" r="46" fill="url(#g)" opacity="0.16"/>
        <polygon points="84,30 124,104 44,104" fill="none" stroke="url(#g)" stroke-width="3.5" stroke-linejoin="round"/>
        <circle cx="84" cy="30" r="5" fill="#1d4ed8"/>
        <circle cx="124" cy="104" r="5" fill="#0f766e"/>
        <circle cx="44" cy="104" r="5" fill="#171717"/>
        <text x="84" y="142" text-anchor="middle" font-family="IBM Plex Sans" font-size="11" fill="#4a4a4d">Pure Rust Vector</text>
      </svg>
    </div>
  </div>

  <script>
    const cvs = document.getElementById("plot");
    const ctx = cvs.getContext("2d");
    let seed = 1;

    function drawChart() {
      ctx.fillStyle = "#fbfbfa";
      ctx.fillRect(0, 0, cvs.width, cvs.height);

      ctx.strokeStyle = "#e4e4e0";
      ctx.lineWidth = 1;
      for (let y = 28; y < 150; y += 30) {
        ctx.beginPath();
        ctx.moveTo(12, y);
        ctx.lineTo(256, y);
        ctx.stroke();
      }

      const colors = ["#171717", "#1d4ed8", "#0f766e", "#7c3aed", "#0369a1", "#047857"];
      const labels = ["JS", "DOM", "CSS", "Flex", "SVG", "GPU"];
      for (let i = 0; i < 6; i++) {
        seed = (seed * 1103515245 + 12345) & 0x7fffffff;
        const h = 34 + (seed % 96);
        const x = 22 + i * 39;
        const y = 148 - h;
        ctx.fillStyle = colors[i];
        ctx.fillRect(x, y, 24, h);
        ctx.fillStyle = "#4a4a4d";
        ctx.font = "10px monospace";
        ctx.fillText(labels[i], x + 3, 163);
      }
      console.log("Canvas 2D redrawn (seed=" + (seed % 1000) + ")");
    }

    document.getElementById("reroll").addEventListener("click", drawChart);
    drawChart();
  </script>
</body>
</html>`
  }
};

// 预览和编辑器共用一次下载和编译，各自持有独立的文档与帧缓冲。
let enginePromise;
function loadEngine() {
  if (!enginePromise) {
    enginePromise = import("./wasm/verve_wasm.js?v=7").then(async mod => ({
      wasmExports: await mod.default({ module_or_path: new URL("./wasm/verve_wasm_bg.wasm?v=7", import.meta.url) }),
      VerveSandbox: mod.VerveSandbox,
    })).catch(error => {
      enginePromise = null;
      throw error;
    });
  }
  return enginePromise;
}

function createView(canvas, { wasmExports, VerveSandbox }, onReport = () => {}, fixedSize) {
  const ctx = canvas.getContext("2d");
  // CSS 尺寸控制排版和命中。仅物理采样率跟随设备密度和预览框的外层缩放。
  function measure() {
    const box = canvas.getBoundingClientRect();
    if (!box.width || !box.height) return null;
    const width = fixedSize?.width ?? canvas.clientWidth;
    const height = fixedSize?.height ?? canvas.clientHeight;
    const density = window.devicePixelRatio;
    const scale = Math.fround(box.width / Math.max(1, width) * density);
    return { width, height, scale, density };
  }
  let size = measure() ?? fixedSize ?? { width: 540, height: 430 };
  const sandbox = new VerveSandbox(size.width, size.height, size.scale);
  let logicalWidth = sandbox.width();
  let logicalHeight = sandbox.height();
  let rafId = 0;
  let pendingMove = null;
  let moveScheduled = false;

  function applyReport(rawJson) {
    let rep;
    try {
      rep = JSON.parse(rawJson);
    } catch {
      return;
    }
    if (!rep || !rep.ok) return;

    if (rep.dirty) {
      const ptr = sandbox.framebuffer_ptr();
      const len = sandbox.framebuffer_len();
      const { pixel_width: w, pixel_height: h } = rep;
      if (canvas.width !== w || canvas.height !== h) {
        canvas.width = w;
        canvas.height = h;
      }
      const view = new Uint8ClampedArray(wasmExports.memory.buffer, ptr, len);
      const img = new ImageData(view, w, h);
      ctx.putImageData(img, 0, 0);
    }

    if (rep.cursor) {
      canvas.style.cursor = rep.cursor;
    }

    onReport(rep);

    if (rep.wants_frame && !rafId) {
      rafId = requestAnimationFrame(tickLoop);
    }
  }

  function tickLoop(now) {
    rafId = 0;
    applyReport(sandbox.tick(now));
  }

  function render(html) {
    cancelAnimationFrame(rafId);
    rafId = 0;
    pendingMove = null;
    applyReport(sandbox.load_html(html));
  }

  function canvasPoint(e) {
    const rect = canvas.getBoundingClientRect();
    const sx = logicalWidth / Math.max(1, rect.width);
    const sy = logicalHeight / Math.max(1, rect.height);
    return [(e.clientX - rect.left) * sx, (e.clientY - rect.top) * sy];
  }

  canvas.addEventListener("pointermove", function (e) {
    const pt = canvasPoint(e);
    pendingMove = { x: pt[0], y: pt[1], buttons: e.buttons };
    if (!moveScheduled) {
      moveScheduled = true;
      requestAnimationFrame(function () {
        moveScheduled = false;
        if (!pendingMove) return;
        const m = pendingMove;
        pendingMove = null;
        applyReport(sandbox.pointer_move(m.x, m.y, m.buttons));
      });
    }
  });

  canvas.addEventListener("pointerdown", function (e) {
    canvas.focus({ preventScroll: true });
    const pt = canvasPoint(e);
    applyReport(sandbox.pointer_down(pt[0], pt[1], e.button, e.buttons, e.detail || 1));
  });

  canvas.addEventListener("pointerup", function (e) {
    const pt = canvasPoint(e);
    applyReport(sandbox.pointer_up(pt[0], pt[1], e.button, e.buttons, e.detail || 1));
  });

  canvas.addEventListener("pointerleave", function () {
    applyReport(sandbox.pointer_leave());
  });

  canvas.addEventListener("wheel", function (e) {
    if (document.activeElement !== canvas) return;
    e.preventDefault();
    const pt = canvasPoint(e);
    applyReport(sandbox.wheel(pt[0], pt[1], e.deltaX, e.deltaY));
  }, { passive: false });

  canvas.addEventListener("keydown", function (e) {
    if (e.key === "Tab" || e.key === "Escape") return;
    const printable = e.key.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey;
    if (printable) {
      e.preventDefault();
      applyReport(sandbox.insert_text(e.key));
      return;
    }
    if (["Backspace", "Delete", "Enter", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Home", "End"].includes(e.key)) {
      e.preventDefault();
      applyReport(sandbox.key_down(e.key, e.code, e.shiftKey, e.ctrlKey, e.altKey, e.metaKey));
    }
  });

  canvas.addEventListener("keyup", function (e) {
    if (e.key === "Tab" || e.key === "Escape") return;
    applyReport(sandbox.key_up(e.key, e.code, e.shiftKey, e.ctrlKey, e.altKey, e.metaKey));
  });

  let resizeFrame = 0;
  function resize() {
    if (resizeFrame || canvas.hidden) return;
    resizeFrame = requestAnimationFrame(() => {
      resizeFrame = 0;
      const next = measure();
      if (!next) return;
      const unchanged = next.width === size.width && next.height === size.height && next.scale === size.scale;
      size = next;
      if (unchanged) return;
      pendingMove = null;
      applyReport(sandbox.resize(size.width, size.height, size.scale));
      logicalWidth = sandbox.width();
      logicalHeight = sandbox.height();
    });
  }

  // 移到另一台显示器时，画布的 CSS 宽高可能完全不变。
  new ResizeObserver(resize).observe(canvas);
  function watchDensity() {
    const query = matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`);
    query.addEventListener("change", () => {
      watchDensity();
      resize();
    }, { once: true });
  }
  watchDensity();
  // 部分宿主在后台变焦时延迟派发媒体查询事件，重新交互时再核对一次。
  canvas.addEventListener("pointerenter", () => {
    if (size.density !== window.devicePixelRatio) resize();
  });

  return { render, resize };
}

function initPlayground() {
  const editor = document.getElementById("pg-editor");
  const fileEl = document.getElementById("pg-file");
  const presetBtns = document.querySelectorAll("[data-preset]");
  const renderBtn = document.getElementById("pg-render");
  const resetBtn = document.getElementById("pg-reset");
  const loadBtn = document.getElementById("pg-load");
  const overlay = document.getElementById("pg-overlay");
  const statusEl = document.getElementById("pg-status");
  const statsEl = document.getElementById("pg-stats");
  const consoleEl = document.getElementById("pg-console");
  const canvas = document.getElementById("pg-canvas");
  if (!editor || !canvas || !loadBtn) return;
  let currentPreset = "app";
  let view;
  let loading = false;

  function selectPreset(key, autoRender) {
    currentPreset = key;
    const spec = PRESETS[key];
    editor.value = spec.html;
    if (fileEl) fileEl.textContent = spec.file;
    presetBtns.forEach(function (btn) {
      btn.setAttribute("aria-selected", btn.dataset.preset === key ? "true" : "false");
    });
    if (autoRender && view) {
      runRender();
    }
  }

  function updateMetrics(rep) {
    if (statsEl) {
      statsEl.textContent =
        "DOM " + rep.dom_nodes +
        " · layout " + rep.layout_ms.toFixed(1) + " ms" +
        " · raster " + rep.raster_ms.toFixed(1) + " ms";
    }

    if (consoleEl && Array.isArray(rep.console)) {
      if (rep.console.length === 0) {
        consoleEl.textContent = "console: (no output)";
      } else {
        const last = rep.console.slice(-3).map(function (c) {
          return "[" + c.level + "] " + c.text;
        });
        consoleEl.textContent = last.join("  |  ");
      }
    }
  }

  function runRender() {
    view.render(editor.value);
  }

  async function bootEngine() {
    if (view || loading) return;
    loading = true;
    loadBtn.disabled = true;
    loadBtn.setAttribute("aria-busy", "true");
    loadBtn.textContent = "Loading Verve Engine…";
    if (statusEl) statusEl.textContent = "Loading /wasm/verve_wasm_bg.wasm...";

    try {
      const t0 = performance.now();
      view = createView(canvas, await loadEngine(), updateMetrics, {
        width: canvas.width,
        height: canvas.height,
      });
      runRender();
      const bootMs = (performance.now() - t0).toFixed(0);
      if (overlay) overlay.hidden = true;
      if (renderBtn) renderBtn.disabled = false;
      if (statusEl) {
        statusEl.textContent = "Live · " + bootMs + " ms boot · 100% Verve";
      }
    } catch (err) {
      loadBtn.disabled = false;
      loadBtn.textContent = "Retry loading Verve Engine";
      if (statusEl) statusEl.textContent = "Failed to load WASM: " + String(err);
    } finally {
      loading = false;
      loadBtn.removeAttribute("aria-busy");
    }
  }

  presetBtns.forEach(function (btn) {
    btn.addEventListener("click", function () {
      selectPreset(btn.dataset.preset, true);
    });
  });

  loadBtn.addEventListener("click", bootEngine);

  if (renderBtn) {
    renderBtn.addEventListener("click", function () {
      if (!view) {
        bootEngine();
      } else {
        runRender();
      }
    });
  }

  if (resetBtn) {
    resetBtn.addEventListener("click", function () {
      selectPreset(currentPreset, true);
    });
  }

  editor.addEventListener("keydown", function (e) {
    if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
      e.preventDefault();
      if (!view) bootEngine();
      else runRender();
    }
  });

  selectPreset("app", false);
}

initPlayground();
initPreview(loadEngine, (canvas, engine, key) => {
  const view = createView(canvas, engine);
  const reload = () => view.render(PRESETS[key].html);
  reload();
  return { reload, resize: view.resize };
});
