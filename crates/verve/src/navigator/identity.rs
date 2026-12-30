//! HTTP 和各个 JS realm 只从宿主设置的记录读身份，不回读网页上的属性。

use std::sync::LazyLock;

use super::{CHROME_VERSION, electron_user_agent};

pub(super) const LANGUAGES: [&str; 2] = ["en-US", "en"];

/// UA 中的兼容平台、传统 navigator.platform 和 UA-CH 平台名。
pub(super) fn machine() -> (&'static str, &'static str, &'static str) {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "aarch64") => ("Windows NT 10.0; ARM64", "Win32", "Windows"),
        ("windows", "x86") => ("Windows NT 10.0", "Win32", "Windows"),
        ("windows", _) => ("Windows NT 10.0; Win64; x64", "Win32", "Windows"),
        ("macos", _) => ("Macintosh; Intel Mac OS X 10_15_7", "MacIntel", "macOS"),
        ("linux", "aarch64") => ("X11; Linux aarch64", "Linux aarch64", "Linux"),
        ("linux", "x86") => ("X11; Linux i686", "Linux i686", "Linux"),
        ("linux", "x86_64") => ("X11; Linux x86_64", "Linux x86_64", "Linux"),
        ("linux", _) => ("X11; Linux", "Linux", "Linux"),
        _ => ("Unknown", "", "Unknown"),
    }
}

pub(super) fn major(version: &str) -> &str {
    version.split_once('.').map_or(version, |(first, _)| first)
}

#[derive(Clone, Copy)]
pub(super) enum Product {
    Electron,
    Browser(&'static str),
    Custom,
}

impl Product {
    /// 兼容版本与产品版本独立更新。自定义 UA 没有提供品牌信息，不能沿用旧值。
    pub(super) fn brands(self, full: bool) -> impl Iterator<Item = (&'static str, &'static str)> {
        let chromium = !matches!(self, Self::Custom);
        [
            chromium.then_some(("Not)A;Brand", "8.0.0.0")),
            chromium.then_some(("Chromium", CHROME_VERSION)),
            match self {
                Self::Browser(version) => Some(("Verve", version)),
                _ => None,
            },
        ]
        .into_iter()
        .flatten()
        .map(move |(brand, version)| (brand, if full { version } else { major(version) }))
    }
}

#[derive(Clone)]
pub(crate) struct Agent {
    pub(crate) value: String,
    pub(crate) sec_ch_ua: String,
    pub(super) product: Product,
}

impl Agent {
    pub(super) fn new(value: String, product: Product) -> Self {
        let sec_ch_ua = product
            .brands(false)
            .map(|(brand, version)| format!(r#""{brand}";v="{version}""#))
            .collect::<Vec<_>>()
            .join(", ");
        Self {
            value,
            sec_ch_ua,
            product,
        }
    }

    pub(super) fn browser(version: &'static str) -> Self {
        // 只接受 Cargo 版本可用的 ASCII 字符，版本也会插入结构化请求头。
        let version = if !version.is_empty()
            && version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        {
            version
        } else {
            "0"
        };
        let value = format!(
            "Mozilla/5.0 ({}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36 Verve/{version}",
            machine().0,
            major(CHROME_VERSION)
        );
        Self::new(value, Product::Browser(version))
    }
}

#[derive(Clone, Default)]
pub(crate) struct Identity {
    pub(super) agent: Option<Agent>,
    pub(super) language: Option<String>,
}

impl Identity {
    pub(crate) fn agent(&self) -> &Agent {
        static DEFAULT: LazyLock<Agent> =
            LazyLock::new(|| Agent::new(electron_user_agent(None), Product::Electron));
        self.agent.as_ref().unwrap_or_else(|| &DEFAULT)
    }

    pub(crate) fn accept_language(&self) -> &str {
        static DEFAULT: LazyLock<String> =
            LazyLock::new(|| format!("{},{};q=0.9", LANGUAGES[0], LANGUAGES[1]));
        self.language.as_deref().unwrap_or_else(|| &DEFAULT)
    }

    pub(crate) fn platform_header() -> &'static str {
        static VALUE: LazyLock<String> = LazyLock::new(|| format!(r#""{}""#, machine().2));
        &VALUE
    }
}
