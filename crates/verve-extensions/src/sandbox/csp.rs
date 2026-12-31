//! Extension Content Security Policy (CSP) parser and MV3 enforcer.
//!
//! MV3 extension pages and service workers enforce a strict default CSP
//! (`script-src 'self'; object-src 'self';`) that forbids `eval()`, `new Function()`, inline
//! scripts, and remotely hosted executable code.

use std::collections::BTreeMap;

use url::Url;

use crate::manifest::{Manifest, ManifestVersion};
use crate::sandbox::SandboxContextKind;

/// Default MV3 `extension_pages` CSP.
pub const DEFAULT_MV3_EXTENSION_CSP: &str = "script-src 'self'; object-src 'self'";
/// Default MV3 `sandbox` page CSP.
pub const DEFAULT_MV3_SANDBOX_CSP: &str = "sandbox allow-scripts allow-forms allow-popups allow-modals; script-src 'self' 'unsafe-inline' 'unsafe-eval'; child-src 'self'";
/// Default MV2 `extension_pages` CSP.
pub const DEFAULT_MV2_EXTENSION_CSP: &str = "script-src 'self'; object-src 'self'";

/// Parsed CSP directives for an extension execution context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionCsp {
    raw: String,
    manifest_version: ManifestVersion,
    context_kind: SandboxContextKind,
    directives: BTreeMap<String, Vec<String>>,
}

impl ExtensionCsp {
    /// Builds and validates the CSP for `context_kind` from `manifest`.
    pub fn from_manifest(
        manifest: &Manifest,
        context_kind: SandboxContextKind,
    ) -> Result<Self, String> {
        let raw = match context_kind {
            SandboxContextKind::SandboxedPage => manifest
                .content_security_policy
                .sandbox
                .clone()
                .unwrap_or_else(|| DEFAULT_MV3_SANDBOX_CSP.to_owned()),
            _ => manifest
                .content_security_policy
                .extension_pages
                .clone()
                .unwrap_or_else(|| match manifest.manifest_version {
                    ManifestVersion::V3 => DEFAULT_MV3_EXTENSION_CSP.to_owned(),
                    ManifestVersion::V2 => DEFAULT_MV2_EXTENSION_CSP.to_owned(),
                }),
        };
        let directives = parse_directives(&raw);
        let policy = Self {
            raw,
            manifest_version: manifest.manifest_version,
            context_kind,
            directives,
        };
        policy.validate()?;
        Ok(policy)
    }

    /// Raw CSP header string.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Returns whether `eval()` and `new Function()` are allowed in this context.
    /// In MV3 non-sandboxed contexts this is unconditionally `false`.
    pub fn allows_eval(&self) -> bool {
        if self.manifest_version == ManifestVersion::V3
            && self.context_kind != SandboxContextKind::SandboxedPage
        {
            return false;
        }
        self.effective_sources("script-src")
            .iter()
            .any(|tok| tok.eq_ignore_ascii_case("'unsafe-eval'"))
    }

    /// Returns whether WebAssembly dynamic compilation (`'wasm-unsafe-eval'`) is permitted.
    pub fn allows_wasm_eval(&self) -> bool {
        self.effective_sources("script-src").iter().any(|tok| {
            tok.eq_ignore_ascii_case("'wasm-unsafe-eval'")
                || (self.allows_eval() && tok.eq_ignore_ascii_case("'unsafe-eval'"))
        })
    }

    /// Returns whether executing a script from `url` is allowed given the extension's own origin.
    pub fn allows_script_url(&self, url: &Url, own_origin: &str) -> bool {
        let same_origin = effective_origin(url) == own_origin;
        if self.manifest_version == ManifestVersion::V3
            && self.context_kind != SandboxContextKind::SandboxedPage
        {
            return same_origin;
        }
        source_list_matches(self.effective_sources("script-src"), url, own_origin)
    }

    /// Returns whether outbound `fetch`/`XHR`/`WebSocket` to `url` satisfies `connect-src`.
    pub fn allows_connect_url(&self, url: &Url, own_origin: &str) -> bool {
        let sources = self.effective_sources("connect-src");
        if sources.is_empty() {
            return true;
        }
        source_list_matches(sources, url, own_origin)
    }

    fn effective_sources(&self, directive: &str) -> &[String] {
        self.directives
            .get(directive)
            .or_else(|| self.directives.get("default-src"))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn validate(&self) -> Result<(), String> {
        if self.manifest_version != ManifestVersion::V3
            || self.context_kind == SandboxContextKind::SandboxedPage
        {
            return Ok(());
        }
        for dir in ["script-src", "object-src", "worker-src"] {
            let Some(tokens) = self.directives.get(dir) else {
                continue;
            };
            for tok in tokens {
                let lower = tok.to_ascii_lowercase();
                if lower == "'unsafe-eval'" || lower == "'unsafe-inline'" {
                    return Err(format!(
                        "MV3 CSP directive '{dir}' forbids insecure token '{tok}'."
                    ));
                }
                if lower != "'self'"
                    && lower != "'none'"
                    && lower != "'wasm-unsafe-eval'"
                    && !lower.starts_with("http://localhost")
                    && !lower.starts_with("http://127.0.0.1")
                {
                    return Err(format!(
                        "MV3 CSP directive '{dir}' forbids remote or insecure source '{tok}'."
                    ));
                }
            }
        }
        Ok(())
    }
}

fn parse_directives(raw: &str) -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    for part in raw.split(';') {
        let mut tokens = part.split_ascii_whitespace();
        let Some(name) = tokens.next() else {
            continue;
        };
        let key = name.to_ascii_lowercase();
        let values: Vec<String> = tokens.map(str::to_owned).collect();
        map.entry(key).or_insert(values);
    }
    map
}

fn effective_origin(url: &Url) -> String {
    if url.scheme() == "chrome-extension"
        && let Some(host) = url.host_str()
    {
        return format!("chrome-extension://{}", host.to_ascii_lowercase());
    }
    url.origin().ascii_serialization()
}

fn source_list_matches(sources: &[String], url: &Url, own_origin: &str) -> bool {
    let url_origin = effective_origin(url);
    for src in sources {
        let lower = src.to_ascii_lowercase();
        match lower.as_str() {
            "'none'" => return false,
            "'self'" => {
                if url_origin == own_origin {
                    return true;
                }
            }
            "*" => {
                if url_origin == own_origin
                    || matches!(url.scheme(), "http" | "https" | "ws" | "wss")
                {
                    return true;
                }
            }
            _ if lower.ends_with(':') => {
                let scheme = &lower[..lower.len() - 1];
                if url.scheme() == scheme {
                    return true;
                }
            }
            _ => {
                if url.as_str().starts_with(src.as_str()) || url_origin == lower {
                    return true;
                }
            }
        }
    }
    false
}
