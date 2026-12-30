//! The shell's side of the Hub: messages to and from it, the displays it reported and the colour
//! scheme the pages are told.

use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use super::{Hub, lock};
use crate::ids::ContentsId;
use crate::msg::{AppEvent, Display, FromShell, ThemeSource, ToRendererInput, ToShell};
use crate::pixels::NativeImage;

/// Logical-pixel capture rectangle for `webContents.capturePage([rect])`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

type CaptureCallback = Box<dyn FnOnce(Option<NativeImage>) + Send>;

/// 截图只应答一次。窗口关闭、入队失败或接收端退出时，丢弃即返回空图。
pub struct CaptureReply(Option<CaptureCallback>);

impl CaptureReply {
    /// 将像素交回主进程线程，窗口线程不接触 JS 对象。
    pub fn send(mut self, image: Option<NativeImage>) {
        if let Some(done) = self.0.take() {
            done(image);
        }
    }
}

impl Drop for CaptureReply {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() {
            done(None);
        }
    }
}

/// How long what needs the shell waits for a starting one to be up.
const SHELL_WAIT: Duration = Duration::from_secs(5);

/// The colour scheme the pages are told: the system's, unless `nativeTheme.themeSource` forces one.
pub(super) struct Theme {
    system_dark: bool,
    source: ThemeSource,
}

impl Theme {
    pub(super) fn new(system_dark: bool) -> Self {
        Self {
            system_dark,
            source: ThemeSource::System,
        }
    }

    /// The system's theme changed to `dark`.
    pub(super) fn set_system(&mut self, dark: bool) {
        self.system_dark = dark;
    }

    pub(super) fn dark(&self) -> bool {
        match self.source {
            ThemeSource::System => self.system_dark,
            ThemeSource::Light => false,
            ThemeSource::Dark => true,
        }
    }
}

/// The shell's end of the Hub: what the OS thread does with what the main process asks of it.
pub trait ShellPort: Send + Sync {
    /// Cargo 可能只为底层 Electron 合并特性，组件能力由实际窗口宿主声明。
    fn supports_browser_components(&self) -> bool {
        false
    }

    /// Takes a message. Answers before the Hub wakes the shell.
    fn send(&self, msg: ToShell);

    /// There is news: what was just sent, or a page that published a view. Reached from any
    /// thread, so a shell on another one — GPUI's OS thread — sends itself what it needs.
    fn wake(&self);

    /// 支持异步截图时接收应答句柄，即使入队失败也只需丢弃该句柄。
    /// 只实现同步截图的宿主原样退回句柄，沿用原有调用路径。
    fn capture_page_async(
        &self,
        _contents: ContentsId,
        _rect: Option<CaptureRect>,
        reply: CaptureReply,
    ) -> Result<(), CaptureReply> {
        Err(reply)
    }

    /// Captures page `contents` as a [`NativeImage`], optionally cropped to `rect` in logical
    /// pixels. Returns `None` if the shell cannot render or has no picture for `contents`.
    fn capture_page(
        &self,
        _contents: ContentsId,
        _rect: Option<CaptureRect>,
    ) -> Option<NativeImage> {
        None
    }
}

/// What [`Hub::observe_shell`] calls.
pub(super) type ShellObserver = Arc<dyn Fn(&FromShell) + Send + Sync>;

impl Hub {
    /// 返回 false 表示该宿主只提供同步截图，不产生异步应答。
    pub(crate) fn capture_page_async(
        self: &Arc<Self>,
        contents: ContentsId,
        rect: Option<CaptureRect>,
        call: u64,
    ) -> bool {
        let Some(shell) = lock(&self.shell).clone() else {
            return false;
        };
        let hub = Arc::downgrade(self);
        let reply = CaptureReply(Some(Box::new(move |image| {
            if let Some(hub) = hub.upgrade() {
                hub.to_main(move |guest| guest.capture_result(contents, call, image));
            }
        })));
        match shell.capture_page_async(contents, rect, reply) {
            Ok(()) => true,
            Err(mut unused) => {
                unused.0.take();
                false
            }
        }
    }

    #[cfg(feature = "browser-components")]
    pub(crate) fn supports_browser_components(&self) -> bool {
        let shell = lock(&self.shell).clone();
        shell.is_some_and(|shell| shell.supports_browser_components())
    }

    /// Asks the shell for something: a window, a menu, the end of the app.
    pub fn to_shell(&self, msg: ToShell) {
        self.log_to_shell(&msg);
        let shell = lock(&self.shell).clone();
        if let Some(shell) = shell {
            shell.send(msg);
        }
        self.wake();
    }

    /// What the shell saw: a window shown, closed or resized, the displays changed.
    pub fn from_shell(&self, msg: FromShell) {
        self.log_from_shell(&msg);
        if let FromShell::Displays(displays) = &msg {
            self.set_displays(displays.clone());
        }
        let observer = lock(&self.observer).clone();
        if let Some(observer) = observer {
            observer(&msg);
        }
        if let FromShell::App(AppEvent::ThemeChanged { dark }) = &msg {
            lock(&self.theme).set_system(*dark);
        }
        self.to_main(move |guest| guest.from_shell(msg));
    }

    /// Records the displays the shell has: a window the main process makes opens on the primary
    /// one, and `getBounds()` answers where, before the shell has said.
    pub fn set_displays(&self, displays: Vec<Display>) {
        *lock(&self.displays) = Some(displays);
        self.displays_said.notify_all();
    }

    /// The display new windows open on: the primary one the shell reported, or a 1920 x 1080
    /// screen when it has reported none.
    pub fn primary_display(&self) -> Display {
        let displays = self.displays();
        let primary = displays.iter().find(|d| d.primary).or(displays.first());
        primary.cloned().unwrap_or_default()
    }

    /// Calls `observer` with every message the shell sends the main process, on the thread that
    /// sends it, before the main process hears it. The same tests watch the headless shell and
    /// the GPUI shell this way; an observer must not block.
    pub fn observe_shell(&self, observer: impl Fn(&FromShell) + Send + Sync + 'static) {
        *lock(&self.observer) = Some(Arc::new(observer));
    }

    /// The displays the shell last reported, once it is up (see [`Hub::wait_for_shell`]).
    pub fn displays(&self) -> Vec<Display> {
        self.wait_for_shell().clone().unwrap_or_default()
    }

    /// Waits, [`SHELL_WAIT`] at most, for a shell that is starting to be up, and answers the
    /// displays it reported. The app's script runs while the shell starts (its isolate and
    /// modules overlap GPUI's start), but `screen`, and a window's page, which is laid out with
    /// the shell's text measurer, need the shell: its first report of the displays comes once it
    /// is up, after it set the measurer. With no shell, or one that already reported, there is
    /// nothing to wait for.
    pub(crate) fn wait_for_shell(&self) -> MutexGuard<'_, Option<Vec<Display>>> {
        let starting = lock(&self.shell).is_some();
        let said = lock(&self.displays);
        if !starting {
            return said;
        }
        self.displays_said
            .wait_timeout_while(said, SHELL_WAIT, |said| said.is_none())
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    /// The displays the shell has reported so far, without waiting for its first report.
    pub fn reported_displays(&self) -> Vec<Display> {
        lock(&self.displays).clone().unwrap_or_default()
    }

    /// Whether pages are drawn dark: a new page, and the isolate a navigation gives it, starts
    /// with this.
    pub fn dark(&self) -> bool {
        lock(&self.theme).dark()
    }

    /// Whether the system's theme is dark, as the shell last said.
    pub fn system_dark(&self) -> bool {
        lock(&self.theme).system_dark
    }

    /// `nativeTheme.themeSource`.
    pub fn theme_source(&self) -> ThemeSource {
        lock(&self.theme).source
    }

    /// Sets `nativeTheme.themeSource`: the shell and every page are told, and the new
    /// `shouldUseDarkColors` is answered.
    pub fn set_theme_source(&self, source: ThemeSource) -> bool {
        let dark = {
            let mut theme = lock(&self.theme);
            theme.source = source;
            theme.dark()
        };
        self.to_shell(ToShell::SetThemeSource(source));
        let pages: Vec<_> = lock(&self.renderers).keys().copied().collect();
        for contents in pages {
            self.send_input(contents, ToRendererInput::ColorScheme { dark }, false);
        }
        dark
    }

    /// Registers the shell that takes [`ToShell`] messages and the wake that says there are new
    /// ones. A shell that draws on another thread keeps its queue here and is woken there.
    pub fn set_shell(&self, shell: Arc<dyn ShellPort>) {
        *lock(&self.shell) = Some(shell);
    }

    /// Asks the shell to capture page `contents` as a [`NativeImage`], optionally cropped to
    /// `rect` in logical pixels.
    pub fn capture_page(
        &self,
        contents: ContentsId,
        rect: Option<CaptureRect>,
    ) -> Option<NativeImage> {
        let shell = lock(&self.shell).clone()?;
        shell.capture_page(contents, rect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_reply_completes_once_even_when_the_receiver_drops_the_request() {
        let (tx, rx) = std::sync::mpsc::channel();
        let reply = || {
            let tx = tx.clone();
            CaptureReply(Some(Box::new(move |image| {
                tx.send(image.is_some()).unwrap();
            })))
        };
        reply().send(Some(NativeImage::empty()));
        drop(reply());
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [true, false]);
    }
}
