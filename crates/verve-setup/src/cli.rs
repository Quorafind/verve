//! Command-line options for Verve Setup (interactive, silent, offline, and uninstall modes).

use std::path::PathBuf;

/// Browser frontend edition to install.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Edition {
    Gpui,
    #[default]
    Rune,
}

impl Edition {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gpui" | "standard" | "stable" => Some(Self::Gpui),
            "rune" | "experimental" => Some(Self::Rune),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Gpui => "gpui",
            Self::Rune => "rune",
        }
    }

    // 0.2.4 起标准包改用 Rune，仅旧版独立预览包使用 -rune 后缀。
    pub fn standard_for(version: &str) -> Self {
        let mut parts = version.split(['.', '-', '+']);
        match (parts.next(), parts.next(), parts.next()) {
            (Some("0"), Some("0" | "1"), _)
            | (Some("0"), Some("2"), Some("0" | "1" | "2" | "3")) => Self::Gpui,
            _ => Self::Rune,
        }
    }

    pub const STANDARD_EXE: &str = "verve-browser.exe";
    pub const PREVIEW_EXE: &str = "verve-browser-rune.exe";

    pub fn exe_name(self, version: &str) -> &'static str {
        if self == Self::Rune && Self::standard_for(version) == Self::Gpui {
            Self::PREVIEW_EXE
        } else {
            Self::STANDARD_EXE
        }
    }

    pub fn archive_name(self, version: &str, arch: &str) -> String {
        let stem = self.exe_name(version).trim_end_matches(".exe");
        format!("{stem}-v{version}-win32-{arch}.zip")
    }
}

/// UI language preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Zh,
    En,
}

impl Lang {
    pub fn parse(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.starts_with("zh") {
            Some(Self::Zh)
        } else if lower.starts_with("en") {
            Some(Self::En)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliOptions {
    pub silent: bool,
    pub uninstall: bool,
    pub remove_user_data: bool,
    pub launch_after: bool,
    pub desktop_shortcut: bool,
    pub register_default_browser: bool,
    pub skip_system_integration: bool,
    pub edition: Edition,
    pub version: Option<String>,
    pub install_dir: Option<PathBuf>,
    pub offline_zip: Option<PathBuf>,
    pub api_base: Option<String>,
    pub lang: Option<Lang>,
    pub dark_override: Option<bool>,
    pub snap_path: Option<PathBuf>,
    pub snap_state: Option<String>,
    pub show_help: bool,
    pub show_version: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            silent: false,
            uninstall: false,
            remove_user_data: false,
            launch_after: false,
            desktop_shortcut: true,
            register_default_browser: true,
            skip_system_integration: false,
            edition: Edition::Rune,
            version: None,
            install_dir: None,
            offline_zip: None,
            api_base: None,
            lang: None,
            dark_override: None,
            snap_path: None,
            snap_state: None,
            show_help: false,
            show_version: false,
        }
    }
}

fn next_arg(iter: &mut impl Iterator<Item = String>, desc: &str) -> Result<String, String> {
    iter.next().ok_or_else(|| desc.to_owned())
}

fn parse_version(value: &str) -> Result<String, String> {
    let clean = value
        .trim()
        .trim_start_matches("browser-v")
        .trim_start_matches('v')
        .to_owned();
    if clean.is_empty() {
        return Err("--version cannot be empty".to_owned());
    }
    Ok(clean)
}

impl CliOptions {
    pub fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut opts = Self::default();
        let mut explicit_edition = false;
        let mut iter = args.into_iter().map(Into::into);
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "-h" | "--help" => opts.show_help = true,
                "-V" | "--version-info" => opts.show_version = true,
                "-s" | "--silent" | "/S" | "/quiet" => opts.silent = true,
                "--uninstall" => opts.uninstall = true,
                "--remove-data" => opts.remove_user_data = true,
                "--keep-data" => opts.remove_user_data = false,
                "--launch" => opts.launch_after = true,
                "--no-launch" => opts.launch_after = false,
                "--no-desktop-shortcut" => opts.desktop_shortcut = false,
                "--no-default-browser" => opts.register_default_browser = false,
                "--no-system-integration" => opts.skip_system_integration = true,
                "--dark" => opts.dark_override = Some(true),
                "--light" => opts.dark_override = Some(false),
                "--edition" => {
                    explicit_edition = true;
                    let val = next_arg(&mut iter, "--edition requires a value (gpui | rune)")?;
                    opts.edition = Edition::parse(&val).ok_or_else(|| {
                        format!("unknown edition '{val}' (expected gpui or rune)")
                    })?;
                }
                "--version" => {
                    let val = next_arg(&mut iter, "--version requires a value (e.g. 0.2.1)")?;
                    opts.version = Some(parse_version(&val)?);
                }
                "--dir" => {
                    opts.install_dir = Some(PathBuf::from(next_arg(
                        &mut iter,
                        "--dir requires an installation path",
                    )?));
                }
                "--offline" => {
                    opts.offline_zip = Some(PathBuf::from(next_arg(
                        &mut iter,
                        "--offline requires a .zip file path",
                    )?));
                }
                "--api-base" => {
                    let val = next_arg(&mut iter, "--api-base requires a URL")?;
                    opts.api_base = Some(val.trim_end_matches('/').to_owned());
                }
                "--lang" => {
                    let val = next_arg(&mut iter, "--lang requires a value (zh | en)")?;
                    opts.lang =
                        Some(Lang::parse(&val).ok_or_else(|| {
                            format!("unknown language '{val}' (expected zh or en)")
                        })?);
                }
                "--snap" => {
                    opts.snap_path = Some(PathBuf::from(next_arg(
                        &mut iter,
                        "--snap requires an output .png path",
                    )?));
                }
                "--snap-state" => {
                    opts.snap_state =
                        Some(next_arg(&mut iter, "--snap-state requires a state name")?);
                }
                other => return Err(format!("unrecognized option: {other}")),
            }
        }
        let standard = opts
            .version
            .as_deref()
            .map(Edition::standard_for)
            .unwrap_or_default();
        if !explicit_edition || standard == Edition::Rune {
            opts.edition = standard;
        }
        Ok(opts)
    }

    /// A snapshot request must never start an installation or removal.
    pub fn should_run_silent(&self) -> bool {
        self.silent && self.snap_path.is_none()
    }

    pub fn help_text() -> &'static str {
        "Verve Browser Setup\n\
         \n\
         USAGE:\n\
           verve-setup [OPTIONS]\n\
         \n\
         OPTIONS:\n\
           --silent, -s              Run unattended without opening a window\n\
           --edition <gpui|rune>     Select edition only for versions before 0.2.4 (now Rune)\n\
           --version <semver>        Install a specific browser-v<semver> release\n\
           --dir <path>              Custom installation directory\n\
           --offline <zip>           Install from a local archive instead of downloading\n\
           --launch                  Launch Verve Browser after install\n\
           --no-launch               Leave Verve Browser closed after install (default)\n\
           --no-desktop-shortcut     Skip creating a Desktop shortcut\n\
           --no-default-browser      Skip registering Windows default-browser capabilities\n\
           --uninstall               Uninstall Verve Browser\n\
           --remove-data             Also remove user profiles when uninstalling\n\
           --lang <zh|en>            Override interface language\n\
           --light / --dark          Override interface color scheme\n\
           -h, --help                Show this help\n"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launching_after_install_requires_opt_in() {
        let launches = |args: &[&str]| {
            CliOptions::parse(args.iter().copied())
                .expect("valid flags")
                .launch_after
        };
        assert!(!launches(&[]));
        assert!(!launches(&["--silent"]));
        assert!(launches(&["--silent", "--launch"]));
        assert!(!launches(&["--launch", "--no-launch"]));
    }

    #[test]
    fn parses_install_and_uninstall_flags() {
        let opts = CliOptions::parse([
            "--silent",
            "--edition",
            "rune",
            "--version",
            "browser-v0.2.1",
            "--dir",
            r"C:\Apps\Verve",
            "--no-launch",
            "--no-desktop-shortcut",
            "--lang",
            "zh",
        ])
        .expect("valid flags");
        assert!(opts.silent);
        assert_eq!(opts.edition, Edition::Rune);
        assert_eq!(opts.version.as_deref(), Some("0.2.1"));
        assert_eq!(opts.install_dir, Some(PathBuf::from(r"C:\Apps\Verve")));
        assert!(!opts.launch_after);
        assert!(!opts.desktop_shortcut);
        assert!(opts.register_default_browser);
        assert_eq!(opts.lang, Some(Lang::Zh));
    }

    #[test]
    fn snapshot_takes_precedence_over_silent_mode() {
        for args in [
            ["--silent", "--snap", "preview.png"],
            ["--snap", "preview.png", "--silent"],
        ] {
            let opts = CliOptions::parse(args).expect("snapshot options");
            assert!(!opts.should_run_silent());
            assert_eq!(opts.snap_path, Some(PathBuf::from("preview.png")));
        }
        let silent = CliOptions::parse(["--silent"]).expect("silent installation");
        assert!(silent.should_run_silent());
    }

    #[test]
    fn rejects_invalid_edition() {
        assert!(CliOptions::parse(["--edition", "chromium"]).is_err());
    }

    #[test]
    fn defaults_to_standard_rune_and_honors_pinned_legacy_versions() {
        assert_eq!(
            CliOptions::parse(["--edition", "gpui"]).unwrap().edition,
            Edition::Rune
        );
        assert_eq!(
            CliOptions::parse(["--version", "0.2.3"]).unwrap().edition,
            Edition::Gpui
        );
        for version in ["0.2.4", "0.2.10", "1.0.0"] {
            for edition in [Edition::Gpui, Edition::Rune] {
                assert_eq!(edition.exe_name(version), "verve-browser.exe");
                assert_eq!(
                    edition.archive_name(version, "arm64"),
                    format!("verve-browser-v{version}-win32-arm64.zip")
                );
            }
        }
    }

    #[test]
    fn computes_release_archive_names() {
        assert_eq!(
            Edition::Gpui.archive_name("0.2.1", "x64"),
            "verve-browser-v0.2.1-win32-x64.zip"
        );
        assert_eq!(
            Edition::Rune.archive_name("0.2.1", "x64"),
            "verve-browser-rune-v0.2.1-win32-x64.zip"
        );
    }
}
