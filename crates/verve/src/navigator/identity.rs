//! HTTP 和各个 JS realm 只从宿主设置的记录读身份，不回读网页上的属性。

use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use super::{CHROME_VERSION, electron_user_agent};

/// 没有单独设置语言的页面、Worker 和请求使用的语言。宿主启动时按系统或用户的设置更换。
static DEFAULT_LANGUAGES: LazyLock<RwLock<Arc<Languages>>> = LazyLock::new(|| {
    RwLock::new(Arc::new(Languages::from_values(vec![
        "en-US".to_owned(),
        "en".to_owned(),
    ])))
});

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
    /// 只接受一个标签。`fallback` 时补上它的基础语言和英语。
    pub(super) fn new(language: &str, fallback: bool) -> Option<Self> {
        if !is_tag(language) {
            return None;
        }
        let mut values = vec![language.to_owned()];
        if fallback {
            let base = language.split_once('-').map_or(language, |(base, _)| base);
            if base != language {
                values.push(base.to_owned());
            }
            if !base.eq_ignore_ascii_case("en") {
                values.push("en".to_owned());
            }
        }
        Some(Self::from_values(values))
    }

    /// 以逗号分隔的标签，按偏好从高到低。有一个不合格就整份不用。
    pub(super) fn list(list: &str) -> Option<Self> {
        let values: Vec<_> = list.split(',').map(|tag| tag.trim().to_owned()).collect();
        (values.len() <= 32 && values.iter().all(|tag| is_tag(tag)))
            .then(|| Self::from_values(values))
    }

    /// 第一种语言不带权重，后面每种低 0.1，最低 0.1，与 Chromium 一致。
    fn from_values(values: Vec<String>) -> Self {
        let mut header = String::new();
        for (at, value) in values.iter().enumerate() {
            if at > 0 {
                header.push(',');
            }
            header.push_str(value);
            if at > 0 {
                header.push_str(&format!(";q=0.{}", 10usize.saturating_sub(at).max(1)));
            }
        }
        Self { values, header }
    }
}

/// 标签会写进请求头，只允许字母、数字和连字符。
fn is_tag(language: &str) -> bool {
    language.len() <= 255
        && language.split('-').all(|part| {
            !part.is_empty() && part.len() <= 8 && part.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

/// 更换之后打开的页面和发出的请求所用的语言：逗号分隔的标签，按偏好从高到低。
/// 单独设置过语言的运行时不受影响。有不合格的标签时保持原样，回答 `false`。
pub fn set_default_languages(list: &str) -> bool {
    let Some(languages) = Languages::list(list) else {
        return false;
    };
    *DEFAULT_LANGUAGES
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(languages);
    true
}

/// 当前的默认语言，写法与 [`set_default_languages`] 接受的相同。交给子进程使用。
pub fn default_languages() -> String {
    default_list().values.join(",")
}

fn default_list() -> Arc<Languages> {
    DEFAULT_LANGUAGES
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

#[derive(Clone, Default)]
pub(crate) struct Identity {
    pub(super) agent: Option<Agent>,
    pub(super) language: Option<Arc<Languages>>,
}

impl Identity {
    pub(crate) fn agent(&self) -> &Agent {
        static DEFAULT: LazyLock<Agent> =
            LazyLock::new(|| Agent::new(electron_user_agent(None), Product::Electron));
        self.agent.as_ref().unwrap_or_else(|| &DEFAULT)
    }

    pub(super) fn languages(&self) -> Arc<Languages> {
        self.language.clone().unwrap_or_else(default_list)
    }

    pub(crate) fn accept_language(&self) -> String {
        self.languages().header.clone()
    }

    pub(crate) fn platform_header() -> &'static str {
        static VALUE: LazyLock<String> = LazyLock::new(|| format!(r#""{}""#, machine().2));
        &VALUE
    }
}

#[cfg(test)]
mod tests {
    use super::Languages;

    #[test]
    fn a_language_list_is_weighted_in_order_and_refused_whole() {
        let header = |list| Languages::list(list).map(|languages| languages.header);
        assert_eq!(
            header("zh-CN,zh, en-US,en").as_deref(),
            Some("zh-CN,zh;q=0.9,en-US;q=0.8,en;q=0.7")
        );
        let many = vec!["fr"; 12].join(",");
        assert!(header(&many).is_some_and(|list| list.ends_with("fr;q=0.1,fr;q=0.1,fr;q=0.1")));
        for wrong in ["", "en,", "en;q=1", "en\r\nHost: other", "e n"] {
            assert_eq!(header(wrong), None, "{wrong:?}");
        }
    }
}
