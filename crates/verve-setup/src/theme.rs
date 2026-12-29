//! Editorial minimalist color palette aligned with `website/index.html` and Verve brand tokens,
//! plus bilingual Chinese/English interface copy.

use crate::cli::Lang;

/// 0xRRGGBB color tokens following Verve's light/dark editorial paper design.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub paper: u32,
    pub surface: u32,
    pub surface_subtle: u32,
    pub surface_hover: u32,
    pub ink: u32,
    pub ink_secondary: u32,
    pub ink_muted: u32,
    pub rule: u32,
    pub rule_strong: u32,
    pub primary_bg: u32,
    pub primary_hover: u32,
    pub primary_pressed: u32,
    pub primary_fg: u32,
    pub positive: u32,
    pub danger: u32,
    pub track_bg: u32,
    pub badge_bg: u32,
}

impl Palette {
    pub fn for_dark(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }

    pub const fn light() -> Self {
        Self {
            paper: 0xF9F9F8,
            surface: 0xFFFFFF,
            surface_subtle: 0xF2F2EE,
            surface_hover: 0xEAEAE5,
            ink: 0x171717,
            ink_secondary: 0x4A4A4D,
            ink_muted: 0x717176,
            rule: 0xE4E4E0,
            rule_strong: 0xD0D0C9,
            primary_bg: 0x1C1C1E,
            primary_hover: 0x2F2F34,
            primary_pressed: 0x0E0E10,
            primary_fg: 0xFFFFFF,
            positive: 0x168052,
            danger: 0xC62E3D,
            track_bg: 0xE7E7E2,
            badge_bg: 0xEFEFEA,
        }
    }

    pub const fn dark() -> Self {
        Self {
            paper: 0x19191E,
            surface: 0x202026,
            surface_subtle: 0x27272F,
            surface_hover: 0x2E2E38,
            ink: 0xF5F4FA,
            ink_secondary: 0xD0CFD9,
            ink_muted: 0x9C9AA8,
            rule: 0x35353E,
            rule_strong: 0x4B4B57,
            primary_bg: 0xF4F3F9,
            primary_hover: 0xE3E1EE,
            primary_pressed: 0xCECCE0,
            primary_fg: 0x19191E,
            positive: 0x5FD49B,
            danger: 0xFF6B72,
            track_bg: 0x2E2E38,
            badge_bg: 0x282831,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Strings {
    pub window_title: &'static str,
    pub subtitle_install: &'static str,
    pub subtitle_upgrade: &'static str,
    pub badge_default_apps: &'static str,
    pub btn_install: &'static str,
    pub btn_upgrade: &'static str,
    pub btn_cancel: &'static str,
    pub btn_launch: &'static str,
    pub btn_default_browser: &'static str,
    pub btn_open_folder: &'static str,
    pub btn_retry: &'static str,
    pub btn_choose_offline: &'static str,
    pub btn_close: &'static str,
    pub btn_uninstall: &'static str,
    pub options_expand: &'static str,
    pub options_collapse: &'static str,
    pub label_edition: &'static str,
    pub edition_gpui: &'static str,
    pub edition_rune: &'static str,
    pub label_location: &'static str,
    pub btn_browse: &'static str,
    pub opt_desktop_shortcut: &'static str,
    pub opt_default_browser: &'static str,
    pub opt_launch_after: &'static str,
    pub opt_remove_data: &'static str,
    pub stage_resolving: &'static str,
    pub stage_downloading: &'static str,
    pub stage_verifying: &'static str,
    pub stage_extracting: &'static str,
    pub stage_registering: &'static str,
    pub stage_uninstalling: &'static str,
    pub done_title: &'static str,
    pub done_subtitle: &'static str,
    pub uninstall_title: &'static str,
    pub uninstall_subtitle: &'static str,
    pub uninstall_done_title: &'static str,
    pub uninstall_done_subtitle: &'static str,
    pub failed_title: &'static str,
}

impl Strings {
    const ZH: Self = Self {
        window_title: "Verve Browser 安装程序",
        subtitle_install: "纯 Rust 打造的 GPU 加速现代浏览器",
        subtitle_upgrade: "检测到已安装版本，将保留数据并直接升级",
        badge_default_apps: "已注册默认应用 ✓",
        btn_install: "安装 Verve Browser",
        btn_upgrade: "立即升级",
        btn_cancel: "取消",
        btn_launch: "启动 Verve Browser",
        btn_default_browser: "设为默认浏览器",
        btn_open_folder: "打开安装目录",
        btn_retry: "重试安装",
        btn_choose_offline: "选择本地安装包",
        btn_close: "完成并关闭",
        btn_uninstall: "卸载 Verve Browser",
        options_expand: "自定义选项 ▾",
        options_collapse: "收起自定义选项 ▴",
        label_edition: "前端版本",
        edition_gpui: "GPUI 稳定版",
        edition_rune: "Rune 实验版",
        label_location: "安装位置",
        btn_browse: "更改",
        opt_desktop_shortcut: "创建桌面快捷方式",
        opt_default_browser: "注册为系统默认浏览器候选项",
        opt_launch_after: "安装完成后自动启动",
        opt_remove_data: "同时清除个人配置与浏览数据",
        stage_resolving: "正在获取最新版本信息…",
        stage_downloading: "正在下载 Verve Browser…",
        stage_verifying: "正在校验 SHA-256 完整性…",
        stage_extracting: "正在解压安装文件…",
        stage_registering: "正在创建快捷方式并注册默认浏览器…",
        stage_uninstalling: "正在清理文件与系统注册项…",
        done_title: "安装完成",
        done_subtitle: "已注册至 Windows 默认应用，可随时设为默认浏览器",
        uninstall_title: "卸载 Verve Browser",
        uninstall_subtitle: "移除程序文件、快捷方式及默认浏览器注册项",
        uninstall_done_title: "已完成卸载",
        uninstall_done_subtitle: "Verve Browser 已从系统移除，感谢使用",
        failed_title: "安装未能完成",
    };

    const EN: Self = Self {
        window_title: "Verve Browser Setup",
        subtitle_install: "A GPU-accelerated browser built from scratch in Rust",
        subtitle_upgrade: "Existing installation detected — upgrading in place",
        badge_default_apps: "Default Apps ✓",
        btn_install: "Install Verve Browser",
        btn_upgrade: "Upgrade Now",
        btn_cancel: "Cancel",
        btn_launch: "Launch Verve Browser",
        btn_default_browser: "Set as Default Browser",
        btn_open_folder: "Open Folder",
        btn_retry: "Retry",
        btn_choose_offline: "Use Local Archive",
        btn_close: "Done",
        btn_uninstall: "Uninstall Verve Browser",
        options_expand: "Customize options ▾",
        options_collapse: "Hide options ▴",
        label_edition: "Frontend Edition",
        edition_gpui: "GPUI Stable",
        edition_rune: "Rune Preview",
        label_location: "Install Folder",
        btn_browse: "Browse",
        opt_desktop_shortcut: "Create Desktop shortcut",
        opt_default_browser: "Register as Windows default browser",
        opt_launch_after: "Launch Verve Browser when finished",
        opt_remove_data: "Also remove browsing profiles and local data",
        stage_resolving: "Checking latest Verve release…",
        stage_downloading: "Downloading Verve Browser…",
        stage_verifying: "Verifying SHA-256 checksum…",
        stage_extracting: "Extracting files…",
        stage_registering: "Creating shortcuts and browser registration…",
        stage_uninstalling: "Removing files and registry entries…",
        done_title: "Verve Browser is ready",
        done_subtitle: "Registered in Windows Default Apps for http, https & HTML",
        uninstall_title: "Uninstall Verve Browser",
        uninstall_subtitle: "Remove application files, shortcuts, and browser registration",
        uninstall_done_title: "Uninstall complete",
        uninstall_done_subtitle: "Verve Browser has been removed from this device",
        failed_title: "Installation failed",
    };

    pub const fn for_lang(lang: Lang) -> Self {
        match lang {
            Lang::Zh => Self::ZH,
            Lang::En => Self::EN,
        }
    }
}
