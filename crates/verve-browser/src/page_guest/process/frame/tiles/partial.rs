//! 变化区域是图块内的设备像素矩形。宿主保留完整新块，旧帧仍可用于显示或截图。

use std::sync::Arc;

use super::{BAND_HEIGHT, Buffer, Cell, Raster, SIDE, Tile};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct PatchArea {
    pub(super) left: u8,
    pub(super) top: u8,
    pub(super) right: u8,
    pub(super) bottom: u8,
}

impl PatchArea {
    pub(super) fn rect(self, tile: Tile) -> Option<Tile> {
        let [left, top, right, bottom] =
            [self.left, self.top, self.right, self.bottom].map(u32::from);
        if left + right >= tile.w || top + bottom >= tile.h || left + right + top + bottom == 0 {
            return None;
        }
        Some(Tile {
            x: tile.x.checked_add(left)?,
            y: tile.y.checked_add(top)?,
            w: tile.w - left - right,
            h: tile.h - top - bottom,
        })
    }
}

fn raster_bytes(raster: &Raster) -> &[u8] {
    match raster {
        Raster::Rgba(_, _, bytes) => bytes,
        Raster::Bgra(image) => image.pixels(),
    }
}

fn write_rect(tile: Tile, target: &mut [u8], rect: Tile, source: &[u8]) {
    debug_assert_eq!(source.len(), rect.len());
    let first = ((rect.y - tile.y) * tile.w + rect.x - tile.x) as usize * 4;
    let stride = tile.w as usize * 4;
    for (row, bytes) in source.chunks_exact(rect.w as usize * 4).enumerate() {
        let start = first + row * stride;
        target[start..start + bytes.len()].copy_from_slice(bytes);
    }
}

impl Cell {
    /// GPUI 会为换过像素的图片重新上传整张纹理。只在原尺寸且最多涉及半块时拆条，
    /// 保证相邻图片的边界落在设备像素上。Rune、缩放和大范围更新仍用整块。
    pub(super) fn update_partial(
        &self,
        tile: Tile,
        area: PatchArea,
        bytes: Buffer,
        rgba: bool,
        unit_scale: bool,
    ) -> Cell {
        let rect = area.rect(tile).expect("validated patch");
        let first = (rect.y - tile.y) / BAND_HEIGHT;
        let last = (rect.y - tile.y + rect.h - 1) / BAND_HEIGHT;
        if rgba || !unit_scale || tile.h != SIDE || tile.w < BAND_HEIGHT || last - first > 1 {
            return self.patched(tile, area, bytes, rgba);
        }
        let Cell::Bands(old) = self else {
            // 首次拆分也沿用整块路径，透明度、底色及 Inset 的还原规则完全一致。
            let Cell::Image(_, Raster::Bgra(full)) = self.patched(tile, area, bytes, false) else {
                unreachable!("BGRA patch produces an image")
            };
            return Cell::Bands(std::array::from_fn(|row| {
                let band = tile.band(row);
                let start = row * band.len();
                band.bgra(full.pixels()[start..start + band.len()].to_vec())
            }));
        };
        let bytes = bytes.bytes();
        let stride = rect.w as usize * 4;
        let mut next = old.clone();
        for row in first..=last {
            let index = row as usize;
            let band = tile.band(index);
            let y = band.y.max(rect.y);
            let h = (band.y + band.h).min(rect.y + rect.h) - y;
            let start = (y - rect.y) as usize * stride;
            let patch = &bytes[start..start + h as usize * stride];
            let prior = old[index].pixels();
            // 损伤区域含抗锯齿边缘，跨条时可能只覆盖一行未改变的像素。
            let local = Tile {
                x: rect.x - band.x,
                y: y - band.y,
                w: rect.w,
                h,
            };
            if local.rows(prior, band.w).eq(patch.chunks_exact(stride)) {
                continue;
            }
            let mut pixels = prior.to_vec();
            write_rect(band, &mut pixels, Tile { y, h, ..rect }, patch);
            next[index] = band.bgra(pixels);
        }
        Cell::Bands(next)
    }

    /// 调用方已校验旧帧、槽位、矩形和字节数。只有底色需要适配宿主的通道顺序。
    pub(super) fn patched(&self, tile: Tile, area: PatchArea, bytes: Buffer, rgba: bool) -> Cell {
        let fill = |mut color: [u8; 4]| {
            if !rgba {
                color.swap(0, 2);
            }
            color.repeat(tile.len() / 4)
        };
        let overlay = |target: &mut [u8]| {
            write_rect(
                tile,
                target,
                area.rect(tile).expect("validated patch"),
                bytes.bytes().as_ref(),
            );
        };
        let mut pixels = match self {
            Cell::Solid(color) => fill(*color),
            // 连续动画在目标后端的最终缓冲里更新，避免再复制整块。
            Cell::Image(None, Raster::Rgba(_, _, old)) if rgba => {
                let mut pixels = Arc::<[u8]>::from(old.as_ref());
                overlay(Arc::make_mut(&mut pixels));
                return Self::image(None, tile, Buffer::Shared(pixels), true);
            }
            Cell::Image(None, raster) => raster_bytes(raster).to_vec(),
            Cell::Image(Some(trim), raster) => {
                let mut pixels = fill(trim.background);
                write_rect(
                    tile,
                    &mut pixels,
                    tile.cropped(*trim).expect("validated inset"),
                    raster_bytes(raster),
                );
                pixels
            }
            Cell::Bands(bands) => {
                let mut full = Vec::with_capacity(tile.len());
                for band in bands {
                    full.extend_from_slice(band.pixels());
                }
                full
            }
        };
        overlay(&mut pixels);
        Self::image(None, tile, Buffer::Packed(pixels), rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::super::Trim;
    use super::*;

    const TILE: Tile = Tile {
        x: 512,
        y: 256,
        w: 4,
        h: 3,
    };
    const AREA: PatchArea = PatchArea {
        left: 1,
        top: 1,
        right: 1,
        bottom: 0,
    };

    #[test]
    fn partial_area_rejects_empty_oversized_and_full_rectangles() {
        let full = PatchArea {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        for invalid in [
            full,
            PatchArea {
                left: 3,
                right: 1,
                ..full
            },
            PatchArea {
                top: 2,
                bottom: 1,
                ..full
            },
            PatchArea {
                left: 255,
                right: 255,
                ..full
            },
            PatchArea {
                bottom: 255,
                ..full
            },
        ] {
            assert!(invalid.rect(TILE).is_none());
        }
        let corner = PatchArea {
            left: 255,
            top: 255,
            ..full
        };
        let rect = corner
            .rect(Tile {
                w: 256,
                h: 256,
                ..TILE
            })
            .unwrap();
        assert_eq!((rect.x, rect.y, rect.w, rect.h), (767, 511, 1, 1));
        let encoded = postcard::to_allocvec(&corner).unwrap();
        assert_eq!(postcard::from_bytes::<PatchArea>(&encoded).unwrap(), corner);
    }

    fn pixels(cell: &Cell, rgba: bool) -> &[[u8; 4]] {
        let Cell::Image(None, raster) = cell else {
            panic!("更新后应保留完整图块")
        };
        let size = match raster {
            Raster::Rgba(w, h, _) if rgba => (*w, *h),
            Raster::Bgra(image) if !rgba => image.size(),
            _ => panic!("图块通道顺序改变"),
        };
        assert_eq!(size, (TILE.w, TILE.h));
        raster_bytes(raster).as_chunks::<4>().0
    }

    #[test]
    fn partial_update_keeps_stride_channels_and_older_snapshots() {
        for rgba in [true, false] {
            let bg = if rgba {
                [10, 20, 30, 255]
            } else {
                [30, 20, 10, 255]
            };
            let a = [11, 21, 31, 255];
            let b = [12, 22, 32, 255];
            let c = [13, 23, 33, 255];
            let d = [14, 24, 34, 255];
            let bytes = Buffer::Shared(Arc::from([a, b, c, d].as_flattened()));
            let first = Cell::Solid([10, 20, 30, 255]).patched(TILE, AREA, bytes, rgba);
            let expected = [bg, bg, bg, bg, bg, a, b, bg, bg, c, d, bg];
            assert_eq!(pixels(&first, rgba), expected);
            let corner = PatchArea {
                left: 3,
                top: 2,
                right: 0,
                bottom: 0,
            };
            let next = first.patched(TILE, corner, Buffer::Packed(a.to_vec()), rgba);
            let mut changed = expected;
            changed[11] = a;
            assert_eq!(pixels(&next, rgba), changed);
            assert_eq!(pixels(&first, rgba), expected);
        }
    }

    #[test]
    fn partial_update_restores_inset_and_its_background_before_overlay() {
        for rgba in [true, false] {
            let trim = Trim {
                background: [10, 20, 30, 255],
                left: 0,
                top: 0,
                right: 2,
                bottom: 1,
            };
            let bg = if rgba {
                [10, 20, 30, 255]
            } else {
                [30, 20, 10, 255]
            };
            let old = [50, 60, 70, 255];
            let new = [80, 90, 100, 255];
            let inset = Cell::image(
                Some(trim),
                TILE.cropped(trim).unwrap(),
                Buffer::Packed(old.repeat(4)),
                rgba,
            );
            let next = inset.patched(TILE, AREA, Buffer::Packed(new.repeat(4)), rgba);
            assert_eq!(
                pixels(&next, rgba),
                [old, old, bg, bg, old, new, new, bg, bg, new, new, bg],
            );
        }
    }
}
