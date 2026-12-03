//! 不支持音视频解码的降级后端：所有 `Load` 回报 `MEDIA_ERR_SRC_NOT_SUPPORTED (4)`，
//! 所有 `Play` 回报 `CommandFailed`，确保无解码后端时页面状态与 Promise 严格按规范 settle。

use std::sync::Arc;

use verve_dom::NodeId;

use super::{
    CanPlay, MediaBackend, MediaByteSource, MediaCommand, MediaCommandKind, MediaTypeCheck,
    MediaUpdate,
};

/// 降级媒体后端（亦用于缺少 `mfplat.dll` 的 Windows N/KN 或未启用 `media` feature 的构建）。
#[derive(Default)]
pub struct UnsupportedMedia {
    pending: Vec<(NodeId, u64, MediaUpdate)>,
}

impl UnsupportedMedia {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MediaBackend for UnsupportedMedia {
    fn can_play_type(&self, _mime: &str) -> CanPlay {
        CanPlay::No
    }

    fn capability_checker(&self) -> MediaTypeCheck {
        Arc::new(|_| CanPlay::No)
    }

    fn submit(&mut self, command: MediaCommand, _source: Option<MediaByteSource>) {
        let update = match command.kind {
            MediaCommandKind::Load { .. } | MediaCommandKind::LoadMse { .. } => {
                Some(MediaUpdate::Error {
                    code: 4,
                    message: "MEDIA_ELEMENT_ERROR: Format error".into(),
                })
            }
            MediaCommandKind::MseAppendBuffer {
                source_id,
                buffer_id,
                ..
            }
            | MediaCommandKind::MseRemoveRange {
                source_id,
                buffer_id,
                ..
            } => Some(MediaUpdate::MseBufferError {
                source_id,
                buffer_id,
                request_id: command.request_id,
                kind: verve_dom::MseErrorKind::NotSupported,
                message: "MSE is not supported by this backend".into(),
            }),
            MediaCommandKind::Play => Some(MediaUpdate::CommandFailed {
                request_id: command.request_id,
                // 对齐 Electron 39.8.10 实测错误文本。
                message: "Failed to load because no supported source was found.".into(),
            }),
            _ => None,
        };
        if let Some(update) = update {
            self.pending
                .push((command.node, command.generation, update));
        }
    }

    fn poll_updates(&mut self) -> Vec<(NodeId, u64, MediaUpdate)> {
        std::mem::take(&mut self.pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_dom::MediaSettings;

    fn cmd(kind: MediaCommandKind) -> MediaCommand {
        MediaCommand {
            node: 3,
            generation: 1,
            request_id: 9,
            kind,
        }
    }

    #[test]
    fn load_fails_with_code_four_and_play_is_refused() {
        let mut backend = UnsupportedMedia::new();
        assert_eq!(backend.can_play_type("video/mp4"), CanPlay::No);
        backend.submit(
            cmd(MediaCommandKind::Load {
                src: "a.mp4".into(),
                settings: MediaSettings::default(),
            }),
            None,
        );
        let updates = backend.poll_updates();
        assert!(matches!(
            updates.as_slice(),
            [(3, 1, MediaUpdate::Error { code: 4, .. })]
        ));
        backend.submit(cmd(MediaCommandKind::Play), None);
        let updates = backend.poll_updates();
        assert!(matches!(
            updates.as_slice(),
            [(3, 1, MediaUpdate::CommandFailed { request_id: 9, .. })]
        ));
        backend.submit(cmd(MediaCommandKind::Dispose), None);
        assert!(backend.poll_updates().is_empty());
    }
}
