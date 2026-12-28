//! 窗口与增量解码器共用同一份不可变 BGRA 像素。

#[cfg(feature = "gpui")]
use std::sync::Arc;

/// 渲染进程提交的单帧图块，按行紧密排列，透明度未预乘。
pub struct WindowTile {
    size: (u32, u32),
    #[cfg(feature = "gpui")]
    pub(crate) image: Arc<gpui::RenderImage>,
    #[cfg(not(feature = "gpui"))]
    bytes: Vec<u8>,
}

impl WindowTile {
    /// 接管完整的像素缓冲区。拒绝空图、尺寸溢出及长度不符的输入。
    pub fn new(width: u32, height: u32, bgra: Vec<u8>) -> Option<Self> {
        let expected = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if expected == 0 || expected != bgra.len() {
            return None;
        }
        #[cfg(feature = "gpui")]
        let frame =
            gpui::ImageFrame::from_bgra(width, height, bgra, std::time::Duration::ZERO).ok()?;
        Some(Self {
            size: (width, height),
            #[cfg(feature = "gpui")]
            image: Arc::new(gpui::RenderImage::from_frames([frame])),
            #[cfg(not(feature = "gpui"))]
            bytes: bgra,
        })
    }

    pub fn pixels(&self) -> &[u8] {
        #[cfg(feature = "gpui")]
        {
            self.image.as_bytes(0).expect("窗口图块始终包含一帧")
        }
        #[cfg(not(feature = "gpui"))]
        {
            &self.bytes
        }
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }
}

impl std::fmt::Debug for WindowTile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowTile")
            .field("size", &self.size)
            .finish()
    }
}

impl verve_layout::BgraSurface for WindowTile {
    fn size(&self) -> (u32, u32) {
        self.size()
    }

    fn pixels(&self) -> &[u8] {
        self.pixels()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_tile_owns_exactly_the_supplied_bgra_allocation() {
        let bytes = vec![11, 22, 33, 44, 55, 66, 77, 88];
        let address = bytes.as_ptr();
        let tile = WindowTile::new(1, 2, bytes).unwrap();
        let surface: &dyn verve_layout::BgraSurface = &tile;
        assert_eq!(surface.size(), (1, 2));
        assert_eq!(surface.pixels().as_ptr(), address);
        assert_eq!(surface.pixels(), &[11, 22, 33, 44, 55, 66, 77, 88]);
        assert!(WindowTile::new(0, 1, vec![]).is_none());
        assert!(WindowTile::new(1, 0, vec![]).is_none());
        assert!(WindowTile::new(1, 1, vec![0; 3]).is_none());
        assert!(WindowTile::new(1, 1, vec![0; 5]).is_none());
        assert!(WindowTile::new(u32::MAX, u32::MAX, vec![0; 4]).is_none());
    }
}
