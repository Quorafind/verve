//! macOS: the key comes from a password in the user's Keychain, under the names Electron gives it,
//! so an app moved from Electron finds its own. The system asks the user before another app's
//! password is read.

use verve::encoding::base64;

use crate::api::MainState;
pub(super) use crate::oscrypt::mac::Key;

/// The password Chromium makes: 128 random bits in base64.
fn new_password() -> std::io::Result<Vec<u8>> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(base64(&bytes, false).into_bytes())
}

/// The app's key. `None` when the user or the system refuses it, and in a headless shell, which
/// must not reach the user's Keychain.
pub(super) fn read(state: &MainState) -> Option<Key> {
    if !crate::os::on_desktop() {
        return None;
    }
    let app = state.app.name();
    let service = format!("{app} Safe Storage");
    verve_browser_components::keychain::password(&service, &app, new_password)
        .ok()
        .filter(|password| !password.is_empty())
        .map(|password| Key::new(&password))
}
