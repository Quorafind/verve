//! 快照的图片与几何使用同一份绘制清单及滚动偏移，均以视口 CSS 像素为单位。

use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use serde::Serialize;
use verve_layout::ImageTable;
use verve_page::VideoFrameTable;
use verve_webview::screenshot::{self, GlyphRaster};

use super::{Timeline, Visit, VisitKind, create_private_dir, private_file};
use crate::geometry::Frame;

/// 仅在用户请求保存时持有当前帧。后台读取期间页面可以继续滚动或导航。
pub struct SnapshotFrame {
    frame: Frame,
    images: Arc<ImageTable>,
    videos: Arc<VideoFrameTable>,
    glyphs: Box<dyn GlyphRaster + Send>,
}

impl SnapshotFrame {
    /// 宿主提供同帧图像、视频和可在后台使用的字形栅格器。栅格器必须能解析
    /// 此帧布局测量时使用的字体编号，避免在保存时重新选取字体。
    pub fn new(
        frame: Frame,
        images: Arc<ImageTable>,
        videos: Arc<VideoFrameTable>,
        glyphs: impl GlyphRaster + Send + 'static,
    ) -> Self {
        Self {
            frame,
            images,
            videos,
            glyphs: Box::new(glyphs),
        }
    }

    /// Renders the frozen viewport into an encoded PNG byte buffer.
    pub fn render_png(&self) -> io::Result<Vec<u8>> {
        let pixmap = self.render_pixmap()?;
        screenshot::encode_png(pixmap).map_err(io::Error::other)
    }

    /// Renders the frozen viewport into PNG bytes plus raw RGBA dimensions and pixels
    /// (for platforms whose clipboard benefits from both PNG and DIB/bitmap formats).
    pub fn render_png_and_rgba(&self) -> io::Result<(Vec<u8>, u32, u32, Vec<u8>)> {
        let pixmap = self.render_pixmap()?;
        let width = pixmap.width();
        let height = pixmap.height();
        let rgba = pixmap.data().to_vec();
        let png = screenshot::encode_png(pixmap).map_err(io::Error::other)?;
        Ok((png, width, height, rgba))
    }

    fn render_pixmap(&self) -> io::Result<tiny_skia::Pixmap> {
        let [w, h] = self.frame.page.viewport.map(|v| v.round() as u32);
        if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 64 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid snapshot size",
            ));
        }
        screenshot::render_with_text(
            &self.frame.page.list,
            &self.images,
            &self.videos,
            (w, h),
            Some([1.; 4]),
            &|_| None,
            self.glyphs.as_ref(),
        )
        .ok_or_else(|| io::Error::other("Cannot render snapshot"))
    }
}

impl Timeline {
    /// 保存视口 PNG、元素几何和访问上下文。只有全部写入后才添加可检索的快照记录。
    pub fn save_snapshot(&self, visit: Visit, snapshot: SnapshotFrame) -> io::Result<Visit> {
        let png = snapshot.render_png()?;
        self.write_snapshot(visit, &png, &snapshot.frame.geometry())
    }

    pub(super) fn write_snapshot(
        &self,
        mut visit: Visit,
        png: &[u8],
        elements: &impl Serialize,
    ) -> io::Result<Visit> {
        let parent = self.profile_dir(visit.profile, true)?;
        create_private_dir(&parent)?;
        let (id, dir) = reserve_snapshot(&parent, visit.unix_ms)?;
        visit.kind = VisitKind::Snapshot;
        visit.snapshot = Some(id);
        let mut picture = private_file().create_new(true).open(dir.join("page.png"))?;
        picture.write_all(png)?;
        picture.sync_all()?;
        write_json(&dir.join("elements.json"), elements)?;
        write_json(&dir.join("visit.json"), &visit)?;
        self.append(&visit)?;
        Ok(visit)
    }

    /// 日志可能经外部修改。仅接受本地生成的十六进制标识，禁止跨目录访问。
    pub fn snapshot_path(&self, visit: &Visit) -> io::Result<PathBuf> {
        let id = visit
            .snapshot
            .as_ref()
            .filter(|_| visit.valid_snapshot())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid snapshot id"))?;
        Ok(self
            .profile_dir(visit.profile, true)?
            .join(id)
            .join("page.png"))
    }
}

fn reserve_snapshot(parent: &Path, unix_ms: u64) -> io::Result<(String, PathBuf)> {
    static SEQUENCE: AtomicU32 = AtomicU32::new(0);
    loop {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let id = format!("{unix_ms:016x}{:08x}{sequence:08x}", std::process::id());
        let dir = parent.join(&id);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut writer = BufWriter::new(private_file().create_new(true).open(path)?);
    serde_json::to_writer(&mut writer, value)?;
    writer.flush()?;
    writer.get_ref().sync_all()
}
