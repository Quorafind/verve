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

#[derive(Clone)]
pub(super) enum Product {
    Electron,
    Browser(&'static str),
    Declared { chromium: String, verve: String },
    Custom,
}

impl Product {
    /// 只读宿主明确指定的两项版本。普通自定义 UA 不继承默认产品资料。
    pub(super) fn from_override(value: &str) -> Self {
        let version = |prefix: &str| {
            value
                .split_ascii_whitespace()
                .find_map(|part| part.strip_prefix(prefix))
                .filter(|s| {
                    s.len() <= 64
                        && s.split('.')
                            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                })
        };
        match (version("Chrome/"), version("Verve/")) {
            (Some(chromium), Some(verve)) => Self::Declared {
                chromium: chromium.to_owned(),
                verve: verve.to_owned(),
            },
            _ => Self::Custom,
        }
    }

    pub(super) fn chromium(&self) -> Option<&str> {
        match self {
            Self::Browser(_) | Self::Electron => Some(CHROME_VERSION),
            Self::Declared { chromium, .. } => Some(chromium),
            Self::Custom => None,
        }
    }

    pub(super) fn brands(&self, full: bool) -> impl Iterator<Item = (&'static str, &str)> {
        [
            matches!(self, Self::Browser(_) | Self::Electron).then_some(("Not)A;Brand", "8.0.0.0")),
            self.chromium().map(|version| ("Chromium", version)),
            match self {
                Self::Browser(version) => Some(("Verve", *version)),
                Self::Declared { verve, .. } => Some(("Verve", verve.as_str())),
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

/// 页面首选语言与 HTTP 回退列表只在宿主更新设置时生成。
#[derive(Clone)]
pub(super) struct Languages {
    pub(super) values: Vec<String>,
    header: String,
}

impl Languages {
    pub(super) fn new(language: &str, fallback: bool) -> Option<Self> {
        if language.len() > 255
            || !language.split('-').all(|part| {
                !part.is_empty()
                    && part.len() <= 8
                    && part.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        {
            return None;
        }
        let mut header = language.to_owned();
        let mut values = vec![language.to_owned()];
        if fallback {
            let base = language.split_once('-').map_or(language, |(base, _)| base);
            if base != language {
                header.push_str(&format!(",{base};q=0.9"));
                values.push(base.to_owned());
            }
            if !base.eq_ignore_ascii_case("en") {
                header.push_str(",en;q=0.8");
                values.push("en".to_owned());
            }
        }
        Some(Self { values, header })
    }
}

#[derive(Clone, Default)]
pub(crate) struct Identity {
    pub(super) agent: Option<Agent>,
    pub(super) language: Option<Languages>,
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
        self.language.as_ref().map_or(&DEFAULT, |v| &v.header)
    }

    pub(crate) fn platform_header() -> &'static str {
        static VALUE: LazyLock<String> = LazyLock::new(|| format!(r#""{}""#, machine().2));
        &VALUE
    }
}
