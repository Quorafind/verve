//! 内置 `<video controls>` / `<audio controls>` 播放器控制栏的共享几何与指针/键盘交互。
//!
//! [`MediaBarLayout`] 同时被 `verve-webview` 绘制层与本模块交互层使用，保证绘制图标、滑轨、
//! 滑块与鼠标点击/拖动命中区域像素级 100% 对齐。

use boa_engine::Context;

use crate::dom::{Dom, NodeId};
use crate::media::{self, MediaCommandKind};
use crate::state::shared;
use crate::{Document, Pointer, Rect};

/// 视频底部控制栏的默认高度（CSS px）。
pub const VIDEO_BAR_HEIGHT: f32 = 36.;
/// 拖动进度条/音量条时两端预留的滑块半径余量（CSS px）。
pub const MEDIA_THUMB_RADIUS: f32 = 5.;

/// 控制栏中可被指针持续拖动的滑轨类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaDragKind {
    Seek,
    Volume,
}

/// 控制栏中在 `click` 时生效的按钮类型（`mousedown` 仅按下不立即切换）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaButtonKind {
    PlayPause,
    MuteToggle,
}

/// 一次指针点击在媒体控制栏上的命中分区。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MediaBarHit {
    PlayPause,
    Seek(f64),
    MuteToggle,
    Volume(f64),
}

/// `<video controls>` / `<audio controls>` 控制栏各子区域的绝对矩形布局。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MediaBarLayout {
    pub bar: Rect,
    pub play_btn: Rect,
    pub seek_track: Rect,
    pub mute_btn: Rect,
    pub volume_track: Option<Rect>,
}

impl MediaBarLayout {
    /// 根据元素内容区域 `bounds` 与是否为 `<video>` 计算各控件矩形。
    pub fn compute(bounds: Rect, is_video: bool) -> Self {
        let bar_h = if is_video {
            VIDEO_BAR_HEIGHT.min(bounds.height)
        } else {
            bounds.height
        };
        let bar = Rect::new(
            bounds.x,
            bounds.y + (bounds.height - bar_h).max(0.),
            bounds.width,
            bar_h,
        );
        let pad = if is_video { 8. } else { 12. };
        let gap = 8.;
        let btn = (bar_h - 8.).clamp(16., 28.);
        let btn_y = bar.y + (bar.height - btn) * 0.5;
        let play_btn = Rect::new(bar.x + pad, btn_y, btn, btn);

        let show_volume = bar.width >= 200.;
        let vol_w = if show_volume { 52. } else { 0. };
        let volume_track = show_volume.then(|| {
            let vx = (bar.x + bar.width - pad - vol_w).max(play_btn.x + play_btn.width + gap);
            Rect::new(vx, bar.y, vol_w, bar.height)
        });
        let mute_right = volume_track.map_or(bar.x + bar.width - pad, |v| v.x - 6.);
        let mute_x = (mute_right - btn).max(play_btn.x + play_btn.width + 4.);
        let mute_btn = Rect::new(mute_x, btn_y, btn, btn);

        let seek_x = play_btn.x + play_btn.width + gap;
        let seek_w = (mute_btn.x - gap - seek_x).max(0.);
        let seek_track = Rect::new(seek_x, bar.y, seek_w, bar.height);

        Self {
            bar,
            play_btn,
            seek_track,
            mute_btn,
            volume_track,
        }
    }

    /// 计算指针 `(x, y)` 命中的控件区域；对 `<video controls>` 点击底部控制条上方的画面区域
    /// 同样返回 [`MediaBarHit::PlayPause`]。
    pub fn hit_test(&self, x: f32, y: f32, bounds: Rect, is_video: bool) -> Option<MediaBarHit> {
        if !bounds.contains(x, y) {
            return None;
        }
        if !self.bar.contains(x, y) {
            return is_video.then_some(MediaBarHit::PlayPause);
        }
        if self.play_btn.contains(x, y) {
            return Some(MediaBarHit::PlayPause);
        }
        if self.mute_btn.contains(x, y) {
            return Some(MediaBarHit::MuteToggle);
        }
        if let Some(vol) = self.volume_track
            && vol.contains(x, y)
        {
            return Some(MediaBarHit::Volume(track_ratio(vol, x)));
        }
        if self.seek_track.width > 0. && self.seek_track.contains(x, y) {
            return Some(MediaBarHit::Seek(track_ratio(self.seek_track, x)));
        }
        None
    }

    /// 将水平坐标 `x` 映射为进度条 `0.0..=1.0` 比例（支持拖动越出滑轨边界时自动钳制）。
    pub fn seek_ratio(&self, x: f32) -> f64 {
        track_ratio(self.seek_track, x)
    }

    /// 将水平坐标 `x` 映射为音量条 `0.0..=1.0` 比例。
    pub fn volume_ratio(&self, x: f32) -> Option<f64> {
        self.volume_track.map(|vol| track_ratio(vol, x))
    }
}

fn track_ratio(track: Rect, x: f32) -> f64 {
    let inset = MEDIA_THUMB_RADIUS.min(track.width * 0.25);
    let span = (track.width - inset * 2.).max(1.);
    f64::from(((x - track.x - inset) / span).clamp(0., 1.))
}

fn media_controls_tag(dom: &Dom, node: NodeId) -> Option<bool> {
    let found = dom.get(node)?;
    found.attr("controls")?;
    match found.tag()? {
        "video" => Some(true),
        "audio" => Some(false),
        _ => None,
    }
}

impl Document {
    /// 左键按下在 `<video controls>` / `<audio controls>` 上时处理滑轨拖动与按钮按压记录。
    ///
    /// 播放/暂停与静音按钮遵循标准浏览器语义：仅在 `mousedown` 记录按压，待未取消的 `click`
    /// 且松开仍在同一按钮区域内时才真正切换状态。
    pub(crate) fn media_pressed(
        &self,
        runtime: &mut verve::Runtime,
        target: NodeId,
        pointer: &Pointer,
    ) -> bool {
        let Some(is_video) = media_controls_tag(&self.state.borrow().dom, target) else {
            return false;
        };
        let Some(rect) = self.content_rect(target) else {
            return false;
        };
        let layout = MediaBarLayout::compute(rect, is_video);
        let Some(hit) = layout.hit_test(pointer.x, pointer.y, rect, is_video) else {
            return false;
        };
        let cx = runtime.context();
        match hit {
            MediaBarHit::PlayPause => {
                self.view.borrow_mut().drag.media_button =
                    Some((target, MediaButtonKind::PlayPause));
                return true;
            }
            MediaBarHit::MuteToggle => {
                self.view.borrow_mut().drag.media_button =
                    Some((target, MediaButtonKind::MuteToggle));
                return true;
            }
            MediaBarHit::Seek(ratio) => {
                self.view.borrow_mut().drag.media = Some((target, MediaDragKind::Seek));
                seek_to_ratio(cx, target, ratio);
            }
            MediaBarHit::Volume(ratio) => {
                self.view.borrow_mut().drag.media = Some((target, MediaDragKind::Volume));
                set_volume_level(cx, target, ratio);
            }
        }
        runtime.run_microtasks();
        true
    }

    /// 在未取消的左键 `click` 后执行内置播放/暂停或静音按钮的默认激活行为。
    pub(crate) fn media_clicked(
        &self,
        runtime: &mut verve::Runtime,
        clicked: NodeId,
        pressed: (NodeId, MediaButtonKind),
        pointer: &Pointer,
    ) {
        let (node, button) = pressed;
        if clicked != node {
            return;
        }
        let Some(is_video) = media_controls_tag(&self.state.borrow().dom, node) else {
            return;
        };
        let Some(rect) = self.content_rect(node) else {
            return;
        };
        let layout = MediaBarLayout::compute(rect, is_video);
        let Some(hit) = layout.hit_test(pointer.x, pointer.y, rect, is_video) else {
            return;
        };
        let cx = runtime.context();
        match (button, hit) {
            (MediaButtonKind::PlayPause, MediaBarHit::PlayPause) => toggle_play_pause(cx, node),
            (MediaButtonKind::MuteToggle, MediaBarHit::MuteToggle) => toggle_muted(cx, node),
            _ => return,
        }
        runtime.run_microtasks();
    }

    /// 按住左键拖动媒体控制栏的进度条或音量条。
    pub(crate) fn media_moved(&self, runtime: &mut verve::Runtime, pointer: &Pointer) -> bool {
        let Some((node, kind)) = self.view.borrow().drag.media else {
            return false;
        };
        if pointer.buttons & 1 == 0 {
            return false;
        }
        let Some(is_video) = media_controls_tag(&self.state.borrow().dom, node) else {
            return false;
        };
        let Some(rect) = self.content_rect(node) else {
            return true;
        };
        let layout = MediaBarLayout::compute(rect, is_video);
        let cx = runtime.context();
        match kind {
            MediaDragKind::Seek => seek_to_ratio(cx, node, layout.seek_ratio(pointer.x)),
            MediaDragKind::Volume => {
                if let Some(ratio) = layout.volume_ratio(pointer.x) {
                    set_volume_level(cx, node, ratio);
                }
            }
        }
        runtime.run_microtasks();
        true
    }

    /// 释放正在拖动的媒体滑轨。
    pub(crate) fn media_released(&self) {
        self.view.borrow_mut().drag.media = None;
    }

    /// 判断节点是否为带 `controls` 属性的 `<video>` / `<audio>`。
    pub(crate) fn is_media_controls(&self, node: NodeId) -> bool {
        media_controls_tag(&self.state.borrow().dom, node).is_some()
    }

    /// 聚焦 `<video controls>` / `<audio controls>` 时的标准键盘快捷键处理。
    pub(crate) fn media_key(
        &self,
        runtime: &mut verve::Runtime,
        target: NodeId,
        key: &str,
        modifiers: crate::Modifiers,
    ) -> bool {
        if !self.is_media_controls(target) {
            return false;
        }
        // 不吞掉任何带 Ctrl / Alt / Meta 修饰的组合键（如 Alt+ArrowLeft 浏览器后退）。
        if modifiers.ctrl || modifiers.alt || modifiers.meta {
            return false;
        }
        if modifiers.shift && !matches!(key, "K" | "M") {
            return false;
        }
        let cx = runtime.context();
        match key {
            " " | "k" | "K" => toggle_play_pause(cx, target),
            "m" | "M" => toggle_muted(cx, target),
            "ArrowLeft" => step_time(cx, target, -5.),
            "ArrowRight" => step_time(cx, target, 5.),
            "Home" => seek_to_time(cx, target, 0.),
            "End" => seek_to_ratio(cx, target, 1.),
            "ArrowUp" => step_volume(cx, target, 0.1),
            "ArrowDown" => step_volume(cx, target, -0.1),
            _ => return false,
        }
        runtime.run_microtasks();
        true
    }
}

fn toggle_play_pause(context: &mut Context, node: NodeId) {
    if media::ensure(context, node).is_err() {
        return;
    }
    let paused = {
        let state = shared(context);
        let state = state.borrow();
        state
            .media
            .records
            .get(&node)
            .is_none_or(|r| r.data.pending_paused.unwrap_or(r.data.paused))
    };
    if paused {
        let _ = media::play(context, node);
    } else {
        let _ = media::pause(context, node);
    }
}

fn toggle_muted(context: &mut Context, node: NodeId) {
    if media::ensure(context, node).is_err() {
        return;
    }
    let next = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let Some(rec) = state.media.records.get_mut(&node) else {
            return;
        };
        rec.muted_override = true;
        rec.data.settings.muted = !rec.data.settings.muted;
        rec.data.settings.muted
    };
    media::queue_setting(context, node, MediaCommandKind::SetMuted { muted: next });
    let _ = media::fire(context, node, "volumechange");
}

fn set_volume_level(context: &mut Context, node: NodeId, level: f64) {
    if media::ensure(context, node).is_err() {
        return;
    }
    let clamped = level.clamp(0., 1.);
    let unmute = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let Some(rec) = state.media.records.get_mut(&node) else {
            return;
        };
        let changed = (rec.data.settings.volume - clamped).abs() > 1e-4;
        let should_unmute = clamped > 0. && rec.data.settings.muted;
        if !changed && !should_unmute {
            return;
        }
        rec.data.settings.volume = clamped;
        if should_unmute {
            rec.muted_override = true;
            rec.data.settings.muted = false;
        }
        should_unmute
    };
    media::queue_setting(
        context,
        node,
        MediaCommandKind::SetVolume { volume: clamped },
    );
    if unmute {
        media::queue_setting(context, node, MediaCommandKind::SetMuted { muted: false });
    }
    let _ = media::fire(context, node, "volumechange");
}

fn step_volume(context: &mut Context, node: NodeId, delta: f64) {
    if media::ensure(context, node).is_err() {
        return;
    }
    let current = {
        let state = shared(context);
        let state = state.borrow();
        state
            .media
            .records
            .get(&node)
            .map_or(1., |r| r.data.settings.volume)
    };
    set_volume_level(context, node, current + delta);
}

fn seek_to_ratio(context: &mut Context, node: NodeId, ratio: f64) {
    if media::ensure(context, node).is_err() {
        return;
    }
    let duration = {
        let state = shared(context);
        let state = state.borrow();
        state
            .media
            .records
            .get(&node)
            .and_then(|r| r.data.duration)
            .filter(|d| d.is_finite() && *d > 0.)
    };
    if let Some(dur) = duration {
        let _ = media::seek(context, node, (ratio.clamp(0., 1.) * dur).clamp(0., dur));
    }
}

fn seek_to_time(context: &mut Context, node: NodeId, target: f64) {
    if media::ensure(context, node).is_err() {
        return;
    }
    let _ = media::seek(context, node, target.max(0.));
}

fn step_time(context: &mut Context, node: NodeId, delta: f64) {
    if media::ensure(context, node).is_err() {
        return;
    }
    let (now, dur) = {
        let state = shared(context);
        let state = state.borrow();
        let Some(rec) = state.media.records.get(&node) else {
            return;
        };
        (
            rec.data.pending_seek_time.unwrap_or(rec.data.current_time),
            rec.data.duration.unwrap_or(f64::INFINITY),
        )
    };
    let next = (now + delta).clamp(0., dur);
    let _ = media::seek(context, node, next);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_bar_layout_splits_wide_and_narrow_players_cleanly() {
        let wide = MediaBarLayout::compute(Rect::new(10., 20., 300., 150.), true);
        assert_eq!(wide.bar.y, 170. - VIDEO_BAR_HEIGHT);
        assert!(wide.volume_track.is_some());
        assert!(wide.seek_track.width > 80.);
        // Clicking the video surface above the bar toggles play/pause.
        assert_eq!(
            wide.hit_test(100., 50., Rect::new(10., 20., 300., 150.), true),
            Some(MediaBarHit::PlayPause)
        );
        // Clicking play button hits PlayPause.
        assert_eq!(
            wide.hit_test(
                wide.play_btn.x + 4.,
                wide.play_btn.y + 4.,
                Rect::new(10., 20., 300., 150.),
                true
            ),
            Some(MediaBarHit::PlayPause)
        );
        // Narrow bar drops the volume slider so the seek bar stays usable.
        let narrow = MediaBarLayout::compute(Rect::new(0., 0., 140., 54.), false);
        assert!(narrow.volume_track.is_none());
        assert!(narrow.seek_track.width > 30.);
    }
}
