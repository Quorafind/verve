//! Images as bytes: the size an `<img>` reports from the header, the pixels `drawImage` needs
//! decoded, and the store of what the loader fetched.
//!
//! A page's images arrive as bytes from the embedder's loader. The drawer decodes the ones it
//! shows; here they are decoded only on demand for `drawImage`, `createImageBitmap` and
//! `decode()`, premultiplied as tiny-skia draws them and kept up to a budget — a page that
//! scrolls past a hundred thumbnails must not keep them all.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Cursor;
use std::sync::Arc;

use ::image::ImageDecoder;
use boa_engine::object::WeakJsObject;
#[cfg(feature = "canvas")]
use tiny_skia::Pixmap;

use crate::dom::NodeId;

/// How many bytes of decoded pixels are kept for `drawImage` before the least recently drawn
/// images are dropped.
#[cfg(feature = "canvas")]
const DECODE_BUDGET: usize = 8 << 20;

/// The size of a drawing with no intrinsic size, as CSS gives an `<img>` of an SVG with none.
const DEFAULT_OBJECT_SIZE: (u32, u32) = (300, 150);

/// Reads only the header: what the loader asks as bytes arrive, to lay the page out before the
/// image is drawn.
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if let Some(size) = svg_size(bytes) {
        return Some(size);
    }
    ::image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
        .filter(|(width, height)| *width > 0 && *height > 0)
}

/// Whether `bytes` are an SVG drawing, which the drawer rasterises at the size it draws.
pub fn is_svg(bytes: &[u8]) -> bool {
    svg_size(bytes).is_some()
}

/// Decodes `bytes` into straight-alpha RGBA8 pixels (row-major, first frame of an animation,
/// EXIF orientation applied) without premultiplying alpha or wrapping in `Arc`.
pub fn decode_straight_rgba(
    bytes: &[u8],
    mime: Option<&str>,
) -> Result<(u32, u32, Vec<u8>), DecodeError> {
    if svg_size(bytes).is_some() {
        return Err(DecodeError::Unsupported("SVG"));
    }
    let broken = |error: ::image::ImageError| DecodeError::Broken(error.to_string());
    let mut reader = ::image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| DecodeError::Broken(error.to_string()))?;
    if reader.format().is_none() {
        let hinted = mime.and_then(::image::ImageFormat::from_mime_type);
        reader.set_format(hinted.ok_or(DecodeError::Unsupported("unrecognised image"))?);
    }
    let mut decoder = reader.into_decoder().map_err(broken)?;
    let orientation = decoder
        .orientation()
        .unwrap_or(::image::metadata::Orientation::NoTransforms);
    let mut image = ::image::DynamicImage::from_decoder(decoder).map_err(broken)?;
    image.apply_orientation(orientation);
    let image = image.to_rgba8();
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return Err(DecodeError::Broken("the image has no pixels".into()));
    }
    Ok((width, height, image.into_raw()))
}

/// The pixels of `bytes`: premultiplied RGBA8, row-major, the first frame of an animation, turned
/// as an EXIF orientation asks (`image-orientation: from-image`). `mime` is the type the loader
/// saw: it settles the format only when the bytes do not name it.
pub fn decode(bytes: &[u8], mime: Option<&str>) -> Result<DecodedImage, DecodeError> {
    let (width, height, mut pixels) = decode_straight_rgba(bytes, mime)?;
    premultiply(&mut pixels);
    Ok(DecodedImage {
        width,
        height,
        pixels: Arc::from(pixels),
    })
}

/// An image's pixels as the canvas draws them: premultiplied, so a half-transparent white is
/// `[128, 128, 128, 128]`.
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<[u8]>,
}

#[cfg(feature = "canvas")]
impl DecodedImage {
    /// The pixels as a tiny-skia pixmap, which owns a copy.
    pub(crate) fn to_pixmap(&self) -> Option<Pixmap> {
        pixmap_of(self.width, self.height, self.pixels.to_vec())
    }
}

/// A pixmap of premultiplied RGBA8 `pixels`, `width` by `height`.
#[cfg(feature = "canvas")]
pub(crate) fn pixmap_of(width: u32, height: u32, pixels: Vec<u8>) -> Option<Pixmap> {
    Pixmap::from_vec(pixels, tiny_skia::IntSize::from_wh(width, height)?)
}

/// Why bytes did not decode.
#[derive(Debug)]
pub enum DecodeError {
    /// A format the canvas does not draw: SVG (the drawer rasterises it), AVIF.
    Unsupported(&'static str),
    /// Bytes that are not an image of the format they claim.
    Broken(String),
}

/// Straight RGBA bytes made premultiplied, in place.
pub fn premultiply(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        for channel in &mut pixel[..3] {
            *channel = ((u32::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
}

/// Premultiplied RGBA bytes made straight, in place.
pub fn unpremultiply(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        if alpha == 0 || alpha == 255 {
            continue;
        }
        for channel in &mut pixel[..3] {
            *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
}

/// An SVG's size from its header: `width` and `height` in pixels or `em`, else the 300×150 the
/// CSS default object size, fitted to the `viewBox`'s ratio if there is one, for a drawing with no
/// intrinsic size. Observed in Electron 39.8.10 (`p35-review4\ratio\out.json`), an `<img>` of
/// `viewBox="0 0 40 20"` alone has natural size 300 by 150, `0 0 24 24` is 150 by 150, `0 0 90 30`
/// is 300 by 100, `width="4em" height="2em"` is 64 by 32, and `stroke-width="2"` before `width`
/// does not set the width. (Laid out by `width` alone, an `<img>` follows that ratio.)
fn svg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    svg_header(bytes).map(|(size, _, _)| size)
}

/// Whether `bytes` are an SVG that gives no size of its own (no `width` and `height`): a
/// background or a mask of it is fitted to the area, not 150 by 150.
pub fn is_ratio_only_svg(bytes: &[u8]) -> bool {
    svg_header(bytes).is_some_and(|(_, sized, _)| !sized)
}

#[cfg(test)]
fn svg_has_intrinsic_ratio(bytes: &[u8]) -> Option<bool> {
    svg_header(bytes).map(|(_, _, ratio)| ratio.is_some())
}

/// [`svg_size`], whether it is the drawing's own, and the ratio before pixel rounding.
fn svg_header(bytes: &[u8]) -> Option<((u32, u32), bool, Option<f32>)> {
    let head = &bytes[..bytes.len().min(4096)];
    // A character cut by the end of the head ends the text there.
    let text = match std::str::from_utf8(head) {
        Ok(text) => text,
        Err(cut) => std::str::from_utf8(&head[..cut.valid_up_to()]).ok()?,
    };
    let start = text.find("<svg")?;
    let tag = &text[start..text[start..].find('>').map(|end| start + end)?];
    let attribute = |name: &str| -> Option<&str> {
        // The name starts an attribute: after white space, not the end of `stroke-width`.
        let at = tag
            .match_indices(name)
            .map(|(at, _)| at)
            .find(|at| tag[..*at].ends_with(|c: char| c.is_whitespace()))?;
        let rest = tag[at + name.len()..].trim_start();
        let rest = rest.strip_prefix('=')?.trim_start();
        let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let rest = &rest[1..];
        rest.split(quote).next()
    };
    let length = |value: Option<&str>| -> Option<f32> {
        let value = value?.trim();
        let (number, scale) = match value.strip_suffix("em") {
            Some(number) => (number, 16.),
            None => (value.trim_end_matches("px").trim_end_matches("pt"), 1.),
        };
        number
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|n| *n > 0.)
            .map(|n| n * scale)
    };
    if let (Some(width), Some(height)) = (length(attribute("width")), length(attribute("height"))) {
        return Some((
            (width.round() as u32, height.round() as u32),
            true,
            Some(width / height),
        ));
    }
    // Only a `viewBox`: the 300 by 150 default is fitted to its ratio (150 by 150 for a square,
    // 300 by 100 for 3:1), as Chromium sizes it.
    if let Some(view) = attribute("viewBox") {
        let numbers: Vec<f32> = view
            .split([' ', ','])
            .filter_map(|n| n.parse::<f32>().ok())
            .collect();
        if let [_, _, width, height] = numbers[..]
            && width > 0.
            && height > 0.
        {
            let (default_width, default_height) = DEFAULT_OBJECT_SIZE;
            let (default_width, default_height) = (default_width as f32, default_height as f32);
            let fitted = if width / height >= default_width / default_height {
                (default_width, default_width * height / width)
            } else {
                (default_height * width / height, default_height)
            };
            return Some((
                (
                    fitted.0.round().max(1.) as u32,
                    fitted.1.round().max(1.) as u32,
                ),
                false,
                Some(width / height),
            ));
        }
    }
    Some((DEFAULT_OBJECT_SIZE, false, None))
}

/// An image as the drawer receives it: the bytes as fetched, for it to decode.
#[derive(Clone)]
pub struct ImageBytes {
    /// The type the loader reported, if it did.
    pub mime: Option<String>,
    pub bytes: Arc<[u8]>,
    /// The size the header gives.
    pub natural: (u32, u32),
}

impl ImageBytes {
    /// SVG 的固有比例与固有宽高独立于解码使用的默认像素尺寸。
    pub fn svg_size_and_ratio(&self) -> Option<(bool, Option<f32>)> {
        let (_, has_size, ratio) = svg_header(&self.bytes)?;
        Some((has_size, ratio))
    }
}

/// What an `<img>` knows: the address it is fetching, what came back, and the `decode()`
/// promises waiting on it.
#[derive(Default)]
pub struct ElementImage {
    pub url: Option<String>,
    pub status: Status,
    /// 此节点是否作为普通图片等待当前请求。
    pub blocks_load: bool,
    /// `decode()`'s promises, held weakly: only JavaScript keeps them alive.
    pub waiting: Vec<WeakJsObject>,
    /// The pixel density of the source `srcset` chose (`0` until one was chosen: read it with
    /// [`ElementImage::density`]).
    pub density: f32,
}

impl ElementImage {
    /// How many image pixels make a CSS pixel.
    pub fn density(&self) -> f32 {
        if self.density > 0. { self.density } else { 1. }
    }
}

/// How far an `<img>`'s load has got.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Status {
    /// No `src`, or one that is not an image to fetch.
    #[default]
    Idle,
    Loading,
    Loaded,
    Broken,
}

impl Status {
    /// `complete`: nothing is being fetched and nothing failed mid-way.
    pub fn is_complete(self) -> bool {
        self != Status::Loading
    }
}

struct Entry {
    mime: Option<String>,
    bytes: Arc<[u8]>,
    natural: Option<(u32, u32)>,
}

/// Who needs an image's bytes, which decides how long they are kept.
#[derive(Clone, Copy, PartialEq)]
pub enum Keep {
    /// Until no `<img>` names the address.
    WhileNamed,
    /// For as long as the loader's other users (a stylesheet's `url()`) may want them.
    Always,
}

/// 同一请求可能同时供样式、普通图片和已进入预取范围的图片使用。
#[derive(Default)]
pub struct ImageLoad {
    pub blocking: usize,
    pub resumed: bool,
}

/// The images the page has bytes for, and what each `<img>` names.
#[derive(Default)]
pub struct ImageStore {
    entries: HashMap<String, Entry>,
    /// What each `<img>` names and how its load has gone.
    pub nodes: HashMap<NodeId, ElementImage>,
    /// The addresses that came from an `<img src>`: the only ones dropped when the element stops
    /// naming them, since a stylesheet's are the loader's to keep or forget.
    element_urls: HashSet<String>,
    /// The most recently drawn decoded images, oldest first.
    #[cfg(feature = "canvas")]
    decoded: Vec<(String, Arc<Pixmap>)>,
    #[cfg(feature = "canvas")]
    decoded_bytes: usize,
    /// Addresses whose bytes were not an image: asked for once, not once per frame.
    pub failed: HashSet<String>,
    /// The addresses a stylesheet or a `poster` asked the embedder for: asked once.
    pub asked: HashSet<String>,
    /// 在途地址及其普通图片和样式的等待数。计数为零时仍可有懒加载消费者。
    pub loading: HashMap<String, ImageLoad>,
    /// 等待进入视口附近的图片。按节点编号保持稳定顺序，不占用网络请求。
    pub deferred: BTreeSet<NodeId>,
    pub deferred_layout: Option<crate::state::ObserverLayoutMark>,
    /// 换源后原地址的 decode 承诺应在可以执行脚本时拒绝。
    pub cancelled: Vec<(NodeId, WeakJsObject)>,
    /// The addresses whose pixels taint a canvas.
    #[cfg(feature = "canvas")]
    tainted: HashSet<String>,
    /// The addresses fetched `cors` for an `<img crossorigin>`: the server allowed them, so
    /// drawn from an element with `crossorigin` they do not taint a canvas.
    pub cors: HashSet<String>,
    /// `load` (for [`Status::Loaded`]) and `error` (for [`Status::Broken`]) events owed to
    /// elements, queued by `img::flush_events`.
    pub events: Vec<(NodeId, Status)>,
    /// The objects of elements whose image is loading, kept until their event has fired: an
    /// `<img>` that only its loader knows of (`new Image()` given a `src` and an `onload`)
    /// must not be collected, with its listeners, before it hears how the load went.
    pub kept: HashMap<NodeId, boa_engine::JsObject>,
    /// Monotonic counter bumped whenever `entries` changes, so embedders can skip cloning the
    /// image table when no image bytes arrived or were evicted.
    generation: u64,
}

impl ImageStore {
    pub fn blocks_load(&self, url: &str) -> bool {
        self.loading
            .get(url)
            .is_some_and(|request| request.blocking > 0)
    }

    pub fn defer(&mut self, node: NodeId) {
        self.kept.remove(&node);
        self.deferred.insert(node);
        self.deferred_layout = None;
    }

    /// 换源或销毁时撤回此节点的等待，不取消别的节点共享的下载。
    pub fn stop_waiting(&mut self, node: NodeId) {
        self.deferred.remove(&node);
        self.kept.remove(&node);
        if let Some(old) = self.nodes.remove(&node) {
            if old.status == Status::Loading
                && old.blocks_load
                && let Some(url) = old.url
                && let Some(request) = self.loading.get_mut(&url)
            {
                request.blocking -= 1;
            }
            self.cancelled
                .extend(old.waiting.into_iter().map(|p| (node, p)));
        }
    }

    /// Current mutation generation of the stored image byte entries.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// An image's bytes arrived, reusing a header size already parsed by the caller.
    pub fn insert_with_size(
        &mut self,
        url: &str,
        mime: Option<String>,
        bytes: Arc<[u8]>,
        natural: Option<(u32, u32)>,
        keep: Keep,
    ) {
        if keep == Keep::WhileNamed {
            self.element_urls.insert(url.to_owned());
        }
        let entry = Entry {
            mime,
            bytes,
            natural,
        };
        self.entries.insert(url.to_owned(), entry);
        self.generation = self.generation.wrapping_add(1);
        self.forget_decoded(url);
    }

    /// Keeps the image at `url` for as long as a stylesheet's `url()` or a `poster` may want it,
    /// whichever `<img>` stops naming it.
    pub fn keep_always(&mut self, url: &str) {
        self.element_urls.remove(url);
    }

    /// Forgets the image at `url`.
    pub fn remove(&mut self, url: &str) {
        if self.entries.remove(url).is_some() {
            self.generation = self.generation.wrapping_add(1);
        }
        self.element_urls.remove(url);
        #[cfg(feature = "canvas")]
        self.tainted.remove(url);
        self.forget_decoded(url);
    }

    /// An address that is not an image: its elements stay broken instead of asking again.
    pub fn mark_failed(&mut self, url: &str) {
        self.failed.insert(url.to_owned());
        self.forget_decoded(url);
    }

    #[cfg(feature = "canvas")]
    fn forget_decoded(&mut self, url: &str) {
        self.decoded.retain(|(known, _)| known != url);
        self.decoded_bytes = self
            .decoded
            .iter()
            .map(|(_, pixmap)| pixmap.data().len())
            .sum();
    }

    /// Drops all cached decoded canvas pixmaps (raw bytes stay intact for on-demand re-decode).
    #[cfg(feature = "canvas")]
    pub fn clear_decoded(&mut self) {
        self.decoded.clear();
        self.decoded.shrink_to_fit();
        self.decoded_bytes = 0;
    }

    #[cfg(not(feature = "canvas"))]
    pub fn clear_decoded(&mut self) {}

    #[cfg(not(feature = "canvas"))]
    fn forget_decoded(&mut self, _url: &str) {}

    /// Whether the bytes at `url` have arrived.
    pub fn has(&self, url: &str) -> bool {
        self.entries.contains_key(url)
    }

    /// Notes that drawing the image at `url` taints the canvas it is drawn on: it came from
    /// another origin.
    #[cfg(feature = "canvas")]
    pub fn mark_tainted(&mut self, url: &str) {
        self.tainted.insert(url.to_owned());
    }

    /// Whether drawing the image at `url` taints the canvas it is drawn on.
    #[cfg(feature = "canvas")]
    pub fn is_tainted(&self, url: &str) -> bool {
        self.tainted.contains(url)
    }

    /// The size the header gave.
    pub fn natural(&self, url: &str) -> Option<(u32, u32)> {
        self.entries.get(url)?.natural
    }

    /// The image's pixels, decoded now or from the cache.
    #[cfg(feature = "canvas")]
    pub fn pixmap(&mut self, url: &str) -> Option<Arc<Pixmap>> {
        if let Some(at) = self.decoded.iter().position(|(known, _)| known == url) {
            let hit = self.decoded.remove(at);
            let pixmap = hit.1.clone();
            self.decoded.push(hit);
            return Some(pixmap);
        }
        let entry = self.entries.get(url)?;
        let decoded = decode(&entry.bytes, entry.mime.as_deref()).ok()?;
        let pixmap = Arc::new(decoded.to_pixmap()?);
        self.decoded_bytes += pixmap.data().len();
        self.decoded.push((url.to_owned(), pixmap.clone()));
        while self.decoded_bytes > DECODE_BUDGET && self.decoded.len() > 1 {
            let (_, dropped) = self.decoded.remove(0);
            self.decoded_bytes = self.decoded_bytes.saturating_sub(dropped.data().len());
        }
        Some(pixmap)
    }

    #[cfg(feature = "canvas")]
    fn pixels_decode(&mut self, url: &str) -> bool {
        self.pixmap(url).is_some()
    }

    #[cfg(not(feature = "canvas"))]
    fn pixels_decode(&mut self, url: &str) -> bool {
        let entry = self.entries.get(url);
        entry.is_some_and(|entry| decode(&entry.bytes, entry.mime.as_deref()).is_ok())
    }

    /// Whether the image at `url` can be drawn: its pixels decode, or it is an SVG the drawer
    /// rasterises. The header read that made the element `complete` cannot tell a truncated file.
    pub fn decodes(&mut self, url: Option<&str>) -> bool {
        let Some(url) = url else {
            return false;
        };
        self.pixels_decode(url)
            || self
                .entries
                .get(url)
                .is_some_and(|entry| svg_size(&entry.bytes).is_some())
    }

    /// Drops the images no `<img>` names any more, so a page that swaps its pictures does not
    /// keep the old ones for the drawer.
    pub fn retain_referenced(&mut self) {
        let live: HashSet<&str> = self
            .nodes
            .values()
            .filter_map(|node| node.url.as_deref())
            .collect();
        let stale: Vec<String> = self
            .element_urls
            .iter()
            .filter(|url| !live.contains(url.as_str()))
            .cloned()
            .collect();
        for url in stale {
            self.remove(&url);
        }
    }

    /// The address each `<img>` shows now, with the density of the source.
    pub fn sources(&self) -> HashMap<NodeId, (String, f32)> {
        self.nodes
            .iter()
            .filter_map(|(node, img)| Some((*node, (img.url.clone()?, img.density()))))
            .collect()
    }

    pub(super) fn loaded(&self) -> impl Iterator<Item = (&str, ImageBytes)> {
        let image = |entry: &Entry| {
            Some(ImageBytes {
                mime: entry.mime.clone(),
                bytes: entry.bytes.clone(),
                natural: entry.natural?,
            })
        };
        self.entries
            .iter()
            .filter_map(move |(url, entry)| Some((url.as_str(), image(entry)?)))
    }

    /// What the drawer is handed: every image's bytes and size.
    pub fn snapshot(&self) -> HashMap<String, ImageBytes> {
        self.loaded()
            .map(|(url, image)| (url.to_owned(), image))
            .collect()
    }
}

#[cfg(test)]
mod svg_sizes {
    use super::{is_ratio_only_svg, svg_has_intrinsic_ratio, svg_size};

    #[test]
    fn intrinsic_ratio_is_distinct_from_the_default_object_size() {
        assert_eq!(svg_has_intrinsic_ratio(b"<svg />"), Some(false));
        assert_eq!(
            svg_has_intrinsic_ratio(br#"<svg width="100%" height="100%" />"#),
            Some(false)
        );
        assert_eq!(
            svg_has_intrinsic_ratio(br#"<svg viewBox="0 0 40 20" />"#),
            Some(true)
        );
        assert_eq!(
            svg_has_intrinsic_ratio(br#"<svg width="100%" viewBox="0 0 40 20" />"#),
            Some(true)
        );
        assert_eq!(
            svg_has_intrinsic_ratio(br#"<svg width="40" height="20" />"#),
            Some(true)
        );
        assert_eq!(svg_has_intrinsic_ratio(b"not an image"), None);
        assert!(is_ratio_only_svg(b"<svg />"));
        assert!(is_ratio_only_svg(br#"<svg viewBox="0 0 40 20" />"#));
    }

    // Electron 39.8.10: the natural sizes of an `<img>` of each of these.
    #[test]
    fn an_svgs_intrinsic_size_is_what_chromium_gives_it() {
        let size = |text: &str| svg_size(text.as_bytes());
        assert_eq!(size(r#"<svg viewBox="0 0 40 20">"#), Some((300, 150)));
        assert_eq!(size(r#"<svg viewBox="0 0 24 24">"#), Some((150, 150)));
        assert_eq!(size(r#"<svg viewBox="0 0 90 30">"#), Some((300, 100)));
        assert_eq!(
            size(r#"<svg width="100%" viewBox="0 0 40 20">"#),
            Some((300, 150))
        );
        assert_eq!(size(r#"<svg width="4em" height="2em">"#), Some((64, 32)));
        assert_eq!(
            size(r#"<svg stroke-width="2" width="40" height="20">"#),
            Some((40, 20))
        );
    }

    #[test]
    fn a_character_cut_by_the_end_of_the_head_does_not_hide_the_svg() {
        // The head is 4096 bytes: an odd-length prefix puts the cut inside a two-byte character.
        let mut text = String::from(r#"<svg width="5" height="6"><!--x"#);
        text.push_str(&"é".repeat(2100));
        assert!(std::str::from_utf8(&text.as_bytes()[..4096]).is_err());
        assert!(svg_size(text.as_bytes()).is_some());
    }
}
