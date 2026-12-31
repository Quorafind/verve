//! What macOS and Linux answer alike: opening things goes through each desktop's own command.

/// No key store on Linux yet: `safeStorage` is unavailable. macOS has the Keychain.
#[cfg(not(target_os = "macos"))]
pub(crate) fn dpapi_protect(_: &[u8]) -> Option<Vec<u8>> {
    None
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn dpapi_unprotect(_: &[u8]) -> Option<Vec<u8>> {
    None
}

/// Has the desktop open `target` with `open` (macOS) or `xdg-open`.
pub(crate) fn open_with_shell(target: &str) -> bool {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let Ok(mut child) = std::process::Command::new(opener).arg(target).spawn() else {
        return false;
    };
    // The opener is not waited for here; a thread reaps it so no zombie is left behind.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    true
}

/// Opens the folder that holds `path`, with `path` selected in the Finder.
pub(crate) fn show_in_folder(path: &str) -> bool {
    if cfg!(target_os = "macos") {
        let shown = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .status();
        return shown.is_ok_and(|status| status.success());
    }
    let folder = std::path::Path::new(path).parent();
    folder.is_some_and(|folder| open_with_shell(&folder.to_string_lossy()))
}
