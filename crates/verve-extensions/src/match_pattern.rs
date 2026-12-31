//! Chrome extension match patterns (`<all_urls>`, `*://*.example.com/*`, `https://host/path*`)
//! and content-script include/exclude glob patterns, following the Chrome Extensions Match Patterns
//! specification.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::Url;

/// Schemes allowed in Chrome extension match patterns besides `*`.
const ALLOWED_SCHEMES: &[&str] = &[
    "http",
    "https",
    "file",
    "ftp",
    "ws",
    "wss",
    "chrome-extension",
    "urn",
];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Scheme {
    /// `*`: matches `http` and `https` (and `ws`/`wss` for webRequest/host checks).
    Web,
    Named(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Host {
    Any,
    /// `*.example.com`: matches `example.com` and `sub.example.com`.
    Subdomain(String),
    Exact(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Parts {
    scheme: Scheme,
    host: Host,
    port: Option<u16>,
    path: String,
}

/// A validated Chrome extension match pattern.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MatchPattern {
    raw: String,
    /// `None` represents `<all_urls>`.
    parts: Option<Parts>,
}

impl MatchPattern {
    /// Parses a Chrome extension match pattern.
    pub fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        if trimmed == "<all_urls>" {
            return Ok(Self {
                raw: "<all_urls>".to_owned(),
                parts: None,
            });
        }
        let (scheme_raw, rest) = trimmed.split_once("://").ok_or_else(|| {
            format!("Invalid match pattern '{trimmed}': missing scheme separator")
        })?;
        let scheme_lower = scheme_raw.to_ascii_lowercase();
        let scheme = if scheme_lower == "*" {
            Scheme::Web
        } else if ALLOWED_SCHEMES.contains(&scheme_lower.as_str()) {
            Scheme::Named(scheme_lower)
        } else {
            return Err(format!(
                "Invalid match pattern '{trimmed}': unsupported scheme '{scheme_raw}'"
            ));
        };
        let is_file = matches!(&scheme, Scheme::Named(s) if s == "file");
        let slash = rest
            .find('/')
            .ok_or_else(|| format!("Invalid match pattern '{trimmed}': missing path '/'"))?;
        let (authority, path) = (&rest[..slash], &rest[slash..]);
        if authority.is_empty() && !is_file {
            return Err(format!(
                "Invalid match pattern '{trimmed}': host must not be empty"
            ));
        }
        let (host_raw, port) = split_port(authority, trimmed)?;
        let host = if is_file && host_raw.is_empty() {
            Host::Any
        } else {
            parse_host(host_raw, trimmed)?
        };
        Ok(Self {
            raw: trimmed.to_owned(),
            parts: Some(Parts {
                scheme,
                host,
                port,
                path: path.to_owned(),
            }),
        })
    }

    /// Original pattern string.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Returns whether this pattern matches all HTTP(S) origins (e.g. `<all_urls>`, `*://*/*`).
    pub fn matches_all_urls(&self) -> bool {
        match &self.parts {
            None => true,
            Some(parts) => {
                matches!(parts.scheme, Scheme::Web)
                    && matches!(parts.host, Host::Any)
                    && parts.port.is_none()
                    && parts.path == "/*"
            }
        }
    }

    /// Returns whether `url` matches this pattern.
    /// `<all_urls>` only matches schemes in `ALLOWED_SCHEMES` (never `verve://` or `chrome://`).
    pub fn matches(&self, url: &Url) -> bool {
        let scheme = url.scheme();
        let Some(parts) = &self.parts else {
            return matches!(scheme, "http" | "https" | "file" | "ftp" | "ws" | "wss");
        };
        let scheme_ok = match &parts.scheme {
            Scheme::Web => matches!(scheme, "http" | "https" | "ws" | "wss"),
            Scheme::Named(name) => name == scheme,
        };
        if !scheme_ok {
            return false;
        }
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        let host_ok = match &parts.host {
            Host::Any => true,
            Host::Exact(name) => host == *name,
            Host::Subdomain(base) => {
                host == *base
                    || (host.len() > base.len()
                        && host.ends_with(base.as_str())
                        && host.as_bytes()[host.len() - base.len() - 1] == b'.')
            }
        };
        if !host_ok {
            return false;
        }
        if let Some(port) = parts.port
            && url.port_or_known_default() != Some(port)
        {
            return false;
        }
        let target = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        wildcard_match(&parts.path, &target, false)
    }

    /// Convenience helper matching a raw URL string.
    pub fn matches_str(&self, raw_url: &str) -> bool {
        Url::parse(raw_url).is_ok_and(|url| self.matches(&url))
    }

    /// Extracts an outbound host rule for runtime network permissions, if restricted to a host.
    /// Returns `None` when the pattern allows any host (`<all_urls>` or `*://*/*`).
    pub fn exact_host(&self) -> Option<&str> {
        match self.parts.as_ref()?.host {
            Host::Exact(ref host) => Some(host.as_str()),
            Host::Subdomain(_) | Host::Any => None,
        }
    }
}

impl Serialize for MatchPattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for MatchPattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Collection of Chrome match patterns with fast aggregate matching.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchPatternSet {
    patterns: Vec<MatchPattern>,
}

impl MatchPatternSet {
    /// Creates a set from already-parsed patterns.
    pub fn new(patterns: Vec<MatchPattern>) -> Self {
        Self { patterns }
    }

    /// Parses a slice of pattern strings.
    pub fn parse_all<S: AsRef<str>>(raw: &[S]) -> Result<Self, String> {
        let mut patterns = Vec::with_capacity(raw.len());
        for entry in raw {
            patterns.push(MatchPattern::parse(entry.as_ref())?);
        }
        Ok(Self { patterns })
    }

    /// Returns whether any pattern in the set matches `url`.
    pub fn matches(&self, url: &Url) -> bool {
        self.patterns.iter().any(|p| p.matches(url))
    }

    /// Returns whether any pattern in the set matches `raw_url`.
    pub fn matches_str(&self, raw_url: &str) -> bool {
        Url::parse(raw_url).is_ok_and(|url| self.matches(&url))
    }

    /// Returns whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Returns the underlying patterns slice.
    pub fn patterns(&self) -> &[MatchPattern] {
        &self.patterns
    }

    /// Adds a pattern if not already present.
    pub fn insert(&mut self, pattern: MatchPattern) {
        if !self.patterns.contains(&pattern) {
            self.patterns.push(pattern);
        }
    }

    /// Removes matching patterns by string value.
    pub fn remove(&mut self, pattern: &MatchPattern) -> bool {
        let before = self.patterns.len();
        self.patterns.retain(|p| p != pattern);
        self.patterns.len() != before
    }
}

/// Matches Chrome `include_globs` / `exclude_globs` (`*` any chars, `?` single char).
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    wildcard_match(pattern, text, true)
}

fn split_port<'a>(authority: &'a str, full: &str) -> Result<(&'a str, Option<u16>), String> {
    let colon = authority
        .rfind(':')
        .filter(|&at| !authority[at..].contains(']'));
    let Some(at) = colon else {
        return Ok((authority, None));
    };
    let port_str = &authority[at + 1..];
    let port = match port_str {
        "*" => None,
        digits => Some(
            digits
                .parse::<u16>()
                .map_err(|_| format!("Invalid match pattern '{full}': invalid port '{digits}'"))?,
        ),
    };
    Ok((&authority[..at], port))
}

fn parse_host(raw: &str, full: &str) -> Result<Host, String> {
    let host = raw.to_ascii_lowercase();
    if host == "*" {
        return Ok(Host::Any);
    }
    if let Some(rest) = host.strip_prefix("*.") {
        if rest.is_empty() || rest.contains('*') {
            return Err(format!(
                "Invalid match pattern '{full}': invalid host wildcard '{raw}'"
            ));
        }
        return Ok(Host::Subdomain(rest.to_owned()));
    }
    if host.contains('*') {
        return Err(format!(
            "Invalid match pattern '{full}': invalid host wildcard '{raw}'"
        ));
    }
    Ok(Host::Exact(host))
}

fn wildcard_match(pattern: &str, text: &str, question: bool) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi + 1, ti));
            pi += 1;
        } else if pi < p.len() && (p[pi] == t[ti] || (question && p[pi] == '?')) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            star = Some((sp, st + 1));
            pi = sp;
            ti = st + 1;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_patterns_follow_chrome_rules() {
        let all = MatchPattern::parse("<all_urls>").unwrap();
        assert!(all.matches_str("https://example.com/a"));
        assert!(!all.matches_str("verve://settings"));
        assert!(!all.matches_str("chrome://extensions"));

        let sub = MatchPattern::parse("*://*.example.com/app/*").unwrap();
        assert!(sub.matches_str("https://example.com/app/index.html"));
        assert!(sub.matches_str("http://api.example.com/app/v1?x=1"));
        assert!(!sub.matches_str("https://badexample.com/app/"));

        assert!(glob_matches(
            "https://*.example.?om/*",
            "https://a.example.com/x"
        ));
        assert!(MatchPattern::parse("verve://*/*").is_err());
    }
}
