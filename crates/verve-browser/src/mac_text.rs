//! macOS 上供 Rune 前端排版和绘制网页文字的 CoreText 引擎。
//!
//! Rune 自带的 `SystemTextEngine` 按指针区分字体，最多保留 256 个。CoreText 每次排版都会返回
//! 新的回退字体对象，一页中文很快占满名额，之后的文字全部消失。这里按字体内容去重，
//! 并在达到上限后改用同名字体，绘制时再换成所需字号，保证总能得到字形。

use std::collections::HashMap;

use rune::text::{GlyphMask, GlyphPlacement, ShapedLine, SystemFontFamily, SystemFontStyle};
use rune_objc::cf::CFGetTypeID;
use rune_objc::core_graphics::{CGColorSpace, CGContext, CGImageAlphaInfo};
use rune_objc::core_text::{
    CTFont, CTFontDescriptor, CTFontOrientation, CTFontSymbolicTraits, CTFontUIFontType, CTLine,
    CTRun, kCTFontAttributeName, kCTFontTraitsAttribute, kCTFontWeightTrait,
};
use rune_objc::{
    CFAttributedString, CFDictionary, CFNumber, CFRange, CFString, CGPoint, CfRef, autoreleasepool,
};

/// 与 Rune 引擎一致的单个字形边长上限。
const MAX_SIDE: usize = 4096;
/// 字号连续变化的动画会不断产生新字体。达到上限后只为没见过的字体名新增条目。
const MAX_FACES: usize = 4096;
/// 同名同字号仍不相等的字体只保留少数几个，避免逐个比较变慢。
const MAX_TWINS: usize = 8;
const MAX_STYLES: usize = 1024;
/// 抗锯齿可能越过字形边界一个像素。
const MARGIN: f64 = 1.;
/// CoreText 找不到名字时给出的字体；以点开头的系统内部名称会得到后者。
const SUBSTITUTES: [&str; 2] = ["Helvetica", "Times New Roman"];

#[derive(Clone, PartialEq, Eq, Hash)]
struct StyleKey {
    kind: u8,
    family: String,
    size: u32,
    weight: u16,
    italic: bool,
}

/// 字体编号在引擎的整个生命周期内有效，旧的绘制清单可以一直使用。
#[derive(Default)]
pub struct MacTextEngine {
    faces: Vec<CfRef<CTFont>>,
    known: HashMap<(String, u64), Vec<u32>>,
    named: HashMap<String, u32>,
    styles: HashMap<StyleKey, CfRef<CTFont>>,
}

/// CoreText 按名称查找从不失败，只会换成替补字体，所以要核对得到的名称。
pub fn is_installed(name: &str) -> bool {
    autoreleasepool(|| {
        let Some(face) = CTFont::with_name(&CFString::from_str(name), 16., None) else {
            return false;
        };
        let family = face.copy_family_name().map(|name| name.to_string_utf8());
        if family
            .as_deref()
            .is_some_and(|family| !SUBSTITUTES.contains(&family))
        {
            return true;
        }
        let own = [
            family,
            face.copy_post_script_name()
                .map(|name| name.to_string_utf8()),
            face.copy_full_name().map(|name| name.to_string_utf8()),
        ];
        own.iter()
            .flatten()
            .any(|own| own.eq_ignore_ascii_case(name))
    })
}

impl MacTextEngine {
    pub fn new() -> Option<Self> {
        Some(Self::default())
    }

    /// 把 `text` 的第一行排成一行字形，双向文字和回退字体由 CoreText 处理。
    pub fn shape_line(&mut self, text: &str, style: SystemFontStyle<'_>) -> Option<ShapedLine> {
        valid(style.size_px).then(|| autoreleasepool(|| self.shape(text, style)))?
    }

    pub fn rasterize_placement(
        &mut self,
        glyph: &GlyphPlacement,
        size_px: f32,
    ) -> Option<GlyphMask> {
        let em = if valid(glyph.em_size) {
            glyph.em_size
        } else {
            size_px
        };
        self.rasterize_alpha_mask(glyph.font_id, glyph.glyph_id, em)
    }

    /// 空白字形返回空的掩码；编号无效或字形过大时返回 `None`。
    /// 彩色字形每像素四字节，为预乘的 RGBA，其余字形每像素一字节。
    pub fn rasterize_alpha_mask(
        &mut self,
        font_id: u32,
        glyph_id: u16,
        size_px: f32,
    ) -> Option<GlyphMask> {
        let face = self.faces.get(font_id as usize)?;
        valid(size_px).then(|| autoreleasepool(|| rasterize(face, glyph_id, size_px)))?
    }

    fn shape(&mut self, text: &str, style: SystemFontStyle<'_>) -> Option<ShapedLine> {
        let base = self.font(style)?;
        let text = text.split('\n').next().unwrap_or_default();
        if text.is_empty() {
            let (ascent, descent) = (positive(base.ascent()), positive(base.descent()));
            return Some(ShapedLine {
                glyphs: Vec::new(),
                width: 0.,
                ascent,
                descent,
                line_height: (ascent + descent + positive(base.leading())).max(style.size_px),
                baseline_y: ascent,
            });
        }
        // SAFETY: `kCTFontAttributeName` 是 CoreText 的只读静态字符串，字典和文字对象在调用期间有效，
        // 键值类型符合属性字符串的要求。
        let string = unsafe {
            let attributes =
                CFDictionary::from_pairs(&[kCTFontAttributeName.cast()], &[base.as_type_ref()]);
            CFAttributedString::create(&CFString::from_str(text), Some(&attributes))?
        };
        let line = CTLine::with_attributed_string(&string)?;
        let (mut ascent, mut descent, mut leading) = (0., 0., 0.);
        let width =
            line.typographic_bounds(Some(&mut ascent), Some(&mut descent), Some(&mut leading));
        let (ascent, descent) = (positive(ascent), positive(descent));
        Some(ShapedLine {
            glyphs: self.glyphs(&line, &base, text, ascent),
            width: positive(width),
            ascent,
            descent,
            line_height: (ascent + descent + positive(leading)).max(style.size_px),
            baseline_y: ascent,
        })
    }

    fn glyphs(
        &mut self,
        line: &CTLine,
        base: &CfRef<CTFont>,
        text: &str,
        baseline: f32,
    ) -> Vec<GlyphPlacement> {
        let mut out = Vec::new();
        let Some(runs) = line.glyph_runs() else {
            return out;
        };
        let bytes = utf8_offsets(text);
        for i in 0..runs.len() {
            let Some(raw) = runs.get_raw(i).filter(|raw| !raw.is_null()) else {
                continue;
            };
            // SAFETY: 数组元素在 `runs` 存活期间有效，核对类型后才按 `CTRun` 借用。
            let run = unsafe {
                if CFGetTypeID(raw) != CTRun::cf_type_id() {
                    continue;
                }
                &*raw.cast::<CTRun>()
            };
            let Ok(count) = usize::try_from(run.glyph_count()) else {
                continue;
            };
            let font = run_font(run).unwrap_or_else(|| base.clone());
            let em_size = font.size() as f32;
            let font_id = self.intern(font);
            let range = CFRange::new(0, run.glyph_count());
            let mut ids = vec![0; count];
            let mut positions = vec![CGPoint::default(); count];
            let mut advances = vec![Default::default(); count];
            let mut indices = vec![0; count];
            run.glyphs(range, &mut ids);
            run.positions(range, &mut positions);
            run.advances(range, &mut advances);
            run.string_indices(range, &mut indices);
            for k in 0..count {
                let index = usize::try_from(indices[k]).unwrap_or(0);
                out.push(GlyphPlacement {
                    font_id,
                    glyph_id: ids[k],
                    x: positions[k].x as f32,
                    y: baseline - positions[k].y as f32,
                    advance: positive(advances[k].width),
                    em_size,
                    cluster: bytes.get(index).or(bytes.last()).copied().unwrap_or(0),
                });
            }
        }
        out
    }

    fn font(&mut self, style: SystemFontStyle<'_>) -> Option<CfRef<CTFont>> {
        let (kind, family) = match style.family {
            SystemFontFamily::Named(name) if !name.is_empty() => (2, name),
            SystemFontFamily::Monospace => (1, ""),
            _ => (0, ""),
        };
        let key = StyleKey {
            kind,
            family: family.to_owned(),
            size: style.size_px.to_bits(),
            weight: style.weight.clamp(100, 900),
            italic: style.italic,
        };
        if let Some(font) = self.styles.get(&key) {
            return Some(font.clone());
        }
        let font = create(&key, f64::from(style.size_px))?;
        // 字体对象有引用计数，清空这张表不影响已交付的编号。
        if self.styles.len() >= MAX_STYLES {
            self.styles.clear();
        }
        self.styles.insert(key, font.clone());
        Some(font)
    }

    fn intern(&mut self, font: CfRef<CTFont>) -> u32 {
        let name = font
            .copy_post_script_name()
            .map(|name| name.to_string_utf8())
            .unwrap_or_default();
        let key = (name, font.size().to_bits());
        if let Some(twins) = self.known.get(&key) {
            // `CfRef` 的相等比较使用 CFEqual，比较字体内容而不是对象地址。
            let same = twins.iter().find(|&&id| self.faces[id as usize] == font);
            if let Some(&id) = same.or(twins.first().filter(|_| twins.len() >= MAX_TWINS)) {
                return id;
            }
        }
        if self.faces.len() >= MAX_FACES
            && let Some(&id) = self.named.get(&key.0)
        {
            return id;
        }
        let id = u32::try_from(self.faces.len()).expect("字体数量有上限");
        self.faces.push(font);
        self.named.entry(key.0.clone()).or_insert(id);
        self.known.entry(key).or_default().push(id);
        id
    }
}

fn valid(size: f32) -> bool {
    size.is_finite() && size > 0. && size <= MAX_SIDE as f32
}

fn positive(value: f64) -> f32 {
    (value as f32).max(0.)
}

/// CoreText 用 UTF-16 下标指示字形来源，换算成所在字符的 UTF-8 起点。
fn utf8_offsets(text: &str) -> Vec<u32> {
    text.char_indices()
        .flat_map(|(at, c)| std::iter::repeat_n(at as u32, c.len_utf16()))
        .collect()
}

fn create(key: &StyleKey, size: f64) -> Option<CfRef<CTFont>> {
    let mut font = match key.kind {
        0 => CTFont::new_ui_font_for_language(CTFontUIFontType::System, size, None)?,
        1 => CTFont::new_ui_font_for_language(CTFontUIFontType::UserFixedPitch, size, None)?,
        _ => CTFont::with_name(&CFString::from_str(&key.family), size, None)?,
    };
    if key.weight != 400 {
        let weight = CFNumber::from_cgfloat(trait_weight(key.weight));
        // SAFETY: 两个键都是 CoreText 的只读静态字符串，值在调用期间有效，类型符合字体描述的要求。
        let descriptor = unsafe {
            let traits =
                CFDictionary::from_pairs(&[kCTFontWeightTrait.cast()], &[weight.as_type_ref()]);
            let attributes =
                CFDictionary::from_pairs(&[kCTFontTraitsAttribute.cast()], &[traits.as_type_ref()]);
            CTFontDescriptor::with_attributes(&attributes)?
        };
        font = font.copy_with_attributes(size, None, Some(&descriptor))?;
    }
    if key.italic {
        let italic = CTFontSymbolicTraits::TraitItalic;
        // 没有斜体的字体保持原样。
        font = font
            .copy_with_symbolic_traits(size, None, italic, italic)
            .unwrap_or(font);
    }
    Some(font)
}

/// CSS 字重对应的 CoreText 字重，中间值线性插值。
fn trait_weight(weight: u16) -> f64 {
    const STOPS: [f64; 9] = [-0.8, -0.6, -0.4, 0., 0.23, 0.3, 0.4, 0.56, 0.62];
    let at = f64::from(weight.clamp(100, 900) - 100) / 100.;
    let low = at as usize;
    let high = (low + 1).min(STOPS.len() - 1);
    STOPS[low] + (STOPS[high] - STOPS[low]) * at.fract()
}

fn run_font(run: &CTRun) -> Option<CfRef<CTFont>> {
    let attributes = run.attributes()?;
    // SAFETY: 键是 CoreText 的只读静态字符串。取出的对象先核对类型，再按 Get 规则增加引用。
    unsafe {
        let raw = attributes
            .get_raw(kCTFontAttributeName.cast())
            .filter(|raw| !raw.is_null())?;
        if CFGetTypeID(raw) != CTFont::cf_type_id() {
            return None;
        }
        CfRef::from_get_rule(raw.cast::<CTFont>())
    }
}

fn rasterize(face: &CfRef<CTFont>, glyph: u16, size: f32) -> Option<GlyphMask> {
    let font = if (face.size() as f32 - size).abs() > 1e-3 {
        face.copy_with_attributes(f64::from(size), None, None)?
    } else {
        face.clone()
    };
    let bounds = font.bounding_rects_for_glyphs(CTFontOrientation::Default, &[glyph], None);
    let (x, y, w, h) = (
        bounds.origin.x,
        bounds.origin.y,
        bounds.size.width,
        bounds.size.height,
    );
    if ![x, y, w, h].iter().all(|v| v.is_finite()) {
        return None;
    }
    if w <= 0. || h <= 0. {
        return Some(GlyphMask::default());
    }
    let (left, bottom) = (x.floor() - MARGIN, y.floor() - MARGIN);
    let (right, top) = ((x + w).ceil() + MARGIN, (y + h).ceil() + MARGIN);
    let (width, height) = ((right - left) as usize, (top - bottom) as usize);
    if width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    let color = font
        .symbolic_traits()
        .contains(CTFontSymbolicTraits::TraitColorGlyphs);
    let (bytes, space, alpha) = if color {
        (
            4,
            CGColorSpace::srgb()?,
            CGImageAlphaInfo::PremultipliedLast,
        )
    } else {
        (1, CGColorSpace::new_device_gray()?, CGImageAlphaInfo::None)
    };
    let mut pixels = vec![0u8; width * height * bytes];
    // SAFETY: `pixels` 正好是 `height` 行、每行 `width * bytes` 字节的 8 位像素，格式与色彩空间一致，
    // 画布在返回 `pixels` 之前释放。
    let canvas = unsafe {
        CGContext::new_bitmap(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * bytes,
            Some(&space),
            alpha.0,
        )
    }?;
    canvas.set_should_antialias(true);
    canvas.set_allows_font_smoothing(true);
    canvas.set_should_smooth_fonts(true);
    canvas.set_gray_fill_color(1., 1.);
    font.draw_glyphs(&[glyph], &[CGPoint::new(-left, -bottom)], &canvas);
    drop(canvas);
    Some(GlyphMask {
        width: width as u32,
        height: height as u32,
        left: left as i32,
        top: top as i32,
        pixels,
    })
}

#[cfg(test)]
mod tests;
