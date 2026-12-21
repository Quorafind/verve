//! Proxy detection for `verve-browser`: honors `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY` environment
//! variables first, and falls back to the OS system proxy (WinHTTP Internet Options on Windows).

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use verve::ProxyEnv;

/// How long an OS system proxy lookup (e.g. WinHTTP registry query) is cached before re-probing.
/// Process environment variables are always read live so runtime overrides and tests take effect
/// immediately.
const SYSTEM_PROXY_TTL: Duration = Duration::from_secs(30);

type SystemProxyEntry = (Instant, Option<ProxyEnv>);

static SYSTEM_PROXY_CACHE: Mutex<Option<SystemProxyEntry>> = Mutex::new(None);

/// Detects the active proxy configuration for a new browser tab runtime.
pub fn detect() -> Option<ProxyEnv> {
    let env = ProxyEnv::from_process_vars();
    if env.http_proxy.is_some() || env.https_proxy.is_some() {
        return Some(env);
    }
    cached_system_proxy(
        &SYSTEM_PROXY_CACHE,
        Instant::now(),
        SYSTEM_PROXY_TTL,
        system_proxy,
    )
}

fn cached_system_proxy(
    cache: &Mutex<Option<SystemProxyEntry>>,
    now: Instant,
    ttl: Duration,
    probe: impl FnOnce() -> Option<ProxyEnv>,
) -> Option<ProxyEnv> {
    {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, value)) = guard.as_ref()
            && now.saturating_duration_since(*at) < ttl
        {
            return value.clone();
        }
    }
    let fresh = probe();
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = Some((now, fresh.clone()));
    fresh
}

/// Parses WinHTTP / system proxy strings (`lpszProxy`, `lpszProxyBypass`) into a [`ProxyEnv`].
///
/// Accepts either a single host (`"127.0.0.1:7890"`) or semicolon-separated scheme mappings
/// (`"http=127.0.0.1:7890;https=127.0.0.1:7891"`), ignoring unsupported schemes such as `socks=`.
#[cfg(any(windows, test))]
pub(crate) fn parse_system_proxy(proxy_rules: &str, bypass_rules: &str) -> Option<ProxyEnv> {
    let rules = proxy_rules.trim();
    if rules.is_empty() {
        return None;
    }
    let mut http_proxy = None;
    let mut https_proxy = None;
    if rules.contains('=') {
        for part in rules.split([';', ' ']) {
            let Some((scheme, addr)) = part.trim().split_once('=') else {
                continue;
            };
            let addr = addr.trim();
            if addr.is_empty() {
                continue;
            }
            if scheme.eq_ignore_ascii_case("http") {
                http_proxy = Some(addr.to_owned());
            } else if scheme.eq_ignore_ascii_case("https") {
                https_proxy = Some(addr.to_owned());
            }
        }
    } else if !rules.starts_with("socks") {
        http_proxy = Some(rules.to_owned());
        https_proxy = Some(rules.to_owned());
    }
    if http_proxy.is_none() && https_proxy.is_none() {
        return None;
    }
    let no_proxy = convert_bypass_list(bypass_rules);
    Some(ProxyEnv {
        http_proxy,
        https_proxy,
        no_proxy,
    })
}

/// Converts a semicolon- or comma-separated OS proxy bypass list (including Windows wildcards like
/// `127.*`, `192.168.*`, and `<local>`) into a comma-separated `NO_PROXY` string.
#[cfg(any(windows, test))]
fn convert_bypass_list(raw: &str) -> Option<String> {
    let mut entries: Vec<String> = Vec::new();
    for item in raw.split([';', ',']) {
        let entry = item.trim();
        if entry.is_empty() {
            continue;
        }
        if entry.eq_ignore_ascii_case("<local>") {
            for local in ["localhost", "127.0.0.0/8", "::1"] {
                entries.push(local.to_owned());
            }
            continue;
        }
        if let Some(cidr) = ipv4_wildcard_to_cidr(entry) {
            entries.push(cidr);
        } else {
            entries.push(entry.to_owned());
        }
    }
    (!entries.is_empty()).then(|| entries.join(","))
}

/// Translates Windows IPv4 prefix wildcards (`127.*`, `192.168.*`, `10.0.1.*`) into CIDR blocks.
#[cfg(any(windows, test))]
fn ipv4_wildcard_to_cidr(entry: &str) -> Option<String> {
    let prefix = entry.strip_suffix(".*")?;
    let octets: Vec<u8> = prefix
        .split('.')
        .map(|part| part.parse::<u8>().ok())
        .collect::<Option<Vec<_>>>()?;
    match octets.as_slice() {
        [a] => Some(format!("{a}.0.0.0/8")),
        [a, b] => Some(format!("{a}.{b}.0.0/16")),
        [a, b, c] => Some(format!("{a}.{b}.{c}.0/24")),
        _ => None,
    }
}

#[cfg(windows)]
fn system_proxy() -> Option<ProxyEnv> {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::Networking::WinHttp::{
        WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WinHttpGetIEProxyConfigForCurrentUser,
    };

    /// Copies a WinHTTP `GlobalAlloc` UTF-16 string and releases it.
    ///
    /// # Safety
    ///
    /// `ptr` must be null or point to a NUL-terminated UTF-16 buffer allocated via `GlobalAlloc`.
    unsafe fn take_wide(ptr: *mut u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: `ptr` is non-null and NUL-terminated per WinHTTP contract; copied before freeing.
        unsafe {
            let len = (0..).take_while(|&i| *ptr.add(i) != 0).count();
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            GlobalFree(ptr.cast());
            text
        }
    }

    let mut config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG {
        fAutoDetect: 0,
        lpszAutoConfigUrl: std::ptr::null_mut(),
        lpszProxy: std::ptr::null_mut(),
        lpszProxyBypass: std::ptr::null_mut(),
    };
    // SAFETY: `config` is a valid out-parameter; returned string buffers are freed via `take_wide`.
    let (proxy, bypass) = unsafe {
        if WinHttpGetIEProxyConfigForCurrentUser(&mut config) == 0 {
            return None;
        }
        drop(take_wide(config.lpszAutoConfigUrl));
        (
            take_wide(config.lpszProxy),
            take_wide(config.lpszProxyBypass),
        )
    };
    parse_system_proxy(&proxy, &bypass)
}

#[cfg(not(windows))]
fn system_proxy() -> Option<ProxyEnv> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_host_windows_proxy_and_converts_wildcards() {
        let env = parse_system_proxy(
            "127.0.0.1:7890",
            "localhost;127.*;192.168.*;10.*;172.16.*;<local>",
        )
        .expect("proxy env");
        assert_eq!(env.http_proxy.as_deref(), Some("127.0.0.1:7890"));
        assert_eq!(env.https_proxy.as_deref(), Some("127.0.0.1:7890"));
        let no_proxy = env.no_proxy.as_deref().expect("no_proxy");
        assert!(no_proxy.contains("127.0.0.0/8"));
        assert!(no_proxy.contains("192.168.0.0/16"));
        assert!(no_proxy.contains("10.0.0.0/8"));
        assert!(no_proxy.contains("172.16.0.0/16"));
        assert!(no_proxy.contains("::1"));
    }

    #[test]
    fn parses_scheme_specific_proxy_rules() {
        let env = parse_system_proxy(
            "http=127.0.0.1:8080;https=127.0.0.1:8443;socks=127.0.0.1:1080",
            "*.corp.local",
        )
        .expect("scheme proxy");
        assert_eq!(env.http_proxy.as_deref(), Some("127.0.0.1:8080"));
        assert_eq!(env.https_proxy.as_deref(), Some("127.0.0.1:8443"));
        assert_eq!(env.no_proxy.as_deref(), Some("*.corp.local"));
        assert!(parse_system_proxy("", "").is_none());
        assert!(parse_system_proxy("socks=127.0.0.1:1080", "").is_none());
    }

    #[test]
    fn caches_system_proxy_within_ttl_and_refreshes_after_expiry() {
        let cache = Mutex::new(None);
        let ttl = Duration::from_secs(30);
        let t0 = Instant::now();
        let mut calls = 0usize;

        let first = cached_system_proxy(&cache, t0, ttl, || {
            calls += 1;
            None
        });
        assert!(first.is_none());
        assert_eq!(calls, 1);

        // Negative results are also cached inside the TTL window.
        let second = cached_system_proxy(&cache, t0 + Duration::from_secs(10), ttl, || {
            calls += 1;
            parse_system_proxy("127.0.0.1:7890", "")
        });
        assert!(second.is_none());
        assert_eq!(calls, 1);

        // Once the TTL elapses, the probe runs again and caches the updated proxy.
        let third = cached_system_proxy(&cache, t0 + ttl, ttl, || {
            calls += 1;
            parse_system_proxy("127.0.0.1:7890", "")
        });
        assert_eq!(
            third.as_ref().and_then(|p| p.http_proxy.as_deref()),
            Some("127.0.0.1:7890")
        );
        assert_eq!(calls, 2);

        let fourth = cached_system_proxy(&cache, t0 + ttl + Duration::from_secs(5), ttl, || {
            calls += 1;
            None
        });
        assert_eq!(
            fourth.as_ref().and_then(|p| p.http_proxy.as_deref()),
            Some("127.0.0.1:7890")
        );
        assert_eq!(calls, 2);
    }
}
