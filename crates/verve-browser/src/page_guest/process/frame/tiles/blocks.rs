//! 在大图块内逐行比较相邻的十六像素组。掩码置位时复用上一行，
//! 仅保留变化的组和不足十六像素的行尾。首行始终完整写入。
use super::{Buffer, SIDE, Tile, invalid, read_tile};
use serde::{Deserialize, Serialize};
use std::io;
use std::sync::Arc;
use verve_page::shm::ShmHost;

const GROUP: usize = 16;
const BYTES: usize = 4 * GROUP;
const _: () = assert!(SIDE as usize <= GROUP * u32::BITS as usize);

fn full_mask(tile: Tile) -> u32 {
    ((1u64 << (tile.w as usize / GROUP)) - 1) as u32
}

#[derive(Serialize, Deserialize)]
pub(super) enum Blocks {
    Inline(
        #[serde(
            serialize_with = "serde_bytes::serialize",
            deserialize_with = "read_tile"
        )]
        Vec<u8>,
    ),
    Shm {
        offset: u32,
        len: u32,
    },
}

impl Blocks {
    pub(super) fn fingerprint(&self, keys: &std::hash::RandomState) -> u64 {
        use std::hash::{BuildHasher, Hasher};
        let mut hash = keys.build_hasher();
        if let Self::Inline(bytes) = self {
            hash.write(bytes);
        }
        hash.finish()
    }

    pub(super) fn externalize(&mut self, shm: &mut [u8], cursor: &mut usize) -> bool {
        let Self::Inline(bytes) = self else {
            return true;
        };
        let len = bytes.len();
        let offset = (*cursor + 7) & !7;
        let Some(end) = offset.checked_add(len) else {
            return false;
        };
        if len == 0 || end > shm.len() || end > u32::MAX as usize {
            return false;
        }
        shm[offset..end].copy_from_slice(bytes);
        *cursor = end;
        *self = Self::Shm {
            offset: offset as u32,
            len: len as u32,
        };
        true
    }

    pub(super) fn materialize(&mut self, shm: Option<&ShmHost>) -> io::Result<()> {
        let Self::Shm { offset, len } = *self else {
            return Ok(());
        };
        let len = len as usize;
        if len == 0 || len > (SIDE * SIDE * 4) as usize || !len.is_multiple_of(4) {
            return Err(invalid("invalid renderer shm blocks length"));
        }
        let shm = shm.ok_or_else(|| invalid("unexpected renderer shm blocks"))?;
        let bytes = shm
            .copy_to_vec(offset as usize, len)
            .ok_or_else(|| invalid("out-of-bounds renderer shm blocks"))?;
        *self = Self::Inline(bytes);
        Ok(())
    }
    pub(super) fn encode(tile: Tile, data: &[u8], width: u32, rgba: bool) -> Option<Self> {
        if tile.len() < 16 * 1024 || tile.w < GROUP as u32 {
            return None;
        }
        let mut masks = [0u32; SIDE as usize];
        let masks = &mut masks[..tile.h as usize];
        let header = masks.len() * 4;
        let mut size = tile.len() + header;
        let rows = tile.rows(data, width);
        let pairs = rows.clone().zip(rows.skip(1));
        // 在少量分散的相邻行中都找不到可复用的组时，直接沿用原始像素。
        // 选错只会让这个块少压缩一次，不能漏发任何像素。
        let step = (tile.h as usize / 8).max(1);
        if !pairs.clone().step_by(step).any(|(a, b)| {
            a.as_chunks::<BYTES>()
                .0
                .iter()
                .zip(b.as_chunks::<BYTES>().0)
                .any(|(x, y)| x == y)
        }) {
            return None;
        }
        let full = full_mask(tile);
        // 只在连续重复时整段比较，避免每行局部变化时反复扫描相同前缀。
        let mut repeated = true;
        for ((a, b), mask) in pairs.zip(&mut masks[1..]) {
            // 大片背景和竖边通常连续多行相同。行尾不足一组，仍须逐行传输。
            let (last, next) = (a.as_chunks::<BYTES>().0, b.as_chunks::<BYTES>().0);
            if repeated && last == next {
                *mask = full;
                size -= last.len() * BYTES;
                continue;
            }
            for (i, (first, second)) in last.iter().zip(next).enumerate() {
                *mask |= u32::from(first == second) << i;
            }
            repeated = *mask == full;
            size -= mask.count_ones() as usize * BYTES;
        }
        if size > tile.len() / 2 {
            return None;
        }
        let mut encoded = Vec::with_capacity(size);
        for &mask in &*masks {
            encoded.extend_from_slice(&mask.to_le_bytes());
        }
        for (row, &mask) in tile.rows(data, width).zip(&*masks) {
            if mask == 0 {
                encoded.extend_from_slice(row);
                continue;
            }
            let (groups, tail) = row.as_chunks::<BYTES>();
            if mask == full {
                encoded.extend_from_slice(tail);
                continue;
            }
            for (i, group) in groups.iter().enumerate() {
                if mask & (1 << i) == 0 {
                    encoded.extend_from_slice(group);
                }
            }
            encoded.extend_from_slice(tail);
        }
        debug_assert_eq!(encoded.len(), size);
        if !rgba {
            for pixel in encoded[header..].as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Some(Self::Inline(encoded))
    }

    pub(super) fn valid(&self, tile: Tile) -> bool {
        let Self::Inline(raw) = self else {
            return false;
        };
        let header = tile.h as usize * 4;
        if raw.len() < header || raw.len() > tile.len() / 2 {
            return false;
        }
        let allowed = full_mask(tile);
        let mut size = tile.len() + header;
        for (row, &bytes) in raw[..header].as_chunks::<4>().0.iter().enumerate() {
            let mask = u32::from_le_bytes(bytes);
            if mask & !allowed != 0 || (row == 0 && mask != 0) {
                return false;
            }
            size -= mask.count_ones() as usize * BYTES;
        }
        size == raw.len()
    }

    /// 在整帧槽位、裁边及编码长度通过校验后，直接写到最终像素所有者。
    pub(super) fn expand(self, tile: Tile, rgba: bool) -> Buffer {
        let Self::Inline(raw) = self else {
            unreachable!("validated inline blocks");
        };
        let (masks, mut data) = raw.split_at(tile.h as usize * 4);
        let mut out = if rgba {
            Buffer::Shared(std::iter::repeat_n(0u8, tile.len()).collect())
        } else {
            Buffer::Packed(vec![0; tile.len()])
        };
        let pixels: &mut [u8] = match &mut out {
            Buffer::Shared(a) => Arc::get_mut(a).expect("fresh renderer buffer"),
            Buffer::Packed(v) => v,
            _ => unreachable!(),
        };
        let stride = tile.w as usize * 4;
        let (mut last, rows) = pixels.split_at_mut(stride);
        last.copy_from_slice(&data[..stride]);
        data = &data[stride..];
        for (&bytes, row) in masks[4..]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(rows.chunks_exact_mut(stride))
        {
            let mask = u32::from_le_bytes(bytes);
            if mask == 0 {
                row.copy_from_slice(&data[..stride]);
                data = &data[stride..];
                last = row;
                continue;
            }
            if mask.count_ones() as usize * BYTES == stride {
                row.copy_from_slice(last);
                last = row;
                continue;
            }
            let (groups, tail) = row.as_chunks_mut::<BYTES>();
            let previous = last.as_chunks::<BYTES>().0;
            for (i, (group, prior)) in groups.iter_mut().zip(previous).enumerate() {
                if mask & (1 << i) != 0 {
                    *group = *prior;
                } else {
                    let (next, rest) = data
                        .split_first_chunk::<BYTES>()
                        .expect("validated literal group");
                    *group = *next;
                    data = rest;
                }
            }
            tail.copy_from_slice(&data[..tail.len()]);
            data = &data[tail.len()..];
            last = row;
        }
        debug_assert!(data.is_empty());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Fingerprints, Grid, Patch, Pixels, Tiles, WindowTile, canvas_key};
    use super::*;
    use std::sync::Arc;

    #[test]
    fn repeated_groups_keep_each_rows_distinct_tail() {
        let tile = Tile {
            x: 0,
            y: 0,
            w: 33,
            h: 256,
        };
        let mut data = vec![0; tile.len()];
        for (y, row) in data.chunks_exact_mut(tile.w as usize * 4).enumerate() {
            row[2 * BYTES..].copy_from_slice(&[y as u8, 91, 77, 255]);
        }
        for rgba in [true, false] {
            let packed = Blocks::encode(tile, &data, tile.w, rgba).unwrap();
            assert!(packed.valid(tile));
            let header = tile.h as usize * 4;
            let Blocks::Inline(ref raw) = packed else {
                panic!("expected inline blocks");
            };
            assert_eq!(raw.len(), header + 2 * BYTES + tile.h as usize * 4);
            assert!(
                raw[4..header]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|mask| *mask == 3u32.to_le_bytes())
            );
            assert_eq!(
                packed.expand(tile, rgba).into_vec(),
                tile.pack(&data, tile.w, rgba)
            );
        }
    }

    #[test]
    fn masks_keep_row_tails_strides_and_both_channel_orders() {
        let width = 278;
        let mut data = vec![0; width * 264 * 4];
        for (i, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % width, i / width);
            let shade = if y % 11 == 0 { x as u8 } else { 50 };
            *px = [shade, (y / 13) as u8, 97, 255];
        }
        for w in 247..=256 {
            let tile = Tile {
                x: 7,
                y: 4,
                w,
                h: 229,
            };
            for rgba in [true, false] {
                let packed = Blocks::encode(tile, &data, width as u32, rgba).unwrap();
                assert!(packed.valid(tile));
                assert_eq!(
                    packed.expand(tile, rgba).into_vec(),
                    tile.pack(&data, width as u32, rgba)
                );
            }
        }
        let noisy = (0..256 * 256)
            .flat_map(|i| [(i % 233) as u8, 5, 13, 255])
            .collect::<Vec<_>>();
        let tile = Tile {
            x: 0,
            y: 0,
            w: 256,
            h: 256,
        };
        assert!(Blocks::encode(tile, &noisy, 256, true).is_none());
    }

    #[test]
    fn invalid_mask_or_payload_cannot_partially_replace_the_frame() {
        let grid = Grid::new((506., 256.), 1.).unwrap();
        let mut tiles = Tiles::default();
        let solid = || Patch {
            slot: 0,
            pixels: Pixels::Solid([0; 4]),
        };
        let initial = vec![
            solid(),
            Patch {
                slot: 1,
                pixels: Pixels::Solid([1; 4]),
            },
        ];
        tiles.apply(grid, true, initial).unwrap();
        let images = Arc::clone(&tiles.images);
        let tile = grid.tile(1);
        let bytes = vec![55; (grid.width * grid.height * 4) as usize];
        let pack = || match Blocks::encode(tile, &bytes, grid.width, false).unwrap() {
            Blocks::Inline(raw) => raw,
            Blocks::Shm { .. } => unreachable!(),
        };
        let mut bad_mask = pack();
        bad_mask[5] |= 128;
        // 最高一位指向行尾的十个像素，不能把它当作完整的十六像素组。
        bad_mask.truncate(bad_mask.len() - BYTES);
        let mut bad_first = pack();
        bad_first[0] |= 1;
        bad_first.truncate(bad_first.len() - BYTES);
        let mut short = pack();
        short.truncate(short.len() - 4);
        let mut long = pack();
        long.extend_from_slice(&[0; 4]);
        for bytes in [bad_mask, bad_first, short, long, vec![0; 4]] {
            let invalid = Patch {
                slot: 1,
                pixels: Pixels::Blocks(None, Blocks::Inline(bytes)),
            };
            let first = Patch {
                slot: 0,
                pixels: Pixels::Solid([7; 4]),
            };
            assert!(tiles.apply(grid, true, vec![first, invalid]).is_err());
            assert!(Arc::ptr_eq(&tiles.images, &images));
            assert!(matches!(
                tiles.cells[0],
                super::super::Cell::Solid([0, 0, 0, 0])
            ));
        }
    }

    #[test]
    fn large_blocks_round_trip_through_the_wire_before_partial_repaint() {
        let grid = Grid::new((807., 512.), 1.).unwrap();
        let mut data = vec![255; (grid.width * grid.height * 4) as usize];
        for (i, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = i % grid.width as usize;
            let y = i / grid.width as usize;
            if x % 256 >= 9 && x % 256 < 213 && (9..187).contains(&(y % 256)) {
                *px = [12, 55, (y / 5) as u8, 255];
            }
        }
        for rgba in [true, false] {
            let mut stamps = Fingerprints {
                rgba,
                ..Default::default()
            };
            let patches = stamps.diff(grid, &data, true);
            assert!(matches!(patches[0].pixels, Pixels::Blocks(_, _)));
            let wire = postcard::to_allocvec(&patches).unwrap();
            assert!(wire.len() < data.len() / 2);
            let mut tiles = Tiles {
                rgba,
                ..Default::default()
            };
            tiles
                .apply(grid, true, postcard::from_bytes(&wire).unwrap())
                .unwrap();
            let key = canvas_key(0, 0);
            if rgba {
                let (w, h, bytes) = tiles.images.rgba_tile(key).unwrap();
                assert_eq!((w, h), (256, 256));
                assert_eq!(bytes.as_ref(), grid.tile(0).pack(&data, grid.width, true));
            } else {
                let image = tiles.images.bgra_tile::<WindowTile>(key).unwrap();
                let (_, area) = grid.tile(0).trim(&data, grid.width).unwrap();
                assert_eq!(image.pixels(), area.pack(&data, grid.width, false));
            }
            assert!(stamps.diff(grid, &data, false).is_empty());
            // 同一完整图块来自较小的重画区域时，数字摘要和像素格式必须稳定。
            let region = super::super::Region {
                origin: (0, 0),
                size: (256, 256),
            };
            let one = grid.tile(0).pack(&data, grid.width, true);
            assert!(stamps.take_region(grid, one, false, region).is_empty());
            let mut changed = data.clone();
            for pixel in changed.as_chunks_mut::<4>().0 {
                if *pixel == [255; 4] {
                    *pixel = [241, 245, 249, 255];
                }
            }
            let changes = stamps.diff(grid, &changed, false);
            assert!(changes.iter().any(|patch| patch.slot == 0));
            tiles.apply(grid, false, changes).unwrap();
            let region = super::super::Region {
                origin: (32, 16),
                size: (1, 1),
            };
            let edit = stamps.take_region(grid, vec![4, 6, 8, 255], false, region);
            assert!(matches!(edit[0].pixels, Pixels::Partial(_, _)));
            tiles.apply(grid, false, edit).unwrap();
        }
    }
}
