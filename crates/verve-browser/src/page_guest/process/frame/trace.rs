//! 仅诊断共享编码阶段。日志不含页面内容，计时不含写日志或发送 IPC。
use std::io::{self, Write};
use std::sync::LazyLock;
use std::time::Instant;

use super::{DisplayList, Grid};

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("VERVE_FRAME_TRACE").is_some_and(|v| v == "1"));

pub(super) struct Trace {
    start: Instant,
    last: Instant,
    pub commands: usize,
    pub capacity: usize,
    pub cached: bool,
    pub refresh: bool,
    pub new_images: bool,
    pub force: bool,
    pub svg_replaced: bool,
    pub underlay_hit: bool,
    pub size: (u32, u32),
    pub project_us: u128,
    pub hits_us: u128,
    pub damage_us: u128,
    pub raster_us: u128,
    pub tile_us: u128,
    pub projection_us: u128,
}

impl Trace {
    pub fn start() -> Option<Self> {
        ENABLED.then(|| {
            let now = Instant::now();
            Self {
                start: now,
                last: now,
                commands: 0,
                capacity: 0,
                cached: false,
                refresh: false,
                new_images: false,
                force: false,
                svg_replaced: false,
                underlay_hit: false,
                size: (0, 0),
                project_us: 0,
                hits_us: 0,
                damage_us: 0,
                raster_us: 0,
                tile_us: 0,
                projection_us: 0,
            }
        })
    }

    pub fn lap(&mut self) -> u128 {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last).as_micros();
        self.last = now;
        elapsed
    }

    pub fn report(&self, list: &DisplayList, grid: Grid, full: bool, tiles: usize, hits: bool) {
        let total = self.start.elapsed().as_micros();
        // 只借用旧命令时无法从切片得知容量，此时 capacity 记 0。
        let line = format!(
            "verve_frame pid={} revision={} raw={} commands={} capacity={} cached={} \
             refresh={} full={} new_images={} force={} svg_replaced={} underlay_hit={} damage_w={} damage_h={} \
             grid_w={} grid_h={} tiles={} hits_changed={} project_us={} hits_us={} \
             damage_us={} raster_us={} tile_us={} projection_us={} total_us={total}\n",
            std::process::id(),
            list.revision,
            list.items.len(),
            self.commands,
            self.capacity,
            self.cached as u8,
            self.refresh as u8,
            full as u8,
            self.new_images as u8,
            self.force as u8,
            self.svg_replaced as u8,
            self.underlay_hit as u8,
            self.size.0,
            self.size.1,
            grid.width,
            grid.height,
            tiles,
            hits as u8,
            self.project_us,
            self.hits_us,
            self.damage_us,
            self.raster_us,
            self.tile_us,
            self.projection_us,
        );
        let _ = io::stderr().write_all(line.as_bytes());
    }
}

/// 只记录首段差异的图元种类及几何信息，不写文字、URL、图像或脚本内容。
pub(super) fn empty_redraw(
    old: &[verve_webview::plan::Command],
    new: &[verve_webview::plan::Command],
    revision: u64,
) {
    use std::fmt::Write as _;
    use verve_webview::plan::{Shape, paint_steps};

    let first = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[first..]
        .iter()
        .rev()
        .zip(new[first..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let mut line = format!(
        "verve_diff pid={} revision={revision} first={first} tail={tail}",
        std::process::id()
    );
    for (tag, items) in [("old", old), ("new", new)] {
        let _ = write!(line, " {tag}={}", items.len());
        if first + tail == items.len() {
            continue;
        }
        if let Some(step) = paint_steps(items).find(|s| s.prior.len() + s.commands.len() > first) {
            let _ = write!(line, ":{}+{}", step.prior.len(), step.commands.len());
            for cmd in step.commands.iter().take(8) {
                match &cmd.shape {
                    Shape::TransformBegin(m) => {
                        let _ = write!(line, " xf={m:?}");
                    }
                    Shape::OpacityBegin(alpha) => {
                        let _ = write!(line, " opacity={alpha}");
                    }
                    Shape::Glyphs { bounds, origin, .. } => {
                        let _ = write!(line, " glyph={bounds:?}@{origin:?}");
                    }
                    Shape::Picture {
                        bounds, visible, ..
                    } => {
                        let _ = write!(line, " picture={bounds:?}@{visible:?}");
                    }
                    Shape::Fill { bounds, .. } => {
                        let _ = write!(line, " fill={bounds:?}");
                    }
                    Shape::RoundedClipBegin { bounds, .. } => {
                        let _ = write!(line, " rounded={bounds:?}");
                    }
                    shape => {
                        let _ = write!(line, " kind={:?}", std::mem::discriminant(shape));
                    }
                }
                if let Some(clip) = cmd.clip {
                    let _ = write!(line, " clip={clip:?}");
                }
            }
        }
    }
    line.push('\n');
    let _ = io::stderr().write_all(line.as_bytes());
}
