//! GPUI 直出只把图像标识交给窗口，实际像素由 DirectX 图集从解码纹理读取。

use super::{Picture, VideoSample, video_picture};
use gpui::RenderImage;
use std::sync::Arc;

pub(super) struct VideoPicture {
    pub(super) image: Picture,
    #[cfg(all(windows, feature = "gpu-video"))]
    pub(super) shared: Option<std::rc::Rc<windows::Lease>>,
}

impl VideoPicture {
    pub(super) fn new(sample: VideoSample) -> Option<Self> {
        #[cfg(all(windows, feature = "gpu-video"))]
        if let VideoSample::Texture(frame) = &sample {
            // 透明标记使用 GPUI 自己分配的图片 ID。在不支持该扩展的平台上
            // 它不会遮挡页面，之后仍可绘制原始 BGRA 帧。
            let marker = RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(1, 1))]);
            let mut value = Self::image(marker);
            value.shared = Some(std::rc::Rc::new(windows::Lease::new(Arc::clone(frame))));
            return Some(value);
        }
        Some(Self::image(video_picture(sample.into_cpu()?)?))
    }

    fn image(plain: RenderImage) -> Self {
        Self {
            image: Picture {
                plain: Arc::new(plain),
                faded: None,
                drawn: false,
                idle: 0,
            },
            #[cfg(all(windows, feature = "gpu-video"))]
            shared: None,
        }
    }
}

#[cfg(all(windows, feature = "gpu-video"))]
pub(super) mod windows {
    use std::cell::Cell;
    use std::os::windows::io::BorrowedHandle;
    use std::sync::Arc;

    use gpui::{Bounds, Corners, Pixels, Window};
    use gpui_renderer_d3d11::video::{self, SharedVideo};
    use verve_dom::NodeId;
    use verve_page::media::SharedVideoFrame;

    use crate::pictures::Pictures;

    pub(in crate::pictures) struct Lease(pub(in crate::pictures) Arc<SharedVideoFrame>, Cell<bool>);

    impl Lease {
        pub(super) fn new(frame: Arc<SharedVideoFrame>) -> Self {
            Self(frame, Cell::new(false))
        }
    }

    impl SharedVideo for Lease {
        fn seq(&self) -> u64 {
            self.0.seq
        }
        fn size(&self) -> (u32, u32) {
            (self.0.width, self.0.height)
        }
        fn format(&self) -> video::Format {
            if self.0.is_nv12() {
                video::Format::Nv12 {
                    bt601: self.0.bt601,
                }
            } else {
                video::Format::Bgra
            }
        }
        fn texture_handle(&self) -> BorrowedHandle<'_> {
            self.0.texture_handle()
        }
        fn ready_handle(&self) -> BorrowedHandle<'_> {
            self.0.ready_handle()
        }
        fn release_handle(&self) -> BorrowedHandle<'_> {
            self.0.release_handle()
        }
        fn ready_value(&self) -> u64 {
            self.0.ready_value()
        }
        fn reserve_release(&self) -> u64 {
            self.0.reserve_release()
        }
        fn disable(&self) {
            self.1.set(true);
            self.0.disable();
        }
    }

    impl Pictures {
        pub(crate) fn paint_shared_video(
            &mut self,
            node: NodeId,
            window: &mut Window,
            visible: Bounds<Pixels>,
            bounds: Bounds<Pixels>,
            radii: Corners<Pixels>,
            alpha: f32,
        ) -> bool {
            let Some(picture) = self.video_for_node(node) else {
                return false;
            };
            let Some(frame) = &picture.shared else {
                return false;
            };
            if frame.1.get() {
                return false;
            }
            if alpha <= 0.
                || visible
                    .intersect(&bounds)
                    .intersect(&window.content_mask().bounds)
                    .is_empty()
            {
                return true;
            }
            picture.image.drawn = true;
            video::paint(
                window,
                visible,
                bounds,
                radii,
                alpha,
                Arc::clone(&picture.image.plain),
                frame.clone(),
            )
        }
    }
}
