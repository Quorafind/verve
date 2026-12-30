// 每次启动只创建一个上下文。每批绘制写入互不覆盖的视口，读一行同时核验整批更新顺序。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const html = '<!doctype html><canvas width="256" height="4"></canvas>';
const setup = `(() => {
  const canvas = document.querySelector('canvas');
  const gl = canvas.getContext('webgl2', { antialias: false, preserveDrawingBuffer: true });
  if (!gl || gl.isContextLost()) throw Error('WebGL2 unavailable');
  const program = gl.createProgram();
  function shader(kind, source) {
    const sh = gl.createShader(kind);
    gl.shaderSource(sh, '#version 300 es\\n' + source);
    gl.compileShader(sh);
    if (!gl.getShaderParameter(sh, gl.COMPILE_STATUS)) throw Error(gl.getShaderInfoLog(sh));
    gl.attachShader(program, sh);
  }
  shader(gl.VERTEX_SHADER, 'in vec2 pos; out vec2 uv; void main(){ uv=pos*0.5+0.5; gl_Position=vec4(pos,0.0,1.0); }');
  shader(gl.FRAGMENT_SHADER, 'precision highp float; uniform sampler2D tex; in vec2 uv; out vec4 col; void main(){ col=texture(tex,uv); }');
  gl.linkProgram(program);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) throw Error(gl.getProgramInfoLog(program));
  gl.useProgram(program);
  gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1,-1, 1,-1, 1,1, -1,1]), gl.STATIC_DRAW);
  const pos = gl.getAttribLocation(program, 'pos');
  gl.enableVertexAttribArray(pos);
  gl.vertexAttribPointer(pos, 2, gl.FLOAT, false, 0, 0);
  gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, gl.createBuffer());
  gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint16Array([0,1,2, 0,2,3]), gl.STATIC_DRAW);
  gl.uniform1i(gl.getUniformLocation(program, 'tex'), 0);
  const target = gl.TEXTURE_2D;
  function texture() {
    const t = gl.createTexture();
    gl.bindTexture(target, t);
    gl.texParameteri(target, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
    gl.texParameteri(target, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
    return t;
  }
  const spare = texture(), active = texture();
  // Windows 小端。前半段保持全零，忽略视图偏移会立即出现黑色像素。
  function source(width) {
    const size = width * 128 * 4;
    const buf = new ArrayBuffer(size * 2);
    return { words: new Uint32Array(buf, size, size / 4), bytes: new Uint8Array(buf, size, size) };
  }
  const full = source(128), patch = source(64);
  const expected = new Uint32Array(256), pixels = new Uint32Array(256);
  const dst = new Uint8Array(pixels.buffer);
  const color = i => {
    const r = 1 + (i & 127);
    return (0xff000000 | ((255-r) << 16) | ((20+(i >> 7)) << 8) | r) >>> 0;
  };
  let left, right, stage = 0;
  window.webglStep = phase => {
    if (phase !== ['ready','image','subimage','draw'][stage++] ||
        canvas.getContext('webgl2') !== gl || gl.isContextLost()) throw Error('lost phase ' + phase);
    const stats = { image:0, subimage:0, draws:0, reads:0, pixels:0, hash:0 };
    function draw(slot, a, b) {
      if (!slot) gl.clear(gl.COLOR_BUFFER_BIT);
      gl.viewport(slot * 4, 0, 4, 4);
      gl.drawElements(gl.TRIANGLES, 6, gl.UNSIGNED_SHORT, 0);
      ++stats.draws;
      expected[slot*4] = expected[slot*4+1] = a;
      expected[slot*4+2] = expected[slot*4+3] = b;
    }
    function read(width) {
      pixels.fill(0);
      gl.readPixels(0, 1, width, 1, gl.RGBA, gl.UNSIGNED_BYTE, dst);
      ++stats.reads;
      const err = gl.getError();
      if (err !== gl.NO_ERROR || gl.isContextLost()) throw Error('GL error ' + err);
      for (let x=0; x<width; ++x) {
        const value = pixels[x];
        if (value !== expected[x]) {
          throw Error(phase + ' pixel ' + stats.pixels + ': ' + value + ' expected ' + expected[x]);
        }
        stats.hash = (stats.hash * 65599 + value) >>> 0;
        ++stats.pixels;
      }
    }
    function upload(value) {
      full.words.fill(value);
      gl.texImage2D(target, 0, gl.RGBA, 128, 128, 0, gl.RGBA, gl.UNSIGNED_BYTE, full.bytes);
      full.words.fill(0);
      ++stats.image;
    }
    if (phase === 'ready') {
      const src = document.createElement('canvas');
      src.width = src.height = 4;
      const ctx = src.getContext('2d');
      const values = [0x800000ff, 0x8000ff00, 0x80000080, 0x80800000];
      for (let i=0; i<4; ++i) {
        ctx.clearRect(0,0,4,4);
        ctx.fillStyle = ['#ff000080','#00ff0080','#ff000080','#0000ff80'][i];
        ctx.fillRect(0,0,4,4);
        gl.pixelStorei(gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL, i >> 1);
        if (i & 1) {
          gl.texSubImage2D(target, 0, 0, 0, gl.RGBA, gl.UNSIGNED_BYTE, src);
          ++stats.subimage;
        } else {
          gl.texImage2D(target, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, src);
          ++stats.image;
        }
        draw(i, values[i], values[i]);
      }
      gl.pixelStorei(gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL, 0);
      gl.bindTexture(target, spare);
      upload(color(2048));
      draw(4, color(2048), color(2048));
      read(20);
      gl.bindTexture(target, active);
    } else {
      const count = phase === 'draw' ? 2048 : 512;
      for (let i=0; i<count; ++i) {
        if (phase === 'image') {
          left = right = color(i);
          upload(left);
        } else if (phase === 'subimage') {
          const value = color(512+i);
          patch.words.fill(value);
          gl.texSubImage2D(target, 0, (i & 1)*64, 0, 64, 128, gl.RGBA, gl.UNSIGNED_BYTE, patch.bytes);
          patch.words.fill(0);
          ++stats.subimage;
          if (i & 1) right = value; else left = value;
        }
        const other = phase === 'draw' && (i & 8);
        if (phase === 'draw' && !(i & 7)) gl.bindTexture(target, other ? spare : active);
        draw(i & 63, other ? color(2048) : left, other ? color(2048) : right);
        if ((i & 63) === 63) read(256);
      }
    }
    return JSON.stringify(stats);
  };
  return true;
})()`;

const deadline = setTimeout(() => app.exit(9), 41000);
app.whenReady().then(async () => {
  const win = new BrowserWindow({ show: false, width: 640, height: 480,
    webPreferences: { nodeIntegration: false, contextIsolation: true } });
  win.showInactive();
  await win.loadURL('data:text/html;charset=utf-8,' + encodeURIComponent(html));
  await win.webContents.executeJavaScript(setup);
  for (const phase of ['ready','image','subimage','draw']) {
    const start = Date.now();
    const raw = await win.webContents.executeJavaScript("window.webglStep('" + phase + "')");
    console.log('VERVE_WEBGL', phase, Date.now() - start, raw);
    console.log('VERVE_WINDOWS', phase, process.pid, win.webContents.getOSProcessId());
    await sleep(300);
  }
  clearTimeout(deadline);
  app.exit(0);
}).catch(error => { clearTimeout(deadline); console.error(error); app.exit(8); });
