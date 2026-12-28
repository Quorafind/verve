//! 每个绘制步骤只决定一次图层位置。视频槽位在呈现时解析，首帧和移除都无需重建场景。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use rune::{Color, El, ImageFilter, Pixels, Shadow, SurfaceFit, el};
use verve_dom::{NodeId, Rect};
use verve_layout::{DecorationStyle, ImageKey, Rgba};
use verve_webview::plan::{
    Command, Paint, PaintStep, Shape, commands_bounds, flatten_gpu_group, paint_steps,
};
use verve_webview::screenshot::{LayerRaster, layer_rect};

use super::{MAX_PIXELS, MAX_SIDE, Videos};

#[cfg(test)]
mod tests;

type Images = HashMap<(ImageKey, u32), (Weak<[u8]>, Pixels)>;

pub(super) struct Scene {
    revision: u64,
    root: El,
    layers: Vec<Layer>,
    images: Images,
    baked: HashMap<u64, Pixels>,
}

enum Layer {
    Draw(El),
    Video(NodeId, MediaBox),
    Group(El, Vec<Layer>),
}

fn children(mut parent: El, layers: &[Layer], videos: Option<&Videos>) -> El {
    for layer in layers {
        let child = match layer {
            Layer::Draw(element) => element.clone(),
            Layer::Video(node, placement) => {
                let Some(surface) = videos.and_then(|v| v.get(*node)) else {
                    continue;
                };
                placement.place(el().native_surface(surface, SurfaceFit::Stretch))
            }
            Layer::Group(group, children_layers) => {
                children(group.clone(), children_layers, videos)
            }
        };
        parent = parent.child(child);
    }
    parent
}

impl Scene {
    #[cfg(feature = "renderer-process")]
    pub(super) fn retire_tiles(&mut self) {
        for (_, handle) in self.images.values() {
            handle.set(0, 0, Vec::new());
        }
    }

    fn next_revision() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    #[cfg(feature = "renderer-process")]
    pub(super) fn refresh_tiles(&mut self, images: &verve_layout::ImageTable) -> bool {
        // 烘焙图层可能也引用了图片。只有全部像素都能直接更新时才走这里。
        if !self.baked.is_empty() || self.images.len() != images.len() {
            return false;
        }
        let mut changed = Vec::new();
        for (&(image, frame), (old, handle)) in &mut self.images {
            let Some((w, h, bytes)) = images.rgba_tile(image) else {
                return false;
            };
            if frame != 0 || handle.size() != (w, h) || bytes.len() != w as usize * h as usize * 4 {
                return false;
            }
            if !std::ptr::eq(old.as_ptr(), Arc::as_ptr(bytes)) {
                changed.push((old, handle, w, h, bytes));
            }
        }
        // set_shared 会通知窗口，所有键、尺寸和长度通过检查后再提交这一批。
        if !changed.is_empty() {
            for (old, handle, w, h, bytes) in changed {
                handle.set_shared(w, h, bytes.clone());
                *old = Arc::downgrade(bytes);
            }
            self.revision = Self::next_revision();
        }
        true
    }

    pub(super) fn view(&self, tab: u64, videos: Option<&Videos>) -> El {
        let version = (self.revision, videos.map(Videos::generation));
        rune::memo(format!("page-gpu-{tab}"), version, || {
            children(self.root.clone(), &self.layers, videos)
        })
    }

    pub(super) fn build(
        commands: &[Command],
        raster: &LayerRaster<'_>,
        window: Rect,
        background: Option<Rgba>,
        direct: bool,
        previous: Option<&Self>,
    ) -> Option<Self> {
        let mut builder = Builder {
            raster,
            window,
            direct,
            previous,
            images: Images::new(),
            #[cfg(feature = "renderer-process")]
            tile_updates: Vec::new(),
            baked: HashMap::new(),
            remaining: MAX_PIXELS,
            steps: 0,
        };
        let mut layers = Vec::new();
        // 混合与背景滤镜必须读到此前的全部像素。仅合并到最后一个依赖背景的完整组。
        let prefix = commands
            .iter()
            .rposition(|c| matches!(c.shape, Shape::BlendBegin(_) | Shape::BackdropFilter { .. }))
            .and_then(|last| {
                paint_steps(commands)
                    .map(|s| s.prior.len() + s.commands.len())
                    .find(|&end| end > last)
            })
            .unwrap_or(0);
        if prefix > 0 {
            builder.bake(&commands[..prefix], window, background, &mut layers)?;
        }
        builder.compose(&commands[prefix..], &mut layers, 0)?;
        // 只有整帧通过尺寸和图层预算校验后才能更新在用纹理。复用同位置的句柄
        // 也使 Rune 可以覆盖原图集槽位，避免每次颜色变化都分配新页。
        #[cfg(feature = "renderer-process")]
        for (pixels, w, h, bytes) in builder.tile_updates {
            pixels.set_shared(w, h, bytes);
        }
        // 标签换代、主题切换和仅资源更新时，清单 revision 可能不变。
        let revision = Self::next_revision();
        let root = el().absolute(0., 0.).w_full().h_full();
        let root = if let Some(bg) = background {
            root.fill(color(bg))
        } else {
            root
        };
        Some(Self {
            revision,
            root,
            layers,
            images: builder.images,
            baked: builder.baked,
        })
    }
}

struct Builder<'a> {
    raster: &'a LayerRaster<'a>,
    window: Rect,
    direct: bool,
    previous: Option<&'a Scene>,
    #[cfg(feature = "renderer-process")]
    tile_updates: Vec<(Pixels, u32, u32, Arc<[u8]>)>,
    images: Images,
    baked: HashMap<u64, Pixels>,
    remaining: u64,
    steps: usize,
}

impl Builder<'_> {
    fn reserve(&mut self, width: u32, height: u32) -> Option<()> {
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return None;
        }
        self.remaining = self
            .remaining
            .checked_sub(u64::from(width) * u64::from(height))?;
        Some(())
    }

    fn compose(&mut self, commands: &[Command], out: &mut Vec<Layer>, depth: usize) -> Option<()> {
        // 大清单用整页纹理兜底，限制宿主树的节点数及递归深度。
        if depth > 16 {
            return None;
        }
        for step in paint_steps(commands) {
            self.steps += 1;
            if self.steps > 4096 {
                return None;
            }
            let first = &step.commands[0];
            if needs_css_corners(&first.shape) {
                self.bake_step(step, out)?;
                continue;
            }
            match &first.shape {
                Shape::RoundedClipBegin { bounds, radii } => {
                    let Some(_) = bounds.intersection(&self.window) else {
                        continue;
                    };
                    let mut inner = Vec::new();
                    self.compose(step.inner(), &mut inner, depth + 1)?;
                    let group = placed(el(), *bounds).clip_corners(*radii);
                    let offset = el()
                        .absolute(-bounds.x, -bounds.y)
                        .size(self.window.width, self.window.height);
                    out.push(Layer::Group(group, vec![Layer::Group(offset, inner)]));
                }
                Shape::OpacityBegin(_) | Shape::TransformBegin(_) => {
                    if let Some(flat) = flatten_gpu_group(step.commands) {
                        self.compose(&flat, out, depth + 1)?;
                    } else if let Shape::OpacityBegin(alpha) = first.shape {
                        let mut inner = Vec::new();
                        self.compose(step.inner(), &mut inner, depth + 1)?;
                        out.push(Layer::Group(
                            placed(el(), self.window).layer_opacity(alpha),
                            inner,
                        ));
                    } else {
                        self.bake_step(step, out)?;
                    }
                }
                Shape::Video {
                    node,
                    bounds,
                    visible,
                    radii,
                    alpha,
                } if self.direct => {
                    if let Some(placement) =
                        MediaBox::new(*bounds, *visible, *radii, *alpha, first.clip, self.window)
                    {
                        out.push(Layer::Video(*node, placement));
                    }
                }
                Shape::Picture {
                    bounds,
                    visible,
                    radii,
                    image,
                    frame,
                    alpha,
                } if self.raster.images.has_raster(*image) => {
                    if let Some(placement) =
                        MediaBox::new(*bounds, *visible, *radii, *alpha, first.clip, self.window)
                    {
                        let pixels = self.picture(*image, *frame)?;
                        out.push(Layer::Draw(
                            placement.place(el().pixels(pixels).image_filter(ImageFilter::Linear)),
                        ));
                    }
                }
                _ => self.draw_step(step, out)?,
            }
        }
        Some(())
    }

    fn draw_step(&mut self, step: PaintStep<'_>, out: &mut Vec<Layer>) -> Option<()> {
        let Some((bounds, primitive)) = primitive(step) else {
            return self.bake_step(step, out);
        };
        let element = match step.commands[0].clip {
            Some(clip) => {
                let Some(visible) = clip.intersection(&self.window) else {
                    return Some(());
                };
                clipped(primitive, bounds, visible)
            }
            None => placed(primitive, bounds),
        };
        out.push(Layer::Draw(element));
        Some(())
    }

    fn picture(&mut self, image: ImageKey, frame: u32) -> Option<&Pixels> {
        let key = (image, frame);
        if !self.images.contains_key(&key) {
            #[cfg(feature = "renderer-process")]
            let tile = self.raster.images.rgba_tile(image);
            #[cfg(not(feature = "renderer-process"))]
            let tile: Option<(u32, u32, &Arc<[u8]>)> = None;
            let (w, h, bytes) = if let Some(tile) = tile {
                if frame != 0 {
                    return None;
                }
                tile
            } else {
                let frames = self.raster.images.get(image)?;
                let (bytes, _) = frames.frames.get(frame as usize)?;
                (frames.width, frames.height, bytes)
            };
            self.reserve(w, h)?;
            if bytes.len() != w as usize * h as usize * 4 {
                return None;
            }
            let source = Arc::downgrade(bytes);
            let previous = self.previous.and_then(|scene| scene.images.get(&key));
            let pixels = if let Some((old, pixels)) = previous
                && (old.ptr_eq(&source) || tile.is_some())
                && pixels.size() == (w, h)
            {
                #[cfg(feature = "renderer-process")]
                if !old.ptr_eq(&source) {
                    self.tile_updates
                        .push((pixels.clone(), w, h, bytes.clone()));
                }
                pixels.clone()
            } else if tile.is_some() {
                Pixels::from_shared(w, h, bytes.clone())
            } else {
                let mut rgba = bytes.to_vec();
                for pixel in rgba.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
                Pixels::from_rgba(w, h, rgba)
            };
            self.images.insert(key, (source, pixels));
        }
        self.images.get(&key).map(|(_, pixels)| pixels)
    }

    fn bake_step(&mut self, step: PaintStep<'_>, out: &mut Vec<Layer>) -> Option<()> {
        let Some(bounds) = commands_bounds(step.commands) else {
            return Some(());
        };
        // 字形可能越过字面框，双线和波浪线也会伸出线框。
        let pad = match step.commands[0].shape {
            Shape::Decoration { .. } => 3. * bounds.height.max(1.),
            Shape::Glyphs { size, .. } => size * 0.5,
            _ => 1.,
        };
        let area = Rect::new(
            bounds.x - pad,
            bounds.y - pad,
            bounds.width + 2. * pad,
            bounds.height + 2. * pad,
        );
        self.bake(step.commands, area, None, out)
    }

    fn bake(
        &mut self,
        commands: &[Command],
        bounds: Rect,
        background: Option<Rgba>,
        out: &mut Vec<Layer>,
    ) -> Option<()> {
        // 直通帧已移交给 NativeSurface。若滤镜等必须采样视频，交给完整软件路径。
        if self.direct
            && commands
                .iter()
                .any(|c| matches!(c.shape, Shape::Video { .. }))
        {
            return None;
        }
        let Some(area) = bounds.intersection(&self.window) else {
            return Some(());
        };
        let k = self.raster.scale;
        if area.width <= 0. || area.height <= 0. {
            return Some(());
        }
        let (x, y, w, h) = layer_rect(area, k, MAX_SIDE)?;
        let key = self.raster.cache_key(commands, (x, y), (w, h), background);
        if !self.baked.contains_key(&key) {
            self.reserve(w, h)?;
            let pixels =
                if let Some(texture) = self.previous.and_then(|scene| scene.baked.get(&key)) {
                    texture.clone()
                } else {
                    let picture = self.raster.render(commands, (x, y), (w, h), background)?;
                    let mut rgba = picture.take();
                    if background.is_none() {
                        verve_dom::canvas::unpremultiply(&mut rgba);
                    }
                    Pixels::from_rgba(w, h, rgba)
                };
            self.baked.insert(key, pixels);
        }
        let pixels = self.baked.get(&key)?;
        out.push(Layer::Draw(
            el().absolute(x as f32 / k, y as f32 / k)
                .size(w as f32 / k, h as f32 / k)
                .pixels(pixels),
        ));
        Some(())
    }
}

fn color(rgba: Rgba) -> Color {
    let [r, g, b, a] = rgba.map(|v| (v * 255.).round() as u8);
    Color::srgba_u8(r, g, b, a)
}

// Rune 按象限绘制圆角，最大半径是短边的一半。CSS 只约束同一边的两个半径之和，
// 所以对角圆角、半圆等可以更大。这些形状交给共享画笔保留真实轮廓。
fn needs_css_corners(shape: &Shape) -> bool {
    let (bounds, radii) = match shape {
        Shape::Fill { bounds, radii, .. }
        | Shape::Border { bounds, radii, .. }
        | Shape::Shadow {
            bounds,
            radii,
            inset: false,
            ..
        }
        | Shape::RoundedClipBegin { bounds, radii } => (bounds, radii),
        Shape::Picture { visible, radii, .. } | Shape::Video { visible, radii, .. } => {
            (visible, radii)
        }
        _ => return false,
    };
    let limit = 0.5 * bounds.width.min(bounds.height);
    radii.iter().any(|r| *r > limit + 0.001)
}

fn primitive(step: PaintStep<'_>) -> Option<(Rect, El)> {
    let (bounds, mut element) = match &step.commands[0].shape {
        Shape::Fill {
            bounds,
            radii,
            paint,
        } => {
            let element = el().corners(*radii);
            let fill = match paint {
                Paint::Solid(c) => element.fill(color(*c)),
                Paint::Linear { angle, from, to } => element.linear_gradient(
                    angle.to_radians(),
                    [(from.1, color(from.0)), (to.1, color(to.0))],
                ),
                Paint::Raster { .. } => return None,
            };
            (*bounds, fill)
        }
        Shape::Border {
            bounds,
            radii,
            widths,
            color: c,
            dashed: false,
        } => (
            *bounds,
            el().corners(*radii).border_sides(*widths, color(*c)),
        ),
        Shape::Caret { bounds, color: c }
        | Shape::Decoration {
            bounds,
            color: c,
            style: DecorationStyle::Solid,
            ..
        } => (*bounds, el().fill(color(*c))),
        Shape::Shadow {
            bounds,
            radii,
            offset,
            blur,
            spread,
            color: c,
            inset,
            cutout,
        } => {
            let shadow = el().corners(*radii).box_shadow(Shadow {
                x: offset[0],
                y: offset[1],
                blur: *blur,
                spread: *spread,
                color: color(*c),
                inset: *inset,
            });
            (
                *bounds,
                if *cutout {
                    shadow.shadow_outside()
                } else {
                    shadow
                },
            )
        }
        _ => return None,
    };
    if let Some(next) = step.commands.get(1) {
        let Shape::Border {
            widths,
            color: c,
            dashed: false,
            ..
        } = next.shape
        else {
            return None;
        };
        element = element.border_sides(widths, color(c));
    }
    Some((bounds, element))
}

fn placed(element: El, bounds: Rect) -> El {
    element
        .absolute(bounds.x, bounds.y)
        .size(bounds.width, bounds.height)
}

fn clipped(element: El, bounds: Rect, clip: Rect) -> El {
    placed(el(), clip).clip_rounded(0.).child(
        element
            .absolute(bounds.x - clip.x, bounds.y - clip.y)
            .size(bounds.width, bounds.height),
    )
}

struct MediaBox {
    bounds: Rect,
    visible: Rect,
    radii: [f32; 4],
    alpha: f32,
    clip: Option<Rect>,
}

impl MediaBox {
    fn new(
        bounds: Rect,
        visible: Rect,
        radii: [f32; 4],
        alpha: f32,
        clip: Option<Rect>,
        window: Rect,
    ) -> Option<Self> {
        let visible = visible.intersection(&bounds)?;
        let area = visible
            .intersection(&clip.unwrap_or(window))?
            .intersection(&window)?;
        (area.width > 0. && area.height > 0. && alpha > 0.).then_some(Self {
            bounds,
            visible,
            radii,
            alpha,
            clip,
        })
    }

    // object-fit 决定整幅图的位置。可见区圆角和祖先滚动裁剪分别应用，不能把源图缩进交集。
    fn place(&self, content: El) -> El {
        let b = self.bounds;
        let v = self.visible;
        let inner = content
            .absolute(b.x - v.x, b.y - v.y)
            .size(b.width, b.height);
        let container = el()
            .clip_corners(self.radii)
            .opacity(self.alpha)
            .child(inner);
        match self.clip {
            Some(clip) => clipped(container, v, clip),
            None => placed(container, v),
        }
    }
}
