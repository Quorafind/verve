//! 网页字体只由当前文档解析，绝不注册进 Rune 的界面字体或系统字体集合。

use super::{
    Arc, FontKey, FontMetrics, FontRequest, GlyphBuf, GlyphMask, GlyphRaster, HashMap, Mutex,
    PlacedGlyph, RuneFonts, ShapedRun, TextMeasurer, Weak,
};
use rustybuzz::ttf_parser::Tag;
use skrifa::{
    FontRef, MetadataProvider,
    instance::{Location, NormalizedCoord, Size},
};
use std::sync::atomic::{AtomicU64, Ordering};
use verve_layout::{DisplayList, FaceDescriptors, PaintItem, fonts};

#[path = "outline.rs"]
mod outline;

// 系统字形键的高 32 位是正的字号比例。网页字体和逻辑候选列表使用独立编号，
// 避免文档切换或同名替换时旧清单误用新字库。
const WEB: u64 = 1 << 63;
const MAX_FACES: usize = 128;
const MAX_BYTES: usize = 64 << 20;
const MAX_WEIGHTS: usize = 64;
const WEIGHT: Tag = Tag::from_bytes(b"wght");

pub(super) fn is_web(key: FontKey) -> bool {
    key.0 & WEB != 0
}

fn next_key() -> FontKey {
    static NEXT: AtomicU64 = AtomicU64::new(WEB);
    FontKey(NEXT.fetch_add(1, Ordering::Relaxed))
}

// 同一规则的不同字重共享字库和 unicode-range，不能共享字形编号对应的掩码。
struct Source {
    bytes: Arc<[u8]>,
    descriptor: Arc<FaceDescriptors>,
    axis: Option<[f32; 2]>,
    instances: HashMap<Option<u32>, Arc<Face>>,
}

impl Source {
    fn instance(&mut self, root: &Arc<RuneFonts>, requested: f32) -> Option<Arc<Face>> {
        let weight = self.axis.map(|[min, max]| {
            let [light, heavy] = self.descriptor.weight;
            requested.max(light).min(heavy).max(min).min(max)
        });
        let key = weight.map(f32::to_bits);
        if let Some(face) = self.instances.get(&key) {
            return Some(face.clone());
        }
        // 已发布的帧仍可能依赖旧字重。超出预算时尝试下一个候选，不复用旧编号。
        if self.instances.len() >= MAX_WEIGHTS {
            return None;
        }
        let mut location = Location::default();
        if let Some(weight) = weight {
            let mut parsed = rustybuzz::Face::from_slice(&self.bytes, 0)?;
            parsed.set_variation(WEIGHT, weight)?;
            // 两端均采用 F2Dot14。直接传递实际坐标，避免重复归一化与 avar 映射。
            let coords = parsed.variation_coordinates();
            location = Location::new(coords.len());
            for (out, coord) in location.coords_mut().iter_mut().zip(coords) {
                *out = NormalizedCoord::from_bits(coord.get());
            }
        }
        let face = Arc::new(Face {
            root: Arc::downgrade(root),
            key: next_key(),
            bytes: self.bytes.clone(),
            descriptor: self.descriptor.clone(),
            weight,
            location,
        });
        root.cache().web.insert(face.key, Arc::downgrade(&face));
        self.instances.insert(key, face.clone());
        Some(face)
    }
}

pub(super) struct Face {
    root: Weak<RuneFonts>,
    key: FontKey,
    bytes: Arc<[u8]>,
    descriptor: Arc<FaceDescriptors>,
    weight: Option<f32>,
    location: Location,
}

impl Drop for Face {
    fn drop(&mut self) {
        let Some(root) = self.root.upgrade() else {
            return;
        };
        let mut cache = root.cache();
        cache.web.remove(&self.key);
        let mut freed = 0;
        cache.masks.retain(|(key, _, _), mask| {
            if *key != self.key {
                return true;
            }
            freed += mask.as_ref().map_or(0, |m| m.coverage.len());
            false
        });
        cache.mask_bytes -= freed;
    }
}

struct SnapshotGlyphs {
    root: Arc<RuneFonts>,
    _faces: Vec<Arc<Face>>,
}

impl GlyphRaster for SnapshotGlyphs {
    fn glyph(&self, font: FontKey, glyph: u32, size: f32) -> Option<Arc<GlyphMask>> {
        self.root.glyph(font, glyph, size)
    }
}

impl RuneFonts {
    // 快照异步写入，可晚于发起保存的文档释放。只延长本帧引用的字库的生命期。
    pub(crate) fn snapshot(
        self: &Arc<Self>,
        list: &DisplayList,
    ) -> impl GlyphRaster + Send + 'static + use<> {
        let mut keys = std::collections::HashSet::new();
        for item in list.items.iter() {
            if let PaintItem::Glyphs { glyphs, .. } = item {
                keys.extend(glyphs.iter().map(|g| g.font).filter(|&key| is_web(key)));
            }
        }
        let cache = self.cache();
        let faces = keys
            .into_iter()
            .filter_map(|k| cache.web.get(&k)?.upgrade())
            .collect();
        SnapshotGlyphs {
            root: self.clone(),
            _faces: faces,
        }
    }
}

#[derive(Default)]
struct Document {
    families: HashMap<String, Vec<Source>>,
    bytes: usize,
    stacks: HashMap<FontKey, Arc<Stack>>,
    keys: HashMap<(Vec<FontKey>, FontKey), FontKey>,
}

struct Stack {
    faces: Vec<Arc<Face>>,
    fallback: FontKey,
}

pub(super) struct PageFonts {
    root: Arc<RuneFonts>,
    doc: Mutex<Document>,
}

impl PageFonts {
    pub(super) fn new(root: Arc<RuneFonts>) -> Self {
        Self {
            root,
            doc: Mutex::default(),
        }
    }

    fn doc(&self) -> std::sync::MutexGuard<'_, Document> {
        self.doc.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl TextMeasurer for PageFonts {
    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer> {
        self.root.clone().for_page()
    }

    fn add_face(&self, family: &str, descriptor: &FaceDescriptors, bytes: Arc<[u8]>) -> bool {
        // DOM 已解包 WOFF/WOFF2。验证排版和轮廓两个读取器后才能替换原字库。
        if family.len() > 1024
            || bytes.len() > MAX_BYTES
            || descriptor.unicode_range.len() > 4096
            || FontRef::from_index(&bytes, 0).is_err()
        {
            return false;
        }
        let Some(parsed) = rustybuzz::Face::from_slice(&bytes, 0) else {
            return false;
        };
        let axis = parsed
            .variation_axes()
            .into_iter()
            .find(|a| a.tag == WEIGHT)
            .map(|a| [a.min_value, a.max_value]);
        let name = family.to_lowercase();
        let mut doc = self.doc();
        let prior = doc
            .families
            .get(&name)
            .and_then(|v| v.iter().find(|f| f.descriptor.as_ref() == descriptor));
        let total = doc.bytes - prior.map_or(0, |f| f.bytes.len()) + bytes.len();
        if total > MAX_BYTES
            || (prior.is_none() && doc.families.values().map(Vec::len).sum::<usize>() >= MAX_FACES)
        {
            return false;
        }
        // DOM 会按层叠顺序再次提交已加载的字库。相同数据保留原字形键和掩码，
        // 但仍将它移至末尾，确保 unicode-range 重叠时最后声明的优先。
        doc.bytes = total;
        let faces = doc.families.entry(name).or_default();
        let face = faces
            .iter()
            .position(|f| f.descriptor.as_ref() == descriptor)
            .map(|index| faces.remove(index))
            .filter(|old| Arc::ptr_eq(&old.bytes, &bytes))
            .unwrap_or_else(|| Source {
                bytes,
                descriptor: Arc::new(descriptor.clone()),
                axis,
                instances: HashMap::new(),
            });
        faces.push(face);
        doc.keys.clear();
        doc.stacks.clear();
        true
    }

    fn resolve(&self, families: &[String], request: FontRequest) -> FontKey {
        let mut doc = self.doc();
        if doc.families.is_empty() {
            return self.root.resolve(families, request);
        }
        let mut faces = Vec::new();
        let mut system = Vec::new();
        for family in families {
            if let Some(known) = doc.families.get_mut(&family.to_lowercase()) {
                let descriptors: Vec<_> = known.iter().map(|f| f.descriptor.as_ref()).collect();
                for i in fonts::matching(&descriptors, &request) {
                    if let Some(face) = known[i].instance(&self.root, request.weight) {
                        faces.push(face);
                    }
                }
            } else if system.is_empty()
                || (cfg!(all(unix, not(target_vendor = "apple"))) && system.len() < 16)
            {
                system.push(family.clone());
            }
        }
        let fallback = self.root.resolve(&system, request);
        if faces.is_empty() {
            return fallback;
        }
        let signature = (faces.iter().map(|face| face.key).collect(), fallback);
        if let Some(&key) = doc.keys.get(&signature) {
            return key;
        }
        if doc.stacks.len() >= 1024 {
            return fallback;
        }
        let key = next_key();
        doc.keys.insert(signature, key);
        doc.stacks.insert(key, Arc::new(Stack { faces, fallback }));
        key
    }

    fn metrics(&self, font: FontKey, size: f32) -> FontMetrics {
        if is_web(font)
            && let Some(stack) = self.doc().stacks.get(&font)
            && let Ok(face) = FontRef::from_index(&stack.faces[0].bytes, 0)
        {
            let m = face.metrics(Size::new(size), &stack.faces[0].location);
            return FontMetrics {
                ascent: m.ascent,
                descent: m.descent.abs(),
                line_gap: m.leading.max(0.),
                x_height: m.x_height.unwrap_or(size * 0.5),
                cap_height: m.cap_height.unwrap_or(size * 0.7),
            };
        }
        self.root.metrics(font, size)
    }

    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        if !is_web(font) {
            return self.root.shape(text, font, size);
        }
        let Some(stack) = self.doc().stacks.get(&font).cloned() else {
            return self
                .root
                .shape(text, self.root.resolve(&[], FontRequest::default()), size);
        };
        let faces: Vec<_> = stack
            .faces
            .iter()
            .filter_map(|face| {
                let mut parsed = rustybuzz::Face::from_slice(&face.bytes, 0)?;
                if let Some(weight) = face.weight {
                    parsed.set_variation(WEIGHT, weight)?;
                }
                Some((face, parsed))
            })
            .collect();
        let mut output = Vec::new();
        let mut width = 0.;
        // 连续覆盖区间整体塑形，保留连字和字距，缺字区间沿用系统后端。
        let mut chars = text
            .char_indices()
            .map(|(byte, c)| {
                let index = faces.iter().position(|(face, parsed)| {
                    face.descriptor.covers(c) && parsed.glyph_index(c).is_some()
                });
                (byte, index)
            })
            .peekable();
        while let Some((start, index)) = chars.next() {
            while chars.next_if(|&(_, i)| i == index).is_some() {}
            let end = chars.peek().map_or(text.len(), |&(byte, _)| byte);
            let part = &text[start..end];
            if let Some(i) = index {
                let (face, parsed) = &faces[i];
                let mut buffer = rustybuzz::UnicodeBuffer::new();
                buffer.push_str(part);
                buffer.guess_segment_properties();
                let run = rustybuzz::shape(parsed, &[], buffer);
                let scale = size / parsed.units_per_em().max(1) as f32;
                for (info, pos) in run.glyph_infos().iter().zip(run.glyph_positions()) {
                    output.push(PlacedGlyph {
                        font: face.key,
                        id: info.glyph_id,
                        x: width + pos.x_offset as f32 * scale,
                        byte: start as u32 + info.cluster,
                        is_emoji: false,
                    });
                    width += pos.x_advance as f32 * scale;
                }
            } else {
                let run = self.root.shape(part, stack.fallback, size);
                output.extend(run.glyphs.iter().map(|g| PlacedGlyph {
                    x: width + g.x,
                    byte: start as u32 + g.byte,
                    ..g
                }));
                width += run.width;
            }
        }
        Arc::new(ShapedRun {
            font,
            size,
            width,
            glyphs: GlyphBuf::from_placed(&output),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_layout::Glyphs;

    const MONO: &[u8] = include_bytes!("../../../../verve-wasm/fonts/ibm-plex-mono-400.woff2");
    const SANS: &[u8] = include_bytes!("../../../../verve-wasm/fonts/ibm-plex-sans-400.woff2");

    fn unpack(bytes: &[u8]) -> Arc<[u8]> {
        verve_dom::woff::unpack(Arc::from(bytes)).expect("WOFF2 fixture")
    }

    #[test]
    fn weight_instances_use_css_and_font_bounds_and_distinct_glyph_keys() {
        // 复用静态样本，只添加一条 wght 轴以验证实例选择与归一化，无需外部字体。
        let mono = unpack(MONO);
        let (flavor, tables) = verve_dom::woff::sfnt_tables(&mono).expect("sfnt");
        let mut tables: Vec<_> = tables
            .into_iter()
            .map(|(tag, data)| (tag, data.to_vec()))
            .collect();
        let mut fvar: Vec<_> = [1u16, 0, 16, 2, 1, 20, 0, 8]
            .into_iter()
            .flat_map(u16::to_be_bytes)
            .collect();
        fvar.extend(b"wght");
        fvar.extend(
            [200u16, 0, 400, 0, 800, 0, 0, 256]
                .into_iter()
                .flat_map(u16::to_be_bytes),
        );
        tables.push((*b"fvar", fvar));
        let data = verve_dom::woff::write_sfnt(flavor, tables).expect("variable fixture");
        let root = Arc::new(RuneFonts::new().expect("system text"));
        let page = root.clone().for_page();
        let descriptor = FaceDescriptors {
            weight: [300., 900.],
            ..Default::default()
        };
        assert!(page.add_face("variable", &descriptor, data.into()));
        let instance = |weight| {
            let key = page.resolve(&["variable".into()], FontRequest::weight(weight));
            let run = page.shape("A", key, 20.);
            let glyph = run.glyphs.get(0).expect("A");
            let face = root.cache().web[&glyph.font].upgrade().expect("web face");
            (glyph.font, face.location.coords()[0].to_bits())
        };
        assert_eq!(instance(100.), instance(300.));
        assert_eq!(instance(300.).1, -8192);
        assert_eq!(instance(400.).1, 0);
        assert_eq!(instance(600.).1, 8192);
        assert_ne!(instance(400.).0, instance(600.).0);
        assert_eq!(instance(800.), instance(1000.));
        drop(page);
        assert!(root.cache().web.is_empty());
    }

    #[test]
    fn document_names_and_replacements_never_reach_siblings_or_ui() {
        let root = Arc::new(RuneFonts::new().expect("system text"));
        let page = root.clone().for_page();
        let sibling = page.clone().for_page();
        let family = ["Segoe UI".to_owned()];
        let request = FontRequest::default();
        let descriptor = FaceDescriptors::default();
        let system = root.resolve(&family, request);
        let bytes = unpack(MONO);
        assert!(page.add_face("segoe ui", &descriptor, bytes.clone()));
        let key = page.resolve(&family, request);
        assert!(is_web(key));
        assert_eq!(root.resolve(&family, request), system);
        assert_eq!(sibling.resolve(&family, request), system);
        assert!(!root.add_face("Segoe UI", &descriptor, bytes));
        assert!(!page.add_face("Segoe UI", &descriptor, Arc::from([0; 8])));
        assert_eq!(page.resolve(&family, request), key);
        let first = page.shape("iiii", key, 20.);
        let glyph = first.glyphs.get(0).expect("glyph");
        let bold = page.resolve(&family, FontRequest::weight(700.));
        assert_eq!(
            page.shape("i", bold, 20.).glyphs.get(0).expect("i").font,
            glyph.font
        );
        assert!(root.glyph(glyph.font, glyph.id, 20.).is_some());
        assert!(page.add_face("Segoe UI", &descriptor, unpack(SANS)));
        let next = page.resolve(&family, request);
        assert_ne!(key, next);
        assert!(first.width > page.shape("iiii", next, 20.).width);
        assert!(root.glyph(glyph.font, glyph.id, 20.).is_none());
        assert_eq!(root.cache().mask_bytes, 0);
        drop(page);
        assert!(root.cache().web.is_empty());
    }

    #[test]
    fn snapshot_holds_only_referenced_faces_and_fallback_preserves_utf8_offsets() {
        let root = Arc::new(RuneFonts::new().expect("system text"));
        let page = root.clone().for_page();
        let descriptor = FaceDescriptors {
            unicode_range: vec![65..=65],
            ..Default::default()
        };
        assert!(page.add_face("limited", &descriptor, unpack(MONO)));
        assert!(page.add_face("other", &descriptor, unpack(SANS)));
        let key = page.resolve(&["limited".into()], FontRequest::default());
        let run = page.shape("A中AB", key, 20.);
        let glyph = run.glyphs.get(0).expect("first glyph");
        assert!(is_web(glyph.font));
        let third = run.glyphs.iter().find(|g| g.byte == 4).expect("second A");
        assert_eq!(third.font, glyph.font);
        assert!(run.glyphs.iter().any(|g| g.byte == 5 && !is_web(g.font)));
        let list = DisplayList {
            items: vec![PaintItem::Glyphs {
                node: 1,
                origin: [0.; 2],
                font: key,
                size: 20.,
                color: [1.; 4],
                glyphs: Glyphs::part(&run.glyphs, 0..run.glyphs.len(), 0., 0),
                orientation: Default::default(),
            }]
            .into(),
            ..Default::default()
        };
        let snapshot = root.snapshot(&list);
        drop(page);
        assert_eq!(root.cache().web.len(), 1);
        let mask = snapshot
            .glyph(glyph.font, glyph.id, 40.)
            .expect("snapshot glyph");
        assert!(mask.top < 0 && mask.coverage.iter().any(|&a| a != 0));
        drop(snapshot);
        assert!(root.cache().web.is_empty());
        assert_eq!(root.cache().mask_bytes, 0);
    }
}
