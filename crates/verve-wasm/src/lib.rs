//! WebAssembly sandbox embedding the real pure-Rust Verve browser engine:
//! Bushtit JS engine (Immix GC) + `verve` + `verve-dom` + `verve-layout` + `verve-page` +
//! `verve-webview` (`tiny-skia` software painter) + bundled OFL fonts (`rustybuzz` + `skrifa`).

mod fonts;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use verve::{Level, Runtime};
use verve_dom::canvas::unpremultiply;
use verve_dom::{Document, Key, Modifiers, Options, Pointer};
use verve_layout::{Cursor, DisplayList, ImageFrames, ImageKey, ImageTable, canvas_key};
use verve_page::{
    PageInput, PageLayout, PointerKind, VideoFrameTable, dispatch_person_input, split_scrolls,
};
use verve_webview::screenshot;
use wasm_bindgen::prelude::*;
use web_time::Instant;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn console_error(msg: &str);
}

fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            console_error(&format!("[verve-wasm panic] {info}"));
        }));
    });
}

use crate::fonts::WasmFontSystem;

const MAX_CONSOLE_LINES: usize = 40;
const WHITE: [f32; 4] = [1., 1., 1., 1.];

#[derive(Serialize)]
struct ConsoleEntry {
    level: &'static str,
    text: String,
}

#[derive(Serialize)]
struct FrameReport {
    ok: bool,
    dirty: bool,
    dom_nodes: usize,
    layout_ms: f64,
    raster_ms: f64,
    total_ms: f64,
    cursor: &'static str,
    wants_frame: bool,
    width: u32,
    height: u32,
    console: Vec<ConsoleEntry>,
}

/// Live pure-Rust Verve browser engine instance running inside WebAssembly.
#[wasm_bindgen]
pub struct VerveSandbox {
    fonts: Arc<WasmFontSystem>,
    runtime: Runtime,
    document: Document,
    layout: PageLayout,
    console: Rc<RefCell<Vec<ConsoleEntry>>>,
    width: u32,
    height: u32,
    last_list: Option<Arc<DisplayList>>,
    framebuffer: Vec<u8>,
}

#[wasm_bindgen]
impl VerveSandbox {
    /// Creates a new sandboxed Verve browser instance at CSS pixel dimensions `(width, height)`.
    #[wasm_bindgen(constructor)]
    pub fn new(width: u32, height: u32) -> Result<VerveSandbox, JsValue> {
        install_panic_hook();
        let width = width.clamp(160, 1920);
        let height = height.clamp(120, 1440);
        let fonts = Arc::new(WasmFontSystem::new());
        let console = Rc::new(RefCell::new(Vec::new()));
        let (runtime, document, layout) =
            create_session(Arc::clone(&fonts), Rc::clone(&console), width, height)
                .map_err(|e| JsValue::from_str(&e))?;
        let framebuffer = vec![255u8; (width as usize) * (height as usize) * 4];
        Ok(Self {
            fonts,
            runtime,
            document,
            layout,
            console,
            width,
            height,
            last_list: None,
            framebuffer,
        })
    }

    /// Loads a fresh HTML document (with inline `<style>`, `<script>`, `<svg>`, and `<canvas>`),
    /// executes scripts, computes layout, and rasterizes the first frame into the RGBA buffer.
    pub fn load_html(&mut self, html: &str) -> String {
        let t_total = Instant::now();
        self.console.borrow_mut().clear();
        if let Ok((runtime, document, layout)) = create_session(
            Arc::clone(&self.fonts),
            Rc::clone(&self.console),
            self.width,
            self.height,
        ) {
            self.runtime = runtime;
            self.document = document;
            self.layout = layout;
            self.last_list = None;
        }
        self.document
            .load_html(&mut self.runtime, "https://sandbox.verve.rs/", html);
        self.drain_after_action();
        self.render_frame(true, t_total, "default")
    }

    /// Resizes the logical CSS viewport and re-renders the current document.
    pub fn resize(&mut self, width: u32, height: u32) -> String {
        let t_total = Instant::now();
        let width = width.clamp(160, 1920);
        let height = height.clamp(120, 1440);
        if width == self.width && height == self.height {
            return self.report_only(
                false,
                0.,
                0.,
                t_total.elapsed().as_secs_f64() * 1000.,
                "default",
            );
        }
        self.width = width;
        self.height = height;
        self.document
            .set_viewport(&mut self.runtime, width as f32, height as f32);
        self.drain_after_action();
        self.render_frame(true, t_total, "default")
    }

    /// Dispatches a pointer move event and returns cursor + dirty state.
    pub fn pointer_move(&mut self, x: f32, y: f32, buttons: u16) -> String {
        let t_total = Instant::now();
        let pointer = Pointer {
            x,
            y,
            button: 0,
            count: 0,
            modifiers: Modifiers::default(),
            buttons,
        };
        dispatch_person_input(
            &mut self.runtime,
            &self.document,
            PageInput::Pointer {
                kind: PointerKind::Move,
                pointer,
                target: None,
            },
        );
        self.drain_after_action();
        let cursor = self.cursor_at(x, y);
        self.render_frame(false, t_total, cursor)
    }

    /// Dispatches a pointer down event (click start, focus, button press).
    pub fn pointer_down(
        &mut self,
        x: f32,
        y: f32,
        button: i16,
        buttons: u16,
        count: u32,
    ) -> String {
        let t_total = Instant::now();
        let pointer = Pointer {
            x,
            y,
            button,
            count,
            modifiers: Modifiers::default(),
            buttons,
        };
        dispatch_person_input(
            &mut self.runtime,
            &self.document,
            PageInput::Pointer {
                kind: PointerKind::Down,
                pointer,
                target: None,
            },
        );
        self.drain_after_action();
        let cursor = self.cursor_at(x, y);
        self.render_frame(false, t_total, cursor)
    }

    /// Dispatches a pointer up event (triggers `mouseup` and `click`).
    pub fn pointer_up(&mut self, x: f32, y: f32, button: i16, buttons: u16, count: u32) -> String {
        let t_total = Instant::now();
        let pointer = Pointer {
            x,
            y,
            button,
            count,
            modifiers: Modifiers::default(),
            buttons,
        };
        dispatch_person_input(
            &mut self.runtime,
            &self.document,
            PageInput::Pointer {
                kind: PointerKind::Up,
                pointer,
                target: None,
            },
        );
        self.drain_after_action();
        let cursor = self.cursor_at(x, y);
        self.render_frame(false, t_total, cursor)
    }

    /// Clears pointer hover state when the mouse leaves the canvas.
    pub fn pointer_leave(&mut self) -> String {
        let t_total = Instant::now();
        dispatch_person_input(
            &mut self.runtime,
            &self.document,
            PageInput::Pointer {
                kind: PointerKind::Leave,
                pointer: Pointer::default(),
                target: None,
            },
        );
        self.drain_after_action();
        self.render_frame(false, t_total, "default")
    }

    /// Scrolls the document or nearest scrollable container under `(x, y)` by `(dx, dy)` CSS px.
    pub fn wheel(&mut self, x: f32, y: f32, dx: f32, dy: f32) -> String {
        let t_total = Instant::now();
        self.layout
            .wheel(&mut self.runtime, &self.document, [x, y], [dx, dy]);
        self.drain_after_action();
        let cursor = self.cursor_at(x, y);
        self.render_frame(false, t_total, cursor)
    }

    /// Dispatches a `keydown` event to the focused element (e.g. `<input>`, `<textarea>`, `document`).
    #[allow(clippy::too_many_arguments)]
    pub fn key_down(
        &mut self,
        key: &str,
        code: &str,
        shift: bool,
        ctrl: bool,
        alt: bool,
        meta: bool,
    ) -> String {
        let t_total = Instant::now();
        let key_ev = Key {
            key: key.to_owned(),
            code: code.to_owned(),
            modifiers: Modifiers {
                ctrl,
                shift,
                alt,
                meta,
            },
            repeat: false,
        };
        dispatch_person_input(
            &mut self.runtime,
            &self.document,
            PageInput::Key {
                down: true,
                key: key_ev,
            },
        );
        self.drain_after_action();
        self.render_frame(false, t_total, "default")
    }

    /// Dispatches a `keyup` event.
    #[allow(clippy::too_many_arguments)]
    pub fn key_up(
        &mut self,
        key: &str,
        code: &str,
        shift: bool,
        ctrl: bool,
        alt: bool,
        meta: bool,
    ) -> String {
        let t_total = Instant::now();
        let key_ev = Key {
            key: key.to_owned(),
            code: code.to_owned(),
            modifiers: Modifiers {
                ctrl,
                shift,
                alt,
                meta,
            },
            repeat: false,
        };
        dispatch_person_input(
            &mut self.runtime,
            &self.document,
            PageInput::Key {
                down: false,
                key: key_ev,
            },
        );
        self.drain_after_action();
        self.render_frame(false, t_total, "default")
    }

    /// Inserts committed text into the focused input/editable element.
    pub fn insert_text(&mut self, text: &str) -> String {
        let t_total = Instant::now();
        dispatch_person_input(
            &mut self.runtime,
            &self.document,
            PageInput::Text(text.to_owned()),
        );
        self.drain_after_action();
        self.render_frame(false, t_total, "default")
    }

    /// Advances timers, `requestAnimationFrame` callbacks, and CSS animations/transitions.
    pub fn tick(&mut self, now_ms: f64) -> String {
        let t_total = Instant::now();
        self.runtime.run_due();
        let _ = self.document.frame(&mut self.runtime, now_ms);
        self.drain_after_action();
        self.render_frame(false, t_total, "default")
    }

    /// Pointer to the straight-alpha RGBA8 framebuffer inside WASM linear memory.
    pub fn framebuffer_ptr(&self) -> *const u8 {
        self.framebuffer.as_ptr()
    }

    /// Byte length (`width * height * 4`) of the RGBA8 framebuffer.
    pub fn framebuffer_len(&self) -> usize {
        self.framebuffer.len()
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn wants_frame(&self) -> bool {
        self.document.wants_frame() || self.runtime.next_due().is_some()
    }
}

impl VerveSandbox {
    fn drain_after_action(&mut self) {
        self.runtime.run_due();
        let (scrolls, _) = split_scrolls(self.document.take_requests());
        if !scrolls.is_empty() {
            self.layout
                .reveal(&mut self.runtime, &self.document, scrolls);
        }
        self.layout.follow_focus(&mut self.runtime, &self.document);
        self.layout.follow_caret(&mut self.runtime, &self.document);
        self.layout
            .show_selection(&mut self.runtime, &self.document);
    }

    fn render_frame(&mut self, force: bool, t_total: Instant, cursor: &'static str) -> String {
        let t_layout = Instant::now();
        self.document.ensure_layout();
        let (list, changed) = self.layout.list();
        let layout_ms = t_layout.elapsed().as_secs_f64() * 1000.;
        let needs_paint = force || changed || self.last_list.is_none();
        self.last_list = Some(Arc::clone(&list));

        let mut raster_ms = 0.;
        if needs_paint {
            let t_raster = Instant::now();
            let images = build_image_table(&self.document);
            let videos = VideoFrameTable::default();
            if let Some(pixmap) = screenshot::render_with_text(
                &list,
                &images,
                &videos,
                (self.width, self.height),
                Some(WHITE),
                &|_| None,
                self.fonts.as_ref(),
            ) {
                let mut pixels = pixmap.take();
                unpremultiply(&mut pixels);
                self.framebuffer = pixels;
            }
            raster_ms = t_raster.elapsed().as_secs_f64() * 1000.;
        }

        let total_ms = t_total.elapsed().as_secs_f64() * 1000.;
        self.report_only(needs_paint, layout_ms, raster_ms, total_ms, cursor)
    }

    fn report_only(
        &self,
        dirty: bool,
        layout_ms: f64,
        raster_ms: f64,
        total_ms: f64,
        cursor: &'static str,
    ) -> String {
        let dom_nodes = self.document.dom().len();
        let console_vec = self.console.borrow();
        let entries: Vec<ConsoleEntry> = console_vec
            .iter()
            .map(|e| ConsoleEntry {
                level: e.level,
                text: e.text.clone(),
            })
            .collect();
        let report = FrameReport {
            ok: true,
            dirty,
            dom_nodes,
            layout_ms: (layout_ms * 100.).round() / 100.,
            raster_ms: (raster_ms * 100.).round() / 100.,
            total_ms: (total_ms * 100.).round() / 100.,
            cursor,
            wants_frame: self.wants_frame(),
            width: self.width,
            height: self.height,
            console: entries,
        };
        serde_json::to_string(&report).unwrap_or_else(|_| "{\"ok\":false}".to_owned())
    }

    fn cursor_at(&self, x: f32, y: f32) -> &'static str {
        let Some(list) = &self.last_list else {
            return "default";
        };
        let hitboxes = list.resolved_hitboxes(&|_| None);
        for hit in hitboxes.iter().rev() {
            let b = hit.bounds;
            if x >= b.x && x <= b.x + b.width && y >= b.y && y <= b.y + b.height {
                return cursor_css_name(hit.cursor);
            }
        }
        "default"
    }
}

fn create_session(
    fonts: Arc<WasmFontSystem>,
    console: Rc<RefCell<Vec<ConsoleEntry>>>,
    width: u32,
    height: u32,
) -> Result<(Runtime, Document, PageLayout), String> {
    let mut runtime = Runtime::new();
    let sink_buf = Rc::clone(&console);
    runtime.set_console_sink(Some(Box::new(move |level, text, _| {
        let mut guard = sink_buf.borrow_mut();
        if guard.len() >= MAX_CONSOLE_LINES {
            guard.remove(0);
        }
        let lvl = match level {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Log => "log",
        };
        guard.push(ConsoleEntry {
            level: lvl,
            text: text.to_owned(),
        });
    })));
    let document = verve_dom::install(
        &mut runtime,
        Options {
            viewport: (width as f32, height as f32),
            ..Options::default()
        },
    )
    .map_err(|e| format!("verve_dom::install failed: {e}"))?;
    let layout = PageLayout::install(&document, fonts);
    Ok((runtime, document, layout))
}

fn build_image_table(document: &Document) -> ImageTable {
    let snap = document.snapshot();
    if snap.canvases.is_empty() {
        return ImageTable::default();
    }
    let mut pictures: HashMap<ImageKey, Arc<ImageFrames>> = HashMap::new();
    for (&node, frame) in &snap.canvases {
        let key = canvas_key(node, frame.generation);
        let bgra = premul_rgba_to_straight_bgra(&frame.pixels);
        pictures.insert(
            key,
            Arc::new(ImageFrames {
                width: frame.width,
                height: frame.height,
                frames: vec![(Arc::from(bgra), Duration::ZERO)],
                loops: 1,
            }),
        );
    }
    ImageTable::new(pictures)
}

fn premul_rgba_to_straight_bgra(src: &[u8]) -> Vec<u8> {
    let mut out = src.to_vec();
    unpremultiply(&mut out);
    for px in out.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    out
}

fn cursor_css_name(cursor: Cursor) -> &'static str {
    match cursor {
        Cursor::Pointer => "pointer",
        Cursor::Text => "text",
        Cursor::Grab => "grab",
        Cursor::Grabbing => "grabbing",
        Cursor::Move => "move",
        Cursor::NotAllowed => "not-allowed",
        Cursor::Crosshair => "crosshair",
        Cursor::ColResize => "col-resize",
        Cursor::RowResize => "row-resize",
        Cursor::EwResize => "ew-resize",
        Cursor::NsResize => "ns-resize",
        Cursor::Wait => "wait",
        Cursor::Progress => "progress",
        Cursor::Help => "help",
        Cursor::ZoomIn => "zoom-in",
        Cursor::ZoomOut => "zoom-out",
        _ => "default",
    }
}
