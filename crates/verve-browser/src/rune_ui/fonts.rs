//! Rune 的字体句柄只在创建它的引擎内有效。排版与绘制共用一个字体线程，
//! 跨线程仅传输纯数据，命中缓存时无需唤醒字体线程。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;

#[cfg(not(target_vendor = "apple"))]
use rune::text::SystemTextEngine;
use rune::text::{SystemFontFamily, SystemFontStyle};
#[cfg(target_vendor = "apple")]
use verve_browser::mac_text::MacTextEngine as SystemTextEngine;
use verve_layout::{
    FontKey, FontMetrics, FontRequest, GlyphBuf, HeadlessMeasurer, PlacedGlyph, ShapedRun,
    TextMeasurer,
};
use verve_webview::screenshot::glyph::OutlineRaster;
use verve_webview::screenshot::{GlyphMask, GlyphRaster};

#[cfg(any(test, all(unix, not(target_vendor = "apple"))))]
mod fallback;
#[cfg(target_vendor = "apple")]
mod installed;
mod web;

type Job = Box<dyn FnOnce(&mut SystemTextEngine) + Send>;
type RunKey = (FontKey, u32, Arc<str>);
type MaskKey = (FontKey, u16, u32);

// 与布局层的整形缓存预算一致，避免长文本让每个渲染进程额外保留数 MiB。
#[cfg(feature = "renderer-process")]
const RUN_BUDGET: usize = 2 << 20;

pub(super) struct RuneFonts {
    sender: mpsc::Sender<Option<Job>>,
    worker: Option<thread::JoinHandle<()>>,
    cache: Mutex<Cache>,
    outlines: OutlineRaster,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct Style {
    family: String,
    #[cfg(all(unix, not(target_vendor = "apple")))]
    fallbacks: Arc<[String]>,
    weight: u16,
    italic: bool,
}

impl Style {
    fn at(&self, size_px: f32) -> SystemFontStyle<'_> {
        let family = match self.family.as_str() {
            // 布局层在 macOS 上把 system-ui 换成 `.SystemUIFont`。按名称查找它只会得到 Times，
            // 必须走系统界面字体接口。
            "" | "system-ui" | "sans-serif" | "ui-sans-serif" | "-apple-system"
            | "blinkmacsystemfont" | ".systemuifont" => SystemFontFamily::Sans,
            "monospace" | "ui-monospace" => SystemFontFamily::Monospace,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            "serif" | "ui-serif" => SystemFontFamily::Named("serif"),
            #[cfg(not(all(unix, not(target_vendor = "apple"))))]
            "serif" | "ui-serif" => SystemFontFamily::Named("Times New Roman"),
            name => SystemFontFamily::Named(name),
        };
        SystemFontStyle {
            family,
            size_px,
            weight: self.weight,
            italic: self.italic,
        }
    }
}

#[derive(Default)]
struct Cache {
    styles: Vec<Style>,
    keys: HashMap<Style, FontKey>,
    metrics: HashMap<(FontKey, u32), FontMetrics>,
    runs: HashMap<RunKey, Arc<ShapedRun>>,
    #[cfg(feature = "renderer-process")]
    run_bytes: usize,
    masks: HashMap<MaskKey, Option<Arc<GlyphMask>>>,
    mask_bytes: usize,
    web: HashMap<FontKey, Weak<web::Face>>,
    #[cfg(target_vendor = "apple")]
    installed: HashMap<String, bool>,
}

impl Cache {
    #[cfg(not(feature = "renderer-process"))]
    fn remember_run(&mut self, key: RunKey, run: &Arc<ShapedRun>) {
        if self.runs.len() >= 2048 {
            self.runs.clear();
        }
        self.runs.insert(key, run.clone());
    }

    #[cfg(feature = "renderer-process")]
    fn remember_run(&mut self, key: RunKey, run: &Arc<ShapedRun>) {
        let cost = key.2.len() + run.glyphs.byte_size() + 160;
        if cost > RUN_BUDGET {
            return;
        }
        if self.run_bytes + cost > RUN_BUDGET || self.runs.len() >= 2048 {
            self.runs.clear();
            self.run_bytes = 0;
        }
        // 等待整形时同一条目可能已写入，重复请求只计一次。
        if let std::collections::hash_map::Entry::Vacant(entry) = self.runs.entry(key) {
            self.run_bytes += cost;
            entry.insert(run.clone());
        }
    }

    fn style(&self, key: FontKey) -> Style {
        self.styles
            .get(key.0 as usize)
            .cloned()
            .unwrap_or_else(|| Style {
                family: String::new(),
                #[cfg(all(unix, not(target_vendor = "apple")))]
                fallbacks: fallback::families("", std::iter::empty(), [0; 4]),
                weight: 400,
                italic: false,
            })
    }

    fn remember_mask(&mut self, key: MaskKey, mask: Option<Arc<GlyphMask>>) {
        const LIMIT: usize = 16 * 1024 * 1024;
        let bytes = mask.as_ref().map_or(0, |m| m.coverage.len());
        if bytes > LIMIT || self.masks.contains_key(&key) {
            return;
        }
        // 空白字符没有像素，也要限制条目数。
        if self.mask_bytes + bytes > LIMIT || self.masks.len() >= 8192 {
            self.masks.clear();
            self.mask_bytes = 0;
        }
        self.mask_bytes += bytes;
        self.masks.insert(key, mask);
    }
}

impl RuneFonts {
    pub(super) fn new() -> Result<Self, String> {
        let (sender, receiver) = mpsc::channel::<Option<Job>>();
        let (ready, started) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("verve-rune-fonts".into())
            .spawn(move || {
                let Some(mut engine) = SystemTextEngine::new() else {
                    return;
                };
                if ready.send(()).is_err() {
                    return;
                }
                while let Ok(Some(job)) = receiver.recv() {
                    job(&mut engine);
                }
            })
            .map_err(|e| format!("无法启动 Rune 字体线程：{e}"))?;
        started
            .recv()
            .map_err(|_| "Rune 无法初始化系统文字引擎，请检查系统字体服务和平台支持".to_owned())?;
        Ok(Self {
            sender,
            worker: Some(worker),
            cache: Mutex::default(),
            outlines: OutlineRaster::default(),
        })
    }

    fn query<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut SystemTextEngine) -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::sync_channel(1);
        self.sender
            .send(Some(Box::new(move |engine| {
                let _ = tx.send(f(engine));
            })))
            .expect("Rune 字体线程已退出");
        rx.recv().expect("Rune 字体线程在处理请求时意外退出")
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for RuneFonts {
    fn drop(&mut self) {
        let _ = self.sender.send(None);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

// 逻辑字体的键是 styles 下标。实际字形另存引擎的 face 和回退字号比例，
// 避免绘制时缩放破坏 DirectWrite 为不同字族选取的相对大小。
fn glyph_font(face: u32, em_size: f32, size: f32) -> FontKey {
    let ratio = if em_size > 0. && size > 0. {
        em_size / size
    } else {
        1.
    };
    FontKey((u64::from(ratio.to_bits()) << 32) | u64::from(face))
}

fn raster_size(font: FontKey, size: f32) -> f32 {
    size * f32::from_bits((font.0 >> 32) as u32)
}

impl TextMeasurer for RuneFonts {
    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer> {
        Arc::new(web::PageFonts::new(self))
    }

    fn resolve(&self, families: &[String], request: FontRequest) -> FontKey {
        #[cfg_attr(
            target_vendor = "apple",
            expect(unused_mut, reason = "其他平台逐个取用")
        )]
        let mut names = families
            .iter()
            .map(|s| s.trim().trim_matches(['\'', '"']))
            .filter(|s| !s.is_empty() && s.len() <= 256);
        #[cfg(target_vendor = "apple")]
        let first = self.first_installed(names);
        #[cfg(not(target_vendor = "apple"))]
        let first = names.next();
        let family = first.unwrap_or_default().to_ascii_lowercase();
        let style = Style {
            #[cfg(all(unix, not(target_vendor = "apple")))]
            fallbacks: fallback::families(&family, names, request.lang),
            family,
            weight: request.weight.round().clamp(100., 999.) as u16,
            italic: request.slanted(),
        };
        let mut cache = self.cache();
        if let Some(key) = cache.keys.get(&style) {
            return *key;
        }
        // 已交付的键不可复用。超出预算的新请求统一使用常规系统字体。
        if cache.styles.len() >= 2048 {
            return FontKey(2048);
        }
        let key = FontKey(cache.styles.len() as u64);
        cache.styles.push(style.clone());
        cache.keys.insert(style, key);
        key
    }

    fn metrics(&self, font: FontKey, size: f32) -> FontMetrics {
        let key = (font, size.to_bits());
        let style = {
            let cache = self.cache();
            if let Some(metrics) = cache.metrics.get(&key) {
                return *metrics;
            }
            cache.style(font)
        };
        let metrics = self.query(move |engine| {
            let Some(line) = engine.shape_line("xH", style.at(size)) else {
                return HeadlessMeasurer.metrics(font, size);
            };
            let mut height = |i: usize| {
                line.glyphs
                    .get(i)
                    .and_then(|g| engine.rasterize_placement(g, size))
                    .map(|mask| mask.top as f32)
                    .filter(|h| *h > 0.)
            };
            FontMetrics {
                ascent: line.ascent,
                descent: line.descent,
                line_gap: (line.line_height - line.ascent - line.descent).max(0.),
                x_height: height(0).unwrap_or(0.5 * size),
                cap_height: height(1).unwrap_or(0.7 * size),
            }
        });
        let mut cache = self.cache();
        if cache.metrics.len() >= 1024 {
            cache.metrics.clear();
        }
        cache.metrics.insert(key, metrics);
        metrics
    }

    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        let key = (font, size.to_bits(), Arc::<str>::from(text));
        let style = {
            let cache = self.cache();
            if let Some(run) = cache.runs.get(&key) {
                return run.clone();
            }
            cache.style(font)
        };
        let input = key.2.clone();
        let run = self.query(move |engine| {
            let line = engine
                .shape_line(&input, style.at(size))
                .or_else(|| engine.shape_line(&input, SystemFontStyle::new(size)))
                .unwrap_or_default();
            #[cfg(all(unix, not(target_vendor = "apple")))]
            let line = fallback::fill(line, &input, &style.fallbacks, |text, name| {
                engine.shape_line(
                    text,
                    style.at(size).with_family(SystemFontFamily::Named(name)),
                )
            });
            let glyphs: Vec<_> = line
                .glyphs
                .iter()
                .map(|g| PlacedGlyph {
                    id: u32::from(g.glyph_id),
                    font: glyph_font(g.font_id, g.em_size, size),
                    x: g.x,
                    byte: g.cluster,
                    is_emoji: false,
                })
                .collect();
            Arc::new(ShapedRun {
                font,
                size,
                width: line.width,
                glyphs: GlyphBuf::from_placed(&glyphs),
            })
        });
        if text.len() <= 512 && run.glyphs.len() <= 512 {
            self.cache().remember_run(key, &run);
        }
        run
    }
}

impl GlyphRaster for RuneFonts {
    #[cfg(feature = "renderer-process")]
    fn release_cached_glyphs(&self) {
        // 清理 SystemTextEngine 会使旧清单的 face 编号失效。只移走可重建的
        // 两张表，在锁外归还容量，并保留样式、度量及文档字体的弱引用。
        let _released = {
            let mut cache = self.cache();
            cache.run_bytes = 0;
            cache.mask_bytes = 0;
            (
                std::mem::take(&mut cache.runs),
                std::mem::take(&mut cache.masks),
            )
        };
    }

    fn glyph(&self, font: FontKey, glyph: u32, size: f32) -> Option<Arc<GlyphMask>> {
        let glyph = u16::try_from(glyph).ok()?;
        let remote = if web::is_web(font) {
            Some(self.cache().web.get(&font)?.upgrade()?)
        } else {
            None
        };
        let size = if remote.is_some() {
            size
        } else {
            raster_size(font, size)
        };
        let key = (font, glyph, size.to_bits());
        if let Some(hit) = self.cache().masks.get(&key) {
            return hit.clone();
        }
        let mask = if let Some(face) = &remote {
            face.rasterize(glyph, size).map(Arc::new)
        } else {
            self.query(move |engine| {
                let mask = engine.rasterize_alpha_mask(font.0 as u32, glyph, size)?;
                // Rune 使用向上的基线距离，截图坐标向下为正。
                (!mask.pixels.is_empty()).then(|| {
                    Arc::new(GlyphMask {
                        left: mask.left,
                        top: mask.top.saturating_neg(),
                        width: mask.width,
                        height: mask.height,
                        coverage: mask.pixels,
                    })
                })
            })
        };
        self.cache().remember_mask(key, mask.clone());
        mask
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_face_preserves_relative_size_at_zoom() {
        let key = glyph_font(17, 15., 20.);
        assert_eq!(key.0 as u32, 17);
        assert_eq!(raster_size(key, 40.), 30.);
        assert_eq!(raster_size(glyph_font(3, 0., 20.), 40.), 40.);
    }

    #[test]
    fn blank_masks_are_bounded() {
        let mut cache = Cache::default();
        for id in 0..=8192 {
            cache.remember_mask((FontKey(1), id, 0), None);
        }
        assert_eq!(cache.masks.len(), 1);
        assert_eq!(cache.mask_bytes, 0);
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn hidden_renderer_releases_both_tables_but_keeps_font_keys() {
        let fonts = RuneFonts {
            sender: mpsc::channel().0,
            worker: None,
            cache: Mutex::default(),
            outlines: OutlineRaster::default(),
        };
        let font = fonts.resolve(&["serif".into()], FontRequest::default());
        let text = "A".repeat(512);
        let run = HeadlessMeasurer.shape(&text, font, 18.);
        let mask = Arc::new(GlyphMask {
            left: 0,
            top: -1,
            width: 1,
            height: 1,
            coverage: vec![255],
        });
        {
            let mut cache = fonts.cache();
            for size in 1..=1024 {
                cache.remember_run((font, (size as f32).to_bits(), text.as_str().into()), &run);
                assert!(cache.run_bytes <= RUN_BUDGET);
            }
            assert!(!cache.runs.is_empty() && cache.runs.len() < 1024);
            cache.remember_mask((font, 1, 18f32.to_bits()), Some(mask.clone()));
            assert_eq!(cache.mask_bytes, 1);
        }
        fonts.release_cached_glyphs();
        fonts.release_cached_glyphs();
        let cache = fonts.cache();
        assert_eq!((cache.run_bytes, cache.mask_bytes), (0, 0));
        assert_eq!((cache.runs.capacity(), cache.masks.capacity()), (0, 0));
        assert_eq!(cache.style(font).family, "serif");
        assert_eq!(Arc::strong_count(&run), 1);
        assert_eq!(Arc::strong_count(&mask), 1);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn shape_on_page_thread_and_rasterize_on_another() {
        let fonts = Arc::new(RuneFonts::new().expect("DirectWrite"));
        let page = fonts.clone().for_page();
        let run = thread::spawn(move || {
            let font = page.resolve(&[], FontRequest::default());
            assert!(page.metrics(font, 18.).ascent > 0.);
            let run = page.shape("A中B", font, 18.);
            assert!(Arc::ptr_eq(&run, &page.shape("A中B", font, 18.)));
            run
        })
        .join()
        .expect("排版线程");
        for (i, byte) in [0, 1, 4].into_iter().enumerate() {
            let glyph = run.glyphs.get(i).expect("混排字形");
            assert_eq!(glyph.byte, byte);
            let mask = fonts.glyph(glyph.font, glyph.id, 18.).expect("栅格化");
            assert!(mask.top < 0 && mask.coverage.iter().any(|&a| a > 0));
            let large = fonts.glyph(glyph.font, glyph.id, 36.).expect("缩放");
            assert!(large.height > mask.height);
            #[cfg(feature = "renderer-process")]
            {
                fonts.release_cached_glyphs();
                let restored = fonts
                    .glyph(glyph.font, glyph.id, 36.)
                    .expect("复用原字体编号");
                assert_eq!(restored.coverage, large.coverage);
                assert!(!Arc::ptr_eq(&restored, &large));
            }
        }
    }
}
