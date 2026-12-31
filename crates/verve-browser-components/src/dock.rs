//! macOS 程序坞里的应用图标：角标、进度条、换图标和跳动。
//!
//! 浏览器的 GPUI、Rune 两个前端和 Electron 的窗口层共用。AppKit 只允许主线程操作图标，
//! 在其他线程调用这里的函数什么也不做。

use objc2::rc::Retained;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSBezierPath, NSColor, NSDockTile, NSImage, NSImageView,
    NSRequestUserAttentionType, NSView,
};
use objc2_foundation::{
    NSData, NSDistributedNotificationCenter, NSPoint, NSRect, NSSize, NSString, ns_string,
};

/// 图标上的进度。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Progress {
    /// 不显示进度条。
    None,
    /// 完成的比例，0 到 1。
    Part(f64),
    /// 正在进行，但不知道总量。
    Unknown,
}

impl Progress {
    /// `done` 占 `total` 的比例；总量未知或为零时是 [`Progress::Unknown`]。
    pub fn of(done: u64, total: Option<u64>) -> Self {
        match total {
            Some(total) if total > 0 => Self::Part((done as f64 / total as f64).clamp(0., 1.)),
            _ => Self::Unknown,
        }
    }
}

/// 进度条在图标里的位置，以图标左下角为原点。
fn bar(tile: NSSize) -> NSRect {
    let (height, inset) = (tile.height * 0.11, tile.width * 0.08);
    let size = NSSize::new(tile.width - 2. * inset, height);
    NSRect::new(NSPoint::new(inset, tile.height * 0.06), size)
}

/// 进度条里填满的部分。长度未知时填满整条，由更浅的颜色区分。
fn filled(bar: NSRect, progress: Progress) -> NSRect {
    let part = match progress {
        Progress::None => 0.,
        Progress::Part(part) => part.clamp(0., 1.),
        Progress::Unknown => 1.,
    };
    let edge = bar.size.height * 0.16;
    let height = bar.size.height - 2. * edge;
    // 刚开始时也留一个圆点，让人看出进度条已经有了。
    let width = ((bar.size.width - 2. * edge) * part).max(height);
    NSRect::new(
        NSPoint::new(bar.origin.x + edge, bar.origin.y + edge),
        NSSize::new(width, height),
    )
}

define_class!(
    /// 画在图标上的进度条。
    // SAFETY: `NSView` 没有对子类的额外要求，这个类也没有 `Drop`。
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Progress]
    struct Bar;

    impl Bar {
        // SAFETY: 签名与 `NSView` 的 `drawRect:` 一致。
        #[unsafe(method(drawRect:))]
        fn draw(&self, _: NSRect) {
            let progress = *self.ivars();
            let bar = bar(self.bounds().size);
            let pill = |area: NSRect| {
                let radius = area.size.height / 2.;
                NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(area, radius, radius)
            };
            NSColor::colorWithSRGBRed_green_blue_alpha(0., 0., 0., 0.55).setFill();
            pill(bar).fill();
            let alpha = if progress == Progress::Unknown { 0.55 } else { 0.95 };
            NSColor::colorWithSRGBRed_green_blue_alpha(1., 1., 1., alpha).setFill();
            pill(filled(bar, progress)).fill();
        }
    }
);

fn tile() -> Option<(
    MainThreadMarker,
    Retained<NSApplication>,
    Retained<NSDockTile>,
)> {
    let main = MainThreadMarker::new()?;
    let app = NSApplication::sharedApplication(main);
    let tile = app.dockTile();
    Some((main, app, tile))
}

/// 在图标上显示进度条，或者去掉它。
pub fn set_progress(progress: Progress) {
    let Some((main, app, tile)) = tile() else {
        return;
    };
    if progress == Progress::None {
        tile.setContentView(None);
    } else {
        let area = NSRect::new(NSPoint::new(0., 0.), tile.size());
        let icon = NSImageView::initWithFrame(NSImageView::alloc(main), area);
        icon.setImage(app.applicationIconImage().as_deref());
        let bar = Bar::alloc(main).set_ivars(progress);
        // SAFETY: `initWithFrame:` 是 `NSView` 的指定初始化方法，参数是一个矩形。
        let bar: Retained<Bar> = unsafe { msg_send![super(bar), initWithFrame: area] };
        icon.addSubview(&bar);
        tile.setContentView(Some(&icon));
    }
    tile.display();
}

/// 图标右上角的文字；空文字去掉角标。
pub fn set_badge(text: &str) {
    if let Some((_, _, tile)) = tile() {
        let label = (!text.is_empty()).then(|| NSString::from_str(text));
        tile.setBadgeLabel(label.as_deref());
    }
}

/// 换成 PNG 图片 `png`；`None` 恢复应用自己的图标。不是图片时保持原样，回答 `false`。
pub fn set_icon(png: Option<&[u8]>) -> bool {
    let Some((_, app, _)) = tile() else {
        return false;
    };
    let image = match png {
        None => None,
        Some(bytes) => {
            let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(bytes));
            if image.is_none() {
                return false;
            }
            image
        }
    };
    // SAFETY: 空值恢复应用包里的图标，AppKit 的文档允许这样做。
    unsafe { app.setApplicationIconImage(image.as_deref()) };
    true
}

/// 让图标跳动，直到应用回到前台；`critical` 为假时只跳一次。回答可以用来取消的编号。
pub fn bounce(critical: bool) -> Option<isize> {
    let (_, app, _) = tile()?;
    let kind = if critical {
        NSRequestUserAttentionType::CriticalRequest
    } else {
        NSRequestUserAttentionType::InformationalRequest
    };
    Some(app.requestUserAttention(kind))
}

/// 取消 [`bounce`] 的跳动。
pub fn cancel_bounce(request: isize) {
    if let Some((_, app, _)) = tile() {
        app.cancelUserAttentionRequest(request);
    }
}

/// `path` 处的文件下载完了。它在程序坞的“下载”文件夹里时，那个图标会跳一下。
pub fn download_finished(path: &str) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    let name = ns_string!("com.apple.DownloadFileFinished");
    let path = NSString::from_str(path);
    let center = NSDistributedNotificationCenter::defaultCenter();
    // SAFETY: 名称和对象都是字符串，没有附带其他内容。
    unsafe { center.postNotificationName_object(name, Some(&path)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bar_fills_with_the_part_that_is_done() {
        assert_eq!(Progress::of(1, Some(4)), Progress::Part(0.25));
        assert_eq!(Progress::of(9, Some(4)), Progress::Part(1.));
        assert_eq!(Progress::of(9, Some(0)), Progress::Unknown);
        assert_eq!(Progress::of(9, None), Progress::Unknown);

        let whole = bar(NSSize::new(128., 128.));
        let width = |progress| filled(whole, progress).size.width;
        assert_eq!(width(Progress::Unknown), width(Progress::Part(1.)));
        assert!((width(Progress::Part(0.5)) * 2. - width(Progress::Part(1.))).abs() < 1e-9);
        // 开头是一个圆点，不是一条看不见的线。
        let start = filled(whole, Progress::Part(0.));
        assert_eq!(start.size.width, start.size.height);
        assert!(whole.size.width > filled(whole, Progress::Part(1.)).size.width);
    }

    #[test]
    fn another_thread_leaves_the_icon_alone() {
        let asked = std::thread::spawn(|| {
            set_badge("9");
            set_progress(Progress::Unknown);
            download_finished("/tmp/a");
            (set_icon(None), bounce(true))
        });
        assert_eq!(asked.join().ok(), Some((false, None)));
    }
}
