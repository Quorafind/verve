//! End-to-end WebGL 1 and WebGL 2 JavaScript tests: context creation, constants, mode locking,
//! GLSL ES 1.00 & 3.00 pipelines, uniforms, UBOs, VAO, instanced & indexed draws, textures,
//! framebuffers, depth/blend state, `readPixels`, and `<canvas>` export.

#![cfg(feature = "gpu")]
#![allow(
    clippy::unwrap_used,
    reason = "test helpers unwrap fixtures directly; a failure is the test failing"
)]

use crate::common::{Page, on_page};
use verve_dom::Options;

fn page(html: &str) -> Page {
    let mut p = Page::new(Options::default());
    p.document
        .load_html(&mut p.runtime, "https://example.test/", html);
    p
}

#[test]
fn webgl_constants_are_own_enumerable_data_properties_before_context_creation() {
    on_page(|| {
        let mut p = page("<!doctype html>");
        let out = p.eval(
            "const targets = [WebGLRenderingContext, WebGLRenderingContext.prototype,
                              WebGL2RenderingContext, WebGL2RenderingContext.prototype];
             const keys = obj => Object.keys(obj).filter(key => /^[A-Z0-9_]+$/.test(key));
             const names = keys(targets[0]);
             names.length === 362 && names[0] === 'DEPTH_BUFFER_BIT' &&
             names[313] === 'SIGNALED' && names[314] === 'TEXTURE0' &&
             names[345] === 'TEXTURE31' && names[346] === 'COLOR_ATTACHMENT0' &&
             names[361] === 'COLOR_ATTACHMENT15' &&
             targets.every(obj => keys(obj).join() === names.join() &&
               names.every(name => {
                 const d = Object.getOwnPropertyDescriptor(obj, name);
                 return d.enumerable && !d.configurable && !d.writable &&
                        typeof d.value === 'number' && d.value === targets[0][name];
               }));",
        );
        assert_eq!(out, "true");
    });
}

#[test]
fn webgl_context_creation_constants_and_mode_locking() {
    on_page(|| {
        let mut p = page(
            "<!doctype html><body>
               <canvas id='a' width='32' height='16'></canvas>
               <canvas id='b' width='32' height='16'></canvas>
               <canvas id='c' width='32' height='16'></canvas>
             </body>",
        );
        let out = p.eval(
            "const a = document.getElementById('a');
             const gl1 = a.getContext('webgl');
             const gl1Exp = a.getContext('experimental-webgl');
             const gl2OnA = a.getContext('webgl2');
             const c2dOnA = a.getContext('2d');
             const b = document.getElementById('b');
             const gl2 = b.getContext('webgl2', { alpha: false, depth: true, antialias: false });
             const gl1OnB = b.getContext('webgl');
             const gpuOnB = b.getContext('webgpu');
             const c = new OffscreenCanvas(16, 16);
             const ogl = c.getContext('webgl2');
             const prec = gl2.getShaderPrecisionFormat(gl2.FRAGMENT_SHADER, gl2.HIGH_FLOAT);
             const attrs = gl2.getContextAttributes();
             const exts = gl2.getSupportedExtensions();
             [
               gl1 instanceof WebGLRenderingContext,
               gl1 === gl1Exp,
               gl2OnA === null,
               c2dOnA === null,
               gl2 instanceof WebGL2RenderingContext,
               gl1OnB === null,
               gpuOnB === null,
               ogl instanceof WebGL2RenderingContext,
               gl1.canvas === a,
               gl2.drawingBufferWidth === 32 && gl2.drawingBufferHeight === 16,
               gl1.TRIANGLES === WebGLRenderingContext.TRIANGLES && gl1.TRIANGLES === 4,
               gl2.UNIFORM_BUFFER === WebGL2RenderingContext.UNIFORM_BUFFER,
               gl2.getParameter(gl2.MAX_TEXTURE_SIZE) >= 2048,
               typeof gl2.getParameter(gl2.VERSION) === 'string',
               prec.precision > 0 && prec.rangeMax >= 127,
               attrs.alpha === false && attrs.depth === true,
               Array.isArray(exts) && exts.includes('EXT_color_buffer_float'),
               gl2.getExtension('EXT_color_buffer_float') !== null,
               gl2.getError() === gl2.NO_ERROR,
             ].join(',');",
        );
        assert_eq!(
            out,
            "true,true,true,true,true,true,true,true,true,true,true,true,true,true,true,true,true,true,true"
        );
    });
}

#[test]
fn idle_release_preserves_live_webgl_pixels_and_exports() {
    on_page(|| {
        let mut fixture = page(
            "<!doctype html><body><canvas id='attached' width='4' height='4'></canvas></body>",
        );
        let available = fixture.eval(
            "globalThis.canvases = [
               document.getElementById('attached'),
               document.createElement('canvas'),
               new OffscreenCanvas(4, 4),
               new OffscreenCanvas(4, 4)
             ];
             canvases[1].width = 4; canvases[1].height = 4;
             globalThis.contexts = canvases.map(canvas => canvas.getContext('webgl', {preserveDrawingBuffer: true}));
             if (contexts.some(gl => !gl)) { 'unavailable' } else {
               contexts.forEach(gl => { gl.clearColor(1, 0, 0, 1); gl.clear(gl.COLOR_BUFFER_BIT); });
               contexts.some(gl => gl.isContextLost()) ? 'unavailable' : 'available'
             }",
        );
        if available == "unavailable" {
            eprintln!(
                "SKIP idle_release_preserves_live_webgl_pixels_and_exports: GPU backend unavailable"
            );
            return;
        }
        assert_eq!(available, "available");
        assert_eq!(
            fixture.eval(
                "globalThis.pixel = gl => { const rgba = new Uint8Array(4);
                   gl.readPixels(0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, rgba);
                   return Array.from(rgba).join(','); };
                 globalThis.exportPixel = canvas => { const dst = document.createElement('canvas');
                   dst.width = 4; dst.height = 4; const drawing = dst.getContext('2d');
                   drawing.drawImage(canvas, 0, 0);
                   return Array.from(drawing.getImageData(0, 0, 1, 1).data).join(','); };
                 pixel(contexts[1]) + '|' + exportPixel(canvases[2]);"
            ),
            "255,0,0,255|255,0,0,255"
        );
        fixture
            .document
            .release_transient_caches(&mut fixture.runtime);
        assert_eq!(
            fixture.eval("contexts.map(pixel).join('|')"),
            "255,0,0,255|255,0,0,255|255,0,0,255|255,0,0,255"
        );
        assert_eq!(
            fixture.eval("canvases.map(exportPixel).join('|')"),
            "255,0,0,255|255,0,0,255|255,0,0,255|255,0,0,255"
        );
    });
}

#[test]
fn idle_release_preserves_live_webgl_depth_and_stencil() {
    on_page(|| {
        let mut fixture = page("<!doctype html><body></body>");
        let available = fixture.eval(
            "globalThis.depthCanvas = new OffscreenCanvas(4, 4);
             globalThis.stencilCanvas = new OffscreenCanvas(4, 4);
             globalThis.depthGl = depthCanvas.getContext('webgl', {depth: true, stencil: true});
             globalThis.stencilGl = stencilCanvas.getContext('webgl', {depth: true, stencil: true});
             if (!depthGl || !stencilGl) { 'unavailable' } else {
               [depthGl, stencilGl].forEach(gl => {
                 gl.clearColor(0, 0, 1, 1); gl.clearDepth(0); gl.clearStencil(1);
                 gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT | gl.STENCIL_BUFFER_BIT);
               });
               depthGl.isContextLost() || stencilGl.isContextLost() ? 'unavailable' : 'available'
             }",
        );
        if available == "unavailable" {
            eprintln!(
                "SKIP idle_release_preserves_live_webgl_depth_and_stencil: GPU backend unavailable"
            );
            return;
        }
        assert_eq!(available, "available");
        fixture
            .document
            .release_idle_webgl(std::time::Duration::ZERO, std::time::Duration::ZERO);
        assert_eq!(
            fixture.eval(
                "globalThis.drawRed = gl => {
                   const shader = (kind, source) => {
                     const stage = gl.createShader(kind); gl.shaderSource(stage, source);
                     gl.compileShader(stage);
                     if (!gl.getShaderParameter(stage, gl.COMPILE_STATUS)) throw Error('shader');
                     return stage;
                   };
                   const program = gl.createProgram();
                   gl.attachShader(program, shader(gl.VERTEX_SHADER,
                     'attribute vec2 position; void main(){gl_Position=vec4(position,0.0,1.0);}'));
                   gl.attachShader(program, shader(gl.FRAGMENT_SHADER,
                     'precision mediump float; void main(){gl_FragColor=vec4(1.0,0.0,0.0,1.0);}'));
                   gl.linkProgram(program); if (!gl.getProgramParameter(program, gl.LINK_STATUS)) throw Error('link');
                   gl.useProgram(program); const buffer = gl.createBuffer(); gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
                   gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1,-1, 3,-1, -1,3]), gl.STATIC_DRAW);
                   const location = gl.getAttribLocation(program, 'position'); gl.enableVertexAttribArray(location);
                   gl.vertexAttribPointer(location, 2, gl.FLOAT, false, 0, 0); gl.drawArrays(gl.TRIANGLES, 0, 3);
                   const pixel = new Uint8Array(4); gl.readPixels(0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, pixel);
                   return Array.from(pixel).join(',');
                 };
                 depthGl.enable(depthGl.DEPTH_TEST); depthGl.depthFunc(depthGl.LESS);
                 stencilGl.enable(stencilGl.STENCIL_TEST); stencilGl.stencilFunc(stencilGl.EQUAL, 1, 255);
                 drawRed(depthGl) + '|' + drawRed(stencilGl);"
            ),
            "0,0,255,255|255,0,0,255"
        );
    });
}

#[test]
#[allow(clippy::too_many_lines)]
fn webgl1_shader_triangle_uniforms_readpixels_and_export() {
    on_page(|| {
        let mut p = page(
            "<!doctype html><body>
               <canvas id='gl' width='16' height='16'></canvas>
               <canvas id='c2d' width='16' height='16'></canvas>
             </body>",
        );
        let out = p.eval(
            "const canvas = document.getElementById('gl');
             const gl = canvas.getContext('webgl');
             const vsSrc = `
               attribute vec2 aPos;
               uniform mat4 uMat;
               void main() {
                 gl_Position = uMat * vec4(aPos, 0.0, 1.0);
               }
             `;
             const fsSrc = `
               precision mediump float;
               uniform vec4 uColor;
               void main() {
                 gl_FragColor = uColor;
               }
             `;
             function compile(type, src) {
               const s = gl.createShader(type);
               gl.shaderSource(s, src);
               gl.compileShader(s);
               if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) {
                 throw new Error('shader: ' + gl.getShaderInfoLog(s));
               }
               return s;
             }
             const prog = gl.createProgram();
             gl.attachShader(prog, compile(gl.VERTEX_SHADER, vsSrc));
             gl.attachShader(prog, compile(gl.FRAGMENT_SHADER, fsSrc));
             gl.linkProgram(prog);
             if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
               throw new Error('link: ' + gl.getProgramInfoLog(prog));
             }
             gl.useProgram(prog);
             const buf = gl.createBuffer();
             gl.bindBuffer(gl.ARRAY_BUFFER, buf);
             gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
             const loc = gl.getAttribLocation(prog, 'aPos');
             gl.enableVertexAttribArray(loc);
             gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);
             const uMat = gl.getUniformLocation(prog, 'uMat');
             const uColor = gl.getUniformLocation(prog, 'uColor');
             gl.uniformMatrix4fv(uMat, false, new Float32Array([
               1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1
             ]));
             gl.uniform4f(uColor, 0.0, 1.0, 0.5, 1.0);
             gl.viewport(0, 0, 16, 16);
             gl.clearColor(0, 0, 0, 1);
             gl.clear(gl.COLOR_BUFFER_BIT);
             gl.drawArrays(gl.TRIANGLES, 0, 3);
             const px = new Uint8Array(4);
             gl.readPixels(8, 8, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, px);
             const c2d = document.getElementById('c2d').getContext('2d');
             c2d.drawImage(canvas, 0, 0);
             const p2d = Array.from(c2d.getImageData(8, 8, 1, 1).data);
             const url = canvas.toDataURL();
             Array.from(px).join(',') + '|' + p2d.join(',') + '|' + url.startsWith('data:image/png;base64,');",
        );
        let parts: Vec<&str> = out.split('|').collect();
        assert_eq!(parts.len(), 3, "unexpected output: {out}");
        assert_eq!(parts[2], "true");
        let px: Vec<u8> = parts[0].split(',').map(|s| s.parse().unwrap()).collect();
        let p2d: Vec<u8> = parts[1].split(',').map(|s| s.parse().unwrap()).collect();
        assert_eq!(px[0], 0);
        assert_eq!(px[1], 255);
        assert!((127..=128).contains(&px[2]), "px={px:?}");
        assert_eq!(px[3], 255);
        assert_eq!(px, p2d);

        // Verify Document snapshot commits the WebGL CanvasFrame.
        let update = p.document.update();
        assert!(!update.snapshot.canvases.is_empty());
        let frame = update.snapshot.canvases.values().next().unwrap();
        assert_eq!((frame.width, frame.height), (16, 16));
        let center = (8 * 16 + 8) * 4;
        assert_eq!(frame.pixels[center], 0);
        assert_eq!(frame.pixels[center + 1], 255);
        assert!((127..=128).contains(&frame.pixels[center + 2]));
        assert_eq!(frame.pixels[center + 3], 255);
    });
}

#[test]
#[allow(clippy::too_many_lines)]
fn webgl2_vao_indexed_instanced_and_ubo() {
    on_page(|| {
        let mut p =
            page("<!doctype html><body><canvas id='gl' width='16' height='16'></canvas></body>");
        let out = p.eval(
            "const gl = document.getElementById('gl').getContext('webgl2');
             const vs = `#version 300 es
               layout(location = 0) in vec2 aPos;
               layout(location = 1) in vec2 aOffset;
               layout(location = 2) in vec3 aCol;
               out vec3 vCol;
               void main() {
                 vCol = aCol;
                 gl_Position = vec4(aPos + aOffset, 0.0, 1.0);
               }
             `;
             const fs = `#version 300 es
               precision highp float;
               layout(std140) uniform TintBlock {
                 vec4 uScale;
               };
               in vec3 vCol;
               out vec4 fragColor;
               void main() {
                 fragColor = vec4(vCol * uScale.rgb, 1.0);
               }
             `;
             const prog = gl.createProgram();
             for (const [t, s] of [[gl.VERTEX_SHADER, vs], [gl.FRAGMENT_SHADER, fs]]) {
               const sh = gl.createShader(t);
               gl.shaderSource(sh, s);
               gl.compileShader(sh);
               gl.attachShader(prog, sh);
             }
             gl.linkProgram(prog);
             if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
               throw new Error(gl.getProgramInfoLog(prog));
             }
             gl.useProgram(prog);

             // Bind UBO scaling by (1.0, 0.5, 1.0, 1.0).
             const blockIdx = gl.getUniformBlockIndex(prog, 'TintBlock');
             gl.uniformBlockBinding(prog, blockIdx, 0);
             const ubo = gl.createBuffer();
             gl.bindBufferBase(gl.UNIFORM_BUFFER, 0, ubo);
             gl.bufferData(gl.UNIFORM_BUFFER, new Float32Array([1.0, 0.5, 1.0, 1.0]), gl.STATIC_DRAW);

             // VAO with indexed quad (UNSIGNED_BYTE) and two instanced halves (left red, right green).
             const vao = gl.createVertexArray();
             gl.bindVertexArray(vao);
             const quadBuf = gl.createBuffer();
             gl.bindBuffer(gl.ARRAY_BUFFER, quadBuf);
             gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([
               -0.5, -1.0,  0.5, -1.0,  0.5, 1.0,  -0.5, 1.0
             ]), gl.STATIC_DRAW);
             gl.enableVertexAttribArray(0);
             gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);

             const offBuf = gl.createBuffer();
             gl.bindBuffer(gl.ARRAY_BUFFER, offBuf);
             gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-0.5, 0.0,  0.5, 0.0]), gl.STATIC_DRAW);
             gl.enableVertexAttribArray(1);
             gl.vertexAttribPointer(1, 2, gl.FLOAT, false, 0, 0);
             gl.vertexAttribDivisor(1, 1);

             const colBuf = gl.createBuffer();
             gl.bindBuffer(gl.ARRAY_BUFFER, colBuf);
             gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([1, 0, 0,  0, 1, 0]), gl.STATIC_DRAW);
             gl.enableVertexAttribArray(2);
             gl.vertexAttribPointer(2, 3, gl.FLOAT, false, 0, 0);
             gl.vertexAttribDivisor(2, 1);

             const idxBuf = gl.createBuffer();
             gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, idxBuf);
             gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint8Array([0, 1, 2, 0, 2, 3]), gl.STATIC_DRAW);

             gl.viewport(0, 0, 16, 16);
             gl.clearColor(0, 0, 0, 1);
             gl.clear(gl.COLOR_BUFFER_BIT);
             gl.drawElementsInstanced(gl.TRIANGLES, 6, gl.UNSIGNED_BYTE, 0, 2);

             const left = new Uint8Array(4);
             const right = new Uint8Array(4);
             gl.readPixels(4, 8, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, left);
             gl.readPixels(12, 8, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, right);
             Array.from(left).join(',') + '|' + Array.from(right).join(',');",
        );
        let (l, r) = out.split_once('|').unwrap();
        let left: Vec<u8> = l.split(',').map(|s| s.parse().unwrap()).collect();
        let right: Vec<u8> = r.split(',').map(|s| s.parse().unwrap()).collect();
        assert_eq!(left, vec![255, 0, 0, 255]);
        assert_eq!(right[0], 0);
        assert!((127..=128).contains(&right[1]), "right={right:?}");
        assert_eq!(right[2], 0);
        assert_eq!(right[3], 255);
    });
}

#[test]
#[allow(clippy::too_many_lines)]
fn webgl2_texture_canvas_upload_fbo_depth_and_blend() {
    on_page(|| {
        let mut p = page(
            "<!doctype html><body>
               <canvas id='src' width='4' height='4'></canvas>
               <canvas id='gl' width='16' height='16'></canvas>
             </body>",
        );
        let out = p.eval(
            "// Draw top=red, bottom=blue into a 2D source canvas.
             const src = document.getElementById('src');
             const c2d = src.getContext('2d');
             c2d.fillStyle = '#ff0000';
             c2d.fillRect(0, 0, 4, 2);
             c2d.fillStyle = '#0000ff';
             c2d.fillRect(0, 2, 4, 2);

             const gl = document.getElementById('gl').getContext('webgl2');
             // Upload 2D canvas with UNPACK_FLIP_Y_WEBGL so v=0 is bottom (blue) and v=1 is top (red).
             const srcTex = gl.createTexture();
             gl.bindTexture(gl.TEXTURE_2D, srcTex);
             gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
             gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
             gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, 1);
             gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, src);

             // Render into an FBO with depth test + alpha blend, then sample FBO onto default canvas.
             const fboTex = gl.createTexture();
             gl.bindTexture(gl.TEXTURE_2D, fboTex);
             gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 16, 16, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
             gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
             gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);

             const depthRb = gl.createRenderbuffer();
             gl.bindRenderbuffer(gl.RENDERBUFFER, depthRb);
             gl.renderbufferStorage(gl.RENDERBUFFER, gl.DEPTH_COMPONENT16, 16, 16);

             const fbo = gl.createFramebuffer();
             gl.bindFramebuffer(gl.FRAMEBUFFER, fbo);
             gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, fboTex, 0);
             gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.DEPTH_ATTACHMENT, gl.RENDERBUFFER, depthRb);
             if (gl.checkFramebufferStatus(gl.FRAMEBUFFER) !== gl.FRAMEBUFFER_COMPLETE) {
               throw new Error('FBO incomplete');
             }

             const vs = `#version 300 es
               in vec3 aPos;
               out vec2 vUv;
               void main() {
                 vUv = aPos.xy * 0.5 + 0.5;
                 gl_Position = vec4(aPos, 1.0);
               }
             `;
             const fsTex = `#version 300 es
               precision highp float;
               uniform sampler2D uTex;
               uniform float uAlpha;
               in vec2 vUv;
               out vec4 outCol;
               void main() {
                 vec4 t = texture(uTex, vUv);
                 outCol = vec4(t.rgb, uAlpha);
               }
             `;
             function makeProg(vSrc, fSrc) {
               const prog = gl.createProgram();
               for (const [t, s] of [[gl.VERTEX_SHADER, vSrc], [gl.FRAGMENT_SHADER, fSrc]]) {
                 const sh = gl.createShader(t);
                 gl.shaderSource(sh, s);
                 gl.compileShader(sh);
                 gl.attachShader(prog, sh);
               }
               gl.linkProgram(prog);
               if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
                 throw new Error(gl.getProgramInfoLog(prog));
               }
               return prog;
             }
             const prog = makeProg(vs, fsTex);
             gl.useProgram(prog);
             const vb = gl.createBuffer();
             gl.bindBuffer(gl.ARRAY_BUFFER, vb);
             // Near quad at z = -0.5, far quad at z = 0.5.
             gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([
               -1,-1,-0.5,  1,-1,-0.5,  1,1,-0.5,  -1,-1,-0.5,  1,1,-0.5,  -1,1,-0.5,
               -1,-1, 0.5,  1,-1, 0.5,  1,1, 0.5,  -1,-1, 0.5,  1,1, 0.5,  -1,1, 0.5,
             ]), gl.STATIC_DRAW);
             const aPos = gl.getAttribLocation(prog, 'aPos');
             gl.enableVertexAttribArray(aPos);
             gl.vertexAttribPointer(aPos, 3, gl.FLOAT, false, 0, 0);

             // Pass 1: draw into FBO with depth test enabled.
             gl.viewport(0, 0, 16, 16);
             gl.enable(gl.DEPTH_TEST);
             gl.clearColor(0, 1, 0, 1);
             gl.clearDepth(1.0);
             gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
             gl.activeTexture(gl.TEXTURE0);
             gl.bindTexture(gl.TEXTURE_2D, srcTex);
             gl.uniform1i(gl.getUniformLocation(prog, 'uTex'), 0);
             gl.uniform1f(gl.getUniformLocation(prog, 'uAlpha'), 1.0);
             gl.drawArrays(gl.TRIANGLES, 0, 6);

             // Pass 2: sample FBO onto default framebuffer with 50% alpha blending over green.
             gl.bindFramebuffer(gl.FRAMEBUFFER, null);
             gl.disable(gl.DEPTH_TEST);
             gl.clearColor(0, 1, 0, 1);
             gl.clear(gl.COLOR_BUFFER_BIT);
             gl.enable(gl.BLEND);
             gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
             gl.bindTexture(gl.TEXTURE_2D, fboTex);
             gl.uniform1f(gl.getUniformLocation(prog, 'uAlpha'), 0.5);
             gl.drawArrays(gl.TRIANGLES, 0, 6);

             // In WebGL readPixels y=0 is bottom (blue blended with green), y=14 is top (red blended with green).
             const bottom = new Uint8Array(4);
             const top = new Uint8Array(4);
             gl.readPixels(8, 2, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, bottom);
             gl.readPixels(8, 14, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, top);
             Array.from(top).join(',') + '|' + Array.from(bottom).join(',');",
        );
        let (t, b) = out.split_once('|').unwrap();
        let top: Vec<u8> = t.split(',').map(|s| s.parse().unwrap()).collect();
        let bottom: Vec<u8> = b.split(',').map(|s| s.parse().unwrap()).collect();
        // Top: 50% red over green -> ~(128, 128, 0, 255)
        assert!((126..=129).contains(&top[0]), "top={top:?}");
        assert!((126..=129).contains(&top[1]), "top={top:?}");
        assert!(top[2] <= 2, "top={top:?}");
        // Bottom: 50% blue over green -> ~(0, 128, 128, 255)
        assert!(bottom[0] <= 2, "bottom={bottom:?}");
        assert!((126..=129).contains(&bottom[1]), "bottom={bottom:?}");
        assert!((126..=129).contains(&bottom[2]), "bottom={bottom:?}");
    });
}
