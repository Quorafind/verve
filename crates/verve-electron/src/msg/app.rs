//! What only macOS has of an app as a whole: its icon in the Dock, whether it is hidden, its About
//! panel and its recent documents. AppKit takes all of it on the OS thread, so the main process
//! asks the shell; a shell on another system, or one with no desktop, does nothing with it.

use std::path::PathBuf;
use std::sync::Arc;

use crate::pixels::NativeImage;

/// What the main process does to the app.
#[derive(Clone, Debug)]
pub enum AppOp {
    /// `app.dock.bounce(type)`: `id` names the request, for [`AppOp::CancelBounce`].
    Bounce {
        id: u32,
        critical: bool,
    },
    CancelBounce(u32),
    /// The text on the Dock icon; an empty one takes it away.
    Badge(String),
    /// `app.dock.downloadFinished(path)`: the Downloads stack in the Dock bounces.
    DownloadFinished(String),
    /// The Dock icon; `None` puts the app's own back.
    DockIcon(Option<Arc<NativeImage>>),
    /// `app.setActivationPolicy`, and `app.dock.hide()` and `show()`.
    Activation(Activation),
    /// `app.hide()`.
    Hide,
    /// `app.show()`.
    Unhide,
    /// `app.focus({ steal })`: the app comes to the front.
    Activate {
        steal: bool,
    },
    /// `app.showAboutPanel()`.
    About(Box<AboutPanel>),
    /// `app.showEmojiPanel()`: the system's palette of characters.
    CharacterPalette,
    /// `app.addRecentDocument(path)`.
    RecentDocument(PathBuf),
    ClearRecentDocuments,
    /// `app.setSecureKeyboardEntryEnabled(enabled)`.
    SecureInput(bool),
}

/// How the app takes part in the desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Activation {
    /// In the Dock, with a menu bar.
    #[default]
    Regular,
    /// Not in the Dock and without a menu bar, but it may have windows.
    Accessory,
    /// Neither, and it may not come to the front.
    Prohibited,
}

/// `app.setAboutPanelOptions`; what is `None` is the system's to say, from the app's bundle.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AboutPanel {
    pub application_name: Option<String>,
    pub application_version: Option<String>,
    /// The build's own version, shown after the app's in brackets.
    pub version: Option<String>,
    pub copyright: Option<String>,
    pub credits: Option<String>,
}
