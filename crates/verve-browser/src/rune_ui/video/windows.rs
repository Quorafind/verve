//! 共享纹理由媒体线程创建。这里只借用 NT 句柄，D3D12 负责持有打开后的引用。
use std::sync::Arc;

use rune::gpu::win_com::ID3D12Fence;
use rune::native_surface::windows::SharedTexture;
use rune::native_surface::{ColorInfo, Format, Matrix, NativeSurface, Orient, ProducerFence};
use verve_browser::rune_video_interop::{completed_value, open_nv12};
use verve_page::media::SharedVideoFrame;

use super::trace;

#[derive(Default)]
pub(super) struct Texture {
    pub(super) frame: Option<Arc<SharedVideoFrame>>,
    trace_release: Option<(ID3D12Fence, u64, u64)>,
    fallback_requested: bool,
}

impl Texture {
    pub(super) fn check_presentation(&mut self, surface: &NativeSurface, gpu: bool) {
        // push_shared 的实际导入发生在绘制阶段。静态内容没有下一帧来报告异步错误。
        if let Some(frame) = &self.frame
            && !self.fallback_requested
            && (!gpu || surface.last_error().is_some())
        {
            self.fallback_requested = true;
            frame.disable();
            if trace() {
                eprintln!(
                    "[rune-video] fallback seq={} gpu={gpu} error={:?}",
                    frame.seq,
                    surface.last_error()
                );
            }
        }
    }

    pub(super) fn replace(
        &mut self,
        surface: &NativeSurface,
        frame: Arc<SharedVideoFrame>,
    ) -> Result<(), String> {
        let seq = frame.seq;
        let value = frame.ready_value();
        if frame.is_nv12() && rune::native_surface::windows::presenting_device().is_some() {
            let planes = open_nv12(&frame)?;
            if trace() {
                self.trace_release = Some((planes.fences.release.clone(), value, seq));
            }
            surface.push_decoded(
                planes,
                value,
                seq,
                Format::Nv12Video,
                ColorInfo {
                    matrix: if frame.bt601 {
                        Matrix::Bt601
                    } else {
                        Matrix::Bt709
                    },
                    ..ColorInfo::default()
                },
                Orient::UP,
            );
            if trace() {
                eprintln!("[rune-video] nv12 seq={seq} value={value}");
            }
        } else {
            let texture = SharedTexture::from_nt_handle(
                frame
                    .texture_handle()
                    .try_clone_to_owned()
                    .map_err(|e| e.to_string())?,
                frame.width,
                frame.height,
                if frame.is_nv12() {
                    Format::Nv12Video
                } else {
                    Format::Bgra
                },
            )?;
            let ready = ProducerFence::from_d3d12_handle(
                frame
                    .ready_handle()
                    .try_clone_to_owned()
                    .map_err(|e| e.to_string())?,
                value,
            )?;
            let lease = frame.clone();
            // 即便该节点已换帧，Rune 完成 GPU 复制前仍需保留生产者的纹理。
            surface.push_shared(
                texture.with_producer_fence(ready).on_release(move || {
                    drop(lease);
                    if trace() {
                        eprintln!("[rune-video] shared-release seq={seq}");
                    }
                }),
                seq,
            )?;
            if trace() {
                eprintln!("[rune-video] shared-copy seq={seq} value={value}");
            }
        }
        self.frame = Some(frame);
        Ok(())
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        if let Some((fence, value, seq)) = &self.trace_release
            && let Some(completed) = completed_value(fence).filter(|c| *c >= *value)
        {
            eprintln!("[rune-video] release seq={seq} value={value} completed={completed}");
        }
    }
}
