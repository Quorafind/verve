//! Windows OS integration: shortcuts, Uninstall entry, full Default Browser capability
//! registration (`StartMenuInternet`, `URLAssociations`, `FileAssociations`, ProgIDs,
//! `RegisteredApplications`, `SHChangeNotify`), native folder/file pickers, and theme detection.

use std::path::{Path, PathBuf};

use crate::cli::{Edition, Lang};

pub const APP_NAME: &str = "Verve Browser";
pub const PUBLISHER: &str = "Verve";
pub const REG_CLIENT_NAME: &str = "VerveBrowser";
pub const APP_USER_MODEL_ID: &str = "Quorafind.VerveBrowser";
pub const PROGID_URL: &str = "VerveBrowserURL";
pub const PROGID_HTML: &str = "VerveBrowserHTML";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingInstall {
    pub version: String,
    pub install_dir: PathBuf,
    pub edition: Edition,
}

pub struct RegisterSpec<'a> {
    pub install_dir: &'a Path,
    pub exe_path: &'a Path,
    pub setup_copy: &'a Path,
    pub version: &'a str,
    pub edition: Edition,
    pub desktop_shortcut: bool,
    pub want_default_browser: bool,
    pub estimated_kb: u32,
}

pub fn default_install_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        PathBuf::from(local).join("Verve").join("Browser")
    } else if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
    {
        PathBuf::from(home).join(".verve").join("browser")
    } else {
        PathBuf::from("VerveBrowser")
    }
}

pub fn user_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Verve"))
}

#[cfg(not(windows))]
mod stub {
    use super::*;

    pub fn detect_dark_mode() -> bool {
        false
    }
    pub fn detect_language() -> Lang {
        Lang::En
    }
    pub fn animations_enabled() -> bool {
        true
    }
    pub fn detect_existing_install() -> Option<ExistingInstall> {
        None
    }
    pub fn register_installation(_spec: &RegisterSpec<'_>) -> Result<(), String> {
        Ok(())
    }
    pub fn unregister_installation(_install_dir: &Path) {}
    pub fn open_default_browser_settings() -> Result<(), String> {
        Err("Windows Default Apps settings are only available on Windows".to_owned())
    }
    pub fn launch_browser(_exe_path: &Path) -> Result<(), String> {
        Err("launch is only implemented on Windows".to_owned())
    }
    pub fn open_folder(_dir: &Path) {}
    pub fn schedule_self_delete(_dir: &Path) {}
}

#[cfg(not(windows))]
pub use stub::*;

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};

    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
        IShellLinkW, SIGDN_FILESYSPATH, ShellLink,
    };
    use windows::core::{Interface, PCWSTR};
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HWND};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_SZ, RegCloseKey,
        RegCreateKeyW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW,
    };
    use windows_sys::Win32::UI::Shell::{
        SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, ShellExecuteW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SW_SHOWNORMAL, SystemParametersInfoW,
    };

    use super::*;

    const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\VerveBrowser";
    const CLIENT_KEY: &str = r"Software\Clients\StartMenuInternet\VerveBrowser";
    const REGISTERED_APPS_KEY: &str = r"Software\RegisteredApplications";
    const CLASS_URL_KEY: &str = r"Software\Classes\VerveBrowserURL";
    const CLASS_HTML_KEY: &str = r"Software\Classes\VerveBrowserHTML";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_os(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    struct RegKey(HKEY);
    impl Drop for RegKey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: RegKey owns a valid opened registry handle.
                unsafe {
                    RegCloseKey(self.0);
                }
            }
        }
    }

    fn create_hkcu_key(subkey: &str) -> Result<RegKey, String> {
        let sub_w = wide(subkey);
        let mut handle: HKEY = null_mut();
        // SAFETY: Valid HKEY_CURRENT_USER root and null-terminated subkey string.
        let status = unsafe { RegCreateKeyW(HKEY_CURRENT_USER, sub_w.as_ptr(), &mut handle) };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "failed to create registry key HKCU\\{subkey} (code {status})"
            ));
        }
        Ok(RegKey(handle))
    }

    fn set_sz(key: &RegKey, name: Option<&str>, value: &str) -> Result<(), String> {
        let name_w = name.map(wide);
        let val_w = wide(value);
        // SAFETY: Valid registry key handle and UTF-16 string buffer including null terminator.
        let status = unsafe {
            RegSetValueExW(
                key.0,
                name_w.as_ref().map_or(null(), |v| v.as_ptr()),
                0,
                REG_SZ,
                val_w.as_ptr().cast::<u8>(),
                (val_w.len() * 2) as u32,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("failed to write registry value (code {status})"));
        }
        Ok(())
    }

    fn set_dword(key: &RegKey, name: &str, value: u32) -> Result<(), String> {
        let name_w = wide(name);
        // SAFETY: Valid registry key handle and 4-byte DWORD value.
        let status = unsafe {
            RegSetValueExW(
                key.0,
                name_w.as_ptr(),
                0,
                REG_DWORD,
                (&value as *const u32).cast::<u8>(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "failed to write registry DWORD {name} (code {status})"
            ));
        }
        Ok(())
    }

    fn read_hkcu_sz(subkey: &str, name: &str) -> Option<String> {
        let sub_w = wide(subkey);
        let name_w = wide(name);
        let mut handle: HKEY = null_mut();
        // SAFETY: Valid root key and null-terminated subkey.
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub_w.as_ptr(), 0, KEY_READ, &mut handle) }
            != ERROR_SUCCESS
        {
            return None;
        }
        let key = RegKey(handle);
        let mut ty: u32 = 0;
        let mut bytes: u32 = 0;
        // SAFETY: Query required buffer size first.
        if unsafe {
            RegQueryValueExW(
                key.0,
                name_w.as_ptr(),
                null_mut(),
                &mut ty,
                null_mut(),
                &mut bytes,
            )
        } != ERROR_SUCCESS
            || ty != REG_SZ
            || bytes < 2
        {
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        // SAFETY: Buffer has exact byte length queried above.
        if unsafe {
            RegQueryValueExW(
                key.0,
                name_w.as_ptr(),
                null_mut(),
                &mut ty,
                buf.as_mut_ptr().cast::<u8>(),
                &mut bytes,
            )
        } != ERROR_SUCCESS
        {
            return None;
        }
        while buf.last() == Some(&0) {
            buf.pop();
        }
        Some(String::from_utf16_lossy(&buf))
    }

    fn read_hkcu_dword(subkey: &str, name: &str) -> Option<u32> {
        let sub_w = wide(subkey);
        let name_w = wide(name);
        let mut handle: HKEY = null_mut();
        // SAFETY: Valid root key and null-terminated subkey.
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub_w.as_ptr(), 0, KEY_READ, &mut handle) }
            != ERROR_SUCCESS
        {
            return None;
        }
        let key = RegKey(handle);
        let mut ty: u32 = 0;
        let mut val: u32 = 0;
        let mut len = std::mem::size_of::<u32>() as u32;
        // SAFETY: Valid handle and 4-byte output buffer.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name_w.as_ptr(),
                null_mut(),
                &mut ty,
                (&mut val as *mut u32).cast::<u8>(),
                &mut len,
            )
        };
        (status == ERROR_SUCCESS && ty == REG_DWORD).then_some(val)
    }

    fn delete_hkcu_tree(subkey: &str) {
        let sub_w = wide(subkey);
        // SAFETY: Deletes only per-user Verve-owned registry subtrees.
        unsafe {
            RegDeleteTreeW(HKEY_CURRENT_USER, sub_w.as_ptr());
        }
    }

    fn delete_hkcu_value(subkey: &str, name: &str) {
        let sub_w = wide(subkey);
        let name_w = wide(name);
        let mut handle: HKEY = null_mut();
        // SAFETY: Opens existing HKCU key to remove only Verve's named value.
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub_w.as_ptr(), 0, KEY_WRITE, &mut handle) }
            == ERROR_SUCCESS
        {
            let key = RegKey(handle);
            // SAFETY: Valid writable handle and null-terminated value name.
            unsafe {
                RegDeleteValueW(key.0, name_w.as_ptr());
            }
        }
    }

    pub fn detect_dark_mode() -> bool {
        read_hkcu_dword(
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "AppsUseLightTheme",
        )
        .is_some_and(|light| light == 0)
    }

    pub fn detect_language() -> Lang {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        // SAFETY: GetUserDefaultUILanguage takes no parameters and returns a LANGID.
        let lang_id = unsafe { GetUserDefaultUILanguage() };
        let primary = lang_id & 0x03FF;
        if primary == 0x04 { Lang::Zh } else { Lang::En }
    }

    pub fn animations_enabled() -> bool {
        let mut enabled: i32 = 1;
        // SAFETY: Standard SystemParametersInfoW query with bool-sized i32 output.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&mut enabled as *mut i32).cast(),
                0,
            )
        };
        ok == 0 || enabled != 0
    }

    pub fn detect_existing_install() -> Option<ExistingInstall> {
        let version = read_hkcu_sz(UNINSTALL_KEY, "DisplayVersion")?;
        let dir = read_hkcu_sz(UNINSTALL_KEY, "InstallLocation")?;
        let edition = read_hkcu_sz(UNINSTALL_KEY, "VerveEdition")
            .and_then(|s| Edition::parse(&s))
            .unwrap_or(Edition::Gpui);
        let install_dir = PathBuf::from(dir);
        if !install_dir.exists() {
            return None;
        }
        Some(ExistingInstall {
            version,
            install_dir,
            edition,
        })
    }

    fn start_menu_shortcut_path() -> Option<PathBuf> {
        std::env::var_os("APPDATA").map(|p| {
            PathBuf::from(p)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs")
                .join("Verve Browser.lnk")
        })
    }

    fn desktop_shortcut_path() -> Option<PathBuf> {
        std::env::var_os("USERPROFILE")
            .map(|p| PathBuf::from(p).join("Desktop").join("Verve Browser.lnk"))
    }

    struct ComGuard(bool);
    impl ComGuard {
        fn init() -> Self {
            // SAFETY: Initializes STA COM for shell link / file dialog calls on this thread.
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            Self(hr.is_ok())
        }
    }
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: Matches successful CoInitializeEx on the same thread.
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    fn create_shortcut(
        lnk_path: &Path,
        target_exe: &Path,
        working_dir: &Path,
        description: &str,
    ) -> Result<(), String> {
        let _com = ComGuard::init();
        if let Some(parent) = lnk_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // SAFETY: Standard Windows ShellLink COM class instantiation and setup.
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|err| format!("failed to create IShellLinkW: {err}"))?;
            let target_w = wide_os(target_exe.as_os_str());
            let dir_w = wide_os(working_dir.as_os_str());
            let desc_w = wide(description);
            link.SetPath(PCWSTR(target_w.as_ptr()))
                .map_err(|err| format!("IShellLinkW::SetPath failed: {err}"))?;
            link.SetWorkingDirectory(PCWSTR(dir_w.as_ptr()))
                .map_err(|err| format!("IShellLinkW::SetWorkingDirectory failed: {err}"))?;
            link.SetDescription(PCWSTR(desc_w.as_ptr()))
                .map_err(|err| format!("IShellLinkW::SetDescription failed: {err}"))?;
            link.SetIconLocation(PCWSTR(target_w.as_ptr()), 0)
                .map_err(|err| format!("IShellLinkW::SetIconLocation failed: {err}"))?;
            let persist: IPersistFile = link
                .cast()
                .map_err(|err| format!("IShellLinkW -> IPersistFile failed: {err}"))?;
            let lnk_w = wide_os(lnk_path.as_os_str());
            persist.Save(PCWSTR(lnk_w.as_ptr()), true).map_err(|err| {
                format!("failed to save shortcut '{}': {err}", lnk_path.display())
            })?;
        }
        Ok(())
    }

    /// Registers Verve Browser as a full Windows Default Browser candidate under HKCU
    /// (per-user, zero UAC required): StartMenuInternet client, URLAssociations (`http`, `https`),
    /// FileAssociations (`.htm`, `.html`, `.shtml`, `.xht`, `.xhtml`, `.webp`, `.svg`),
    /// `VerveBrowserURL` / `VerveBrowserHTML` ProgIDs, `RegisteredApplications`, and Shell notify.
    pub fn register_default_browser(exe_path: &Path) -> Result<(), String> {
        let exe = exe_path.to_string_lossy();
        let icon = format!("{exe},0");
        let open_cmd = format!("\"{exe}\"");
        let open_arg_cmd = format!("\"{exe}\" \"%1\"");
        let desc = "Verve Browser — A GPU-accelerated web browser built from scratch in Rust";

        // 1. ProgIDs: VerveBrowserURL and VerveBrowserHTML
        for (key_path, title, is_url) in [
            (CLASS_URL_KEY, "Verve Browser URL", true),
            (CLASS_HTML_KEY, "Verve Browser HTML Document", false),
        ] {
            let root = create_hkcu_key(key_path)?;
            set_sz(&root, None, title)?;
            set_sz(&root, Some("AppUserModelId"), APP_USER_MODEL_ID)?;
            if is_url {
                set_sz(&root, Some("URL Protocol"), "")?;
            }
            let app = create_hkcu_key(&format!(r"{key_path}\Application"))?;
            set_sz(&app, Some("ApplicationName"), APP_NAME)?;
            set_sz(&app, Some("ApplicationDescription"), desc)?;
            set_sz(&app, Some("ApplicationIcon"), &icon)?;
            set_sz(&app, Some("AppUserModelId"), APP_USER_MODEL_ID)?;

            let def_icon = create_hkcu_key(&format!(r"{key_path}\DefaultIcon"))?;
            set_sz(&def_icon, None, &icon)?;

            let cmd = create_hkcu_key(&format!(r"{key_path}\shell\open\command"))?;
            set_sz(&cmd, None, &open_arg_cmd)?;
        }

        // 2. Classes\Applications\<exe>
        if let Some(exe_name) = exe_path.file_name().and_then(|n| n.to_str()) {
            let app_key_path = format!(r"Software\Classes\Applications\{exe_name}");
            let app_key = create_hkcu_key(&app_key_path)?;
            set_sz(&app_key, Some("FriendlyAppName"), APP_NAME)?;
            let cmd = create_hkcu_key(&format!(r"{app_key_path}\shell\open\command"))?;
            set_sz(&cmd, None, &open_arg_cmd)?;
        }

        // 3. Clients\StartMenuInternet\VerveBrowser
        let client = create_hkcu_key(CLIENT_KEY)?;
        set_sz(&client, None, APP_NAME)?;
        let client_icon = create_hkcu_key(&format!(r"{CLIENT_KEY}\DefaultIcon"))?;
        set_sz(&client_icon, None, &icon)?;
        let client_cmd = create_hkcu_key(&format!(r"{CLIENT_KEY}\shell\open\command"))?;
        set_sz(&client_cmd, None, &open_cmd)?;

        let caps_path = format!(r"{CLIENT_KEY}\Capabilities");
        let caps = create_hkcu_key(&caps_path)?;
        set_sz(&caps, Some("ApplicationName"), APP_NAME)?;
        set_sz(&caps, Some("ApplicationDescription"), desc)?;
        set_sz(&caps, Some("ApplicationIcon"), &icon)?;

        let startmenu = create_hkcu_key(&format!(r"{caps_path}\Startmenu"))?;
        set_sz(&startmenu, Some("StartMenuInternet"), REG_CLIENT_NAME)?;

        let urls = create_hkcu_key(&format!(r"{caps_path}\URLAssociations"))?;
        for scheme in ["http", "https"] {
            set_sz(&urls, Some(scheme), PROGID_URL)?;
        }

        let files = create_hkcu_key(&format!(r"{caps_path}\FileAssociations"))?;
        for ext in [".htm", ".html", ".shtml", ".xht", ".xhtml", ".webp", ".svg"] {
            set_sz(&files, Some(ext), PROGID_HTML)?;
        }

        // 4. RegisteredApplications pointer
        let reg_apps = create_hkcu_key(REGISTERED_APPS_KEY)?;
        set_sz(&reg_apps, Some(REG_CLIENT_NAME), &caps_path)?;

        // 5. Refresh Windows Shell associations immediately
        // SAFETY: Standard Shell association change broadcast with null pointers.
        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null());
        }
        Ok(())
    }

    pub fn register_installation(spec: &RegisterSpec<'_>) -> Result<(), String> {
        let desc = "Verve Browser — A GPU-accelerated browser built from scratch in Rust";
        if let Some(start_lnk) = start_menu_shortcut_path() {
            create_shortcut(&start_lnk, spec.exe_path, spec.install_dir, desc)?;
        }
        if spec.desktop_shortcut
            && let Some(desk_lnk) = desktop_shortcut_path()
        {
            create_shortcut(&desk_lnk, spec.exe_path, spec.install_dir, desc)?;
        }

        // Write Windows Apps & Features Uninstall entry
        let uninst = create_hkcu_key(UNINSTALL_KEY)?;
        let exe_str = spec.exe_path.to_string_lossy();
        let setup_str = spec.setup_copy.to_string_lossy();
        let dir_str = spec.install_dir.to_string_lossy();
        set_sz(&uninst, Some("DisplayName"), APP_NAME)?;
        set_sz(&uninst, Some("DisplayVersion"), spec.version)?;
        set_sz(&uninst, Some("Publisher"), PUBLISHER)?;
        set_sz(&uninst, Some("DisplayIcon"), &format!("{exe_str},0"))?;
        set_sz(&uninst, Some("InstallLocation"), &dir_str)?;
        set_sz(
            &uninst,
            Some("UninstallString"),
            &format!("\"{setup_str}\" --uninstall"),
        )?;
        set_sz(
            &uninst,
            Some("QuietUninstallString"),
            &format!("\"{setup_str}\" --uninstall --silent"),
        )?;
        set_sz(&uninst, Some("URLInfoAbout"), "https://verve.rs/")?;
        set_sz(&uninst, Some("VerveEdition"), spec.edition.id())?;
        set_dword(&uninst, "EstimatedSize", spec.estimated_kb)?;
        set_dword(&uninst, "NoModify", 1)?;
        set_dword(&uninst, "NoRepair", 1)?;

        if spec.want_default_browser {
            register_default_browser(spec.exe_path)?;
        }
        Ok(())
    }

    pub fn unregister_installation(_install_dir: &Path) {
        if let Some(lnk) = start_menu_shortcut_path() {
            let _ = std::fs::remove_file(lnk);
        }
        if let Some(lnk) = desktop_shortcut_path() {
            let _ = std::fs::remove_file(lnk);
        }
        delete_hkcu_tree(UNINSTALL_KEY);
        delete_hkcu_tree(CLIENT_KEY);
        delete_hkcu_value(REGISTERED_APPS_KEY, REG_CLIENT_NAME);
        delete_hkcu_tree(CLASS_URL_KEY);
        delete_hkcu_tree(CLASS_HTML_KEY);
        delete_hkcu_tree(r"Software\Classes\Applications\verve-browser.exe");
        delete_hkcu_tree(r"Software\Classes\Applications\verve-browser-rune.exe");
        // SAFETY: Broadcast Shell association removal.
        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null());
        }
    }

    /// Opens Windows Default Apps settings directly on Verve Browser's page (Windows 11/10),
    /// falling back to the general Default Apps page on older builds.
    pub fn open_default_browser_settings() -> Result<(), String> {
        let open = wide("open");
        let deep = wide(&format!(
            "ms-settings:defaultapps?registeredAppUser={REG_CLIENT_NAME}"
        ));
        // SAFETY: ShellExecuteW with null-terminated URI; return value > 32 indicates success.
        let res = unsafe {
            ShellExecuteW(
                null_mut(),
                open.as_ptr(),
                deep.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if res > 32 {
            return Ok(());
        }
        let fallback = wide("ms-settings:defaultapps");
        // SAFETY: Fallback URI launch.
        let res2 = unsafe {
            ShellExecuteW(
                null_mut(),
                open.as_ptr(),
                fallback.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if res2 > 32 {
            Ok(())
        } else {
            Err("unable to open Windows Default Apps settings".to_owned())
        }
    }

    pub fn launch_browser(exe_path: &Path) -> Result<(), String> {
        let open = wide("open");
        let exe_w = wide_os(exe_path.as_os_str());
        let dir_w = exe_path.parent().map(|p| wide_os(p.as_os_str()));
        // SAFETY: Launches the newly installed browser binary cleanly detached.
        let res = unsafe {
            ShellExecuteW(
                null_mut(),
                open.as_ptr(),
                exe_w.as_ptr(),
                null(),
                dir_w.as_ref().map_or(null(), |d| d.as_ptr()),
                SW_SHOWNORMAL,
            )
        } as isize;
        if res > 32 {
            Ok(())
        } else {
            Err(format!("failed to launch {}", exe_path.display()))
        }
    }

    pub fn open_folder(dir: &Path) {
        let open = wide("open");
        let dir_w = wide_os(dir.as_os_str());
        // SAFETY: Opens Explorer on the installation folder.
        unsafe {
            ShellExecuteW(
                null_mut(),
                open.as_ptr(),
                dir_w.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            );
        }
    }

    /// Launches a hidden helper command to delete the remaining install folder after this
    /// uninstaller process exits.
    pub fn schedule_self_delete(dir: &Path) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let path_str = dir.to_string_lossy().replace('"', "");
        let script = format!("ping 127.0.0.1 -n 2 >nul & rmdir /s /q \"{path_str}\"");
        let _ = std::process::Command::new("cmd.exe")
            .args(["/C", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    /// Opens the modern Windows folder picker dialog.
    pub fn browse_for_folder(owner: HWND) -> Option<PathBuf> {
        let _com = ComGuard::init();
        // SAFETY: Standard COM IFileOpenDialog with FOS_PICKFOLDERS.
        unsafe {
            let dlg: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let opts = dlg.GetOptions().ok()?;
            dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
                .ok()?;
            let hwnd = windows::Win32::Foundation::HWND(owner);
            dlg.Show(Some(hwnd)).ok()?;
            let item = dlg.GetResult().ok()?;
            let raw = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = raw.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(raw.0.cast()));
            path
        }
    }

    /// Opens the modern Windows file picker filtered to `.zip` offline archives.
    pub fn browse_for_zip(owner: HWND) -> Option<PathBuf> {
        let _com = ComGuard::init();
        // SAFETY: Standard COM IFileOpenDialog with ZIP filter.
        unsafe {
            let dlg: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let opts = dlg.GetOptions().ok()?;
            dlg.SetOptions(opts | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM)
                .ok()?;
            let name = wide("Verve Release Archive (*.zip)");
            let spec = wide("*.zip");
            let filters = [COMDLG_FILTERSPEC {
                pszName: PCWSTR(name.as_ptr()),
                pszSpec: PCWSTR(spec.as_ptr()),
            }];
            let _ = dlg.SetFileTypes(&filters);
            let hwnd = windows::Win32::Foundation::HWND(owner);
            dlg.Show(Some(hwnd)).ok()?;
            let item = dlg.GetResult().ok()?;
            let raw = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = raw.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(raw.0.cast()));
            path
        }
    }
}

#[cfg(windows)]
pub use win::*;
