//! GitHub Release discovery and WinHTTP streaming downloads with cancellation and speed reporting.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use serde::Deserialize;

use crate::cli::Edition;

pub const DEFAULT_API_BASE: &str = "https://api.github.com/repos/Quorafind/verve";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleasePlan {
    pub version: String,
    pub tag: String,
    pub archive_name: String,
    pub archive_url: String,
    pub archive_size: u64,
    pub shasums_url: Option<String>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// Returns the current Windows architecture token used in Verve Browser release asset names.
pub fn target_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    }
}

/// Selects the matching browser release and archive asset from a GitHub Releases JSON response.
/// Accepts either a JSON array (`/releases`) or a single release object (`/releases/tags/...`).
pub fn select_release(
    json: &str,
    edition: Edition,
    arch: &str,
    requested_version: Option<&str>,
) -> Result<ReleasePlan, String> {
    let releases: Vec<GhRelease> = if json.trim_start().starts_with('[') {
        serde_json::from_str(json)
            .map_err(|err| format!("failed to parse GitHub releases JSON: {err}"))?
    } else {
        let one: GhRelease = serde_json::from_str(json)
            .map_err(|err| format!("failed to parse GitHub release JSON: {err}"))?;
        vec![one]
    };

    for rel in releases {
        if rel.draft {
            continue;
        }
        let Some(ver) = rel.tag_name.strip_prefix("browser-v") else {
            continue;
        };
        if let Some(want) = requested_version {
            if ver != want {
                continue;
            }
        } else if rel.prerelease {
            continue;
        }
        let standard = Edition::standard_for(ver);
        let selected = if requested_version.is_some() {
            edition
        } else {
            standard
        };
        let archive_name = selected.archive_name(ver, arch);
        let Some(asset) = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(&archive_name))
        else {
            if requested_version.is_some() || standard == Edition::Rune {
                return Err(format!(
                    "release {} does not include asset '{archive_name}'",
                    rel.tag_name
                ));
            }
            continue;
        };
        let shasums_url = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("SHASUMS256.txt"))
            .map(|a| a.browser_download_url.clone());
        return Ok(ReleasePlan {
            version: ver.to_owned(),
            tag: rel.tag_name,
            archive_name,
            archive_url: asset.browser_download_url.clone(),
            archive_size: asset.size,
            shasums_url,
        });
    }

    match requested_version {
        Some(v) => Err(format!(
            "release browser-v{v} not found for {} ({arch})",
            edition.id()
        )),
        None => Err(format!(
            "no published Verve Browser release found for {} ({arch})",
            edition.id()
        )),
    }
}

/// Resolves the latest (or specifically requested) release from GitHub API or a custom `--api-base`.
pub fn fetch_release_plan(
    api_base: &str,
    edition: Edition,
    requested_version: Option<&str>,
    cancel: &AtomicBool,
) -> Result<ReleasePlan, String> {
    let url = match requested_version {
        Some(ver) => format!("{api_base}/releases/tags/browser-v{ver}"),
        None => format!("{api_base}/releases?per_page=20"),
    };
    let json = http_get_text(&url, cancel)?;
    select_release(&json, edition, target_arch(), requested_version)
}

#[cfg(windows)]
pub fn http_get_text(url: &str, cancel: &AtomicBool) -> Result<String, String> {
    let mut bytes = Vec::new();
    winhttp::fetch(url, cancel, |chunk, _| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })?;
    String::from_utf8(bytes).map_err(|err| format!("server returned non-UTF-8 response: {err}"))
}

#[cfg(windows)]
pub fn http_download_file(
    url: &str,
    dest: &Path,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<u64, String> {
    use std::fs::File;
    use std::io::Write;

    let mut file =
        File::create(dest).map_err(|err| format!("failed to create download file: {err}"))?;
    let mut downloaded = 0u64;
    let result = winhttp::fetch(url, cancel, |chunk, total| {
        file.write_all(chunk)
            .map_err(|err| format!("failed to write downloaded bytes: {err}"))?;
        downloaded += chunk.len() as u64;
        on_progress(downloaded, total);
        Ok(())
    });
    if let Err(err) = result {
        drop(file);
        let _ = std::fs::remove_file(dest);
        return Err(err);
    }
    file.flush()
        .map_err(|err| format!("failed to flush downloaded archive: {err}"))?;
    Ok(downloaded)
}

#[cfg(not(windows))]
pub fn http_get_text(_url: &str, _cancel: &AtomicBool) -> Result<String, String> {
    Err("WinHTTP networking is only available on Windows".to_owned())
}

#[cfg(not(windows))]
pub fn http_download_file(
    _url: &str,
    _dest: &Path,
    _cancel: &AtomicBool,
    _on_progress: impl FnMut(u64, u64),
) -> Result<u64, String> {
    Err("WinHTTP networking is only available on Windows".to_owned())
}

#[cfg(windows)]
mod winhttp {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::{
        URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ADDREQ_FLAG_ADD,
        WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS,
        WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_FLAG_NUMBER64,
        WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect,
        WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData,
        WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
    };

    const INTERNET_SCHEME_HTTPS: i32 = 2;

    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Handle owns a valid WinHTTP HINTERNET handle.
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn last_err(ctx: &str) -> String {
        // SAFETY: GetLastError has no safety preconditions.
        let code = unsafe { GetLastError() };
        format!("{ctx} (WinHTTP error {code})")
    }

    struct ParsedUrl {
        host: String,
        port: u16,
        path: String,
        secure: bool,
    }

    fn crack_url(url: &str) -> Result<ParsedUrl, String> {
        let wide_url = wide(url);
        let mut host_buf = vec![0u16; 512];
        let mut path_buf = vec![0u16; 2048];
        let mut extra_buf = vec![0u16; 2048];
        let mut comps = URL_COMPONENTS {
            dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
            lpszScheme: null_mut(),
            dwSchemeLength: 0,
            nScheme: 0,
            lpszHostName: host_buf.as_mut_ptr(),
            dwHostNameLength: host_buf.len() as u32,
            nPort: 0,
            lpszUserName: null_mut(),
            dwUserNameLength: 0,
            lpszPassword: null_mut(),
            dwPasswordLength: 0,
            lpszUrlPath: path_buf.as_mut_ptr(),
            dwUrlPathLength: path_buf.len() as u32,
            lpszExtraInfo: extra_buf.as_mut_ptr(),
            dwExtraInfoLength: extra_buf.len() as u32,
        };
        // SAFETY: All buffer pointers and lengths in `comps` are valid for the call duration.
        let cracked = unsafe {
            WinHttpCrackUrl(
                wide_url.as_ptr(),
                (wide_url.len() - 1) as u32,
                0,
                &mut comps,
            )
        };
        if cracked == 0 {
            return Err(last_err(&format!("invalid download URL '{url}'")));
        }
        let host = String::from_utf16_lossy(&host_buf[..comps.dwHostNameLength as usize]);
        let mut path = String::from_utf16_lossy(&path_buf[..comps.dwUrlPathLength as usize]);
        if comps.dwExtraInfoLength > 0 {
            path.push_str(&String::from_utf16_lossy(
                &extra_buf[..comps.dwExtraInfoLength as usize],
            ));
        }
        if path.is_empty() {
            path.push('/');
        }
        Ok(ParsedUrl {
            host,
            port: comps.nPort,
            path,
            secure: comps.nScheme == INTERNET_SCHEME_HTTPS,
        })
    }

    fn query_response_headers(req: &Handle, parsed: &ParsedUrl) -> Result<u64, String> {
        let mut status_code: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        // SAFETY: Valid request handle and output u32 buffer.
        let got_status = unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&mut status_code as *mut u32).cast::<c_void>(),
                &mut status_len,
                null_mut(),
            )
        };
        if got_status == 0 {
            return Err(last_err("failed to read HTTP status code"));
        }
        if !(200..300).contains(&status_code) {
            return Err(format!(
                "HTTP {status_code} from {}{}",
                parsed.host, parsed.path
            ));
        }
        let mut content_len: u64 = 0;
        let mut cl_size = std::mem::size_of::<u64>() as u32;
        // SAFETY: Valid request handle and output u64 buffer.
        let has_len = unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER64,
                null(),
                (&mut content_len as *mut u64).cast::<c_void>(),
                &mut cl_size,
                null_mut(),
            )
        };
        Ok(if has_len != 0 { content_len } else { 0 })
    }

    pub fn fetch(
        url: &str,
        cancel: &AtomicBool,
        on_chunk: impl FnMut(&[u8], u64) -> Result<(), String>,
    ) -> Result<(), String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_owned());
        }
        let parsed = crack_url(url)?;
        let agent = wide(concat!("VerveBrowserSetup/", env!("CARGO_PKG_VERSION")));
        // SAFETY: Null-terminated UTF-16 user-agent string; default proxy configuration.
        let session = Handle(unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                null(),
                null(),
                0,
            )
        });
        if session.0.is_null() {
            return Err(last_err("failed to initialize WinHTTP session"));
        }
        // SAFETY: Valid session handle; generous timeouts for large binary downloads.
        unsafe {
            WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 60_000);
        }

        let host_w = wide(&parsed.host);
        // SAFETY: Valid session handle and null-terminated host name.
        let conn = Handle(unsafe { WinHttpConnect(session.0, host_w.as_ptr(), parsed.port, 0) });
        if conn.0.is_null() {
            return Err(last_err(&format!("failed to connect to {}", parsed.host)));
        }

        let verb = wide("GET");
        let path_w = wide(&parsed.path);
        let flags = if parsed.secure {
            WINHTTP_FLAG_SECURE
        } else {
            0
        };
        // SAFETY: Valid connection handle and null-terminated verb/path.
        let req = Handle(unsafe {
            WinHttpOpenRequest(
                conn.0,
                verb.as_ptr(),
                path_w.as_ptr(),
                null(),
                null(),
                null(),
                flags,
            )
        });
        if req.0.is_null() {
            return Err(last_err("failed to open HTTP request"));
        }

        let redirect_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS;
        let headers = wide("Accept: application/vnd.github+json\r\n");
        // SAFETY: Valid request handle; sets redirect policy, Accept header, and executes request.
        let sent = unsafe {
            WinHttpSetOption(
                req.0,
                WINHTTP_OPTION_REDIRECT_POLICY,
                (&redirect_policy as *const u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
            WinHttpAddRequestHeaders(
                req.0,
                headers.as_ptr(),
                (headers.len() - 1) as u32,
                WINHTTP_ADDREQ_FLAG_ADD,
            );
            WinHttpSendRequest(req.0, null(), 0, null(), 0, 0, 0)
        };
        if sent == 0 {
            return Err(last_err(&format!(
                "network request to {} failed",
                parsed.host
            )));
        }
        // SAFETY: Valid request handle after WinHttpSendRequest succeeded.
        if unsafe { WinHttpReceiveResponse(req.0, null_mut()) } == 0 {
            return Err(last_err(&format!("no response from {}", parsed.host)));
        }

        let total = query_response_headers(&req, &parsed)?;
        read_response_stream(&req, total, cancel, on_chunk)
    }

    fn read_response_stream(
        req: &Handle,
        total: u64,
        cancel: &AtomicBool,
        mut on_chunk: impl FnMut(&[u8], u64) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".to_owned());
            }
            let mut read: u32 = 0;
            // SAFETY: Valid request handle and writable slice buffer.
            let ok = unsafe {
                WinHttpReadData(
                    req.0,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf.len() as u32,
                    &mut read,
                )
            };
            if ok == 0 {
                return Err(last_err("download interrupted"));
            }
            if read == 0 {
                break;
            }
            on_chunk(&buf[..read as usize], total)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_both_editions_without_falling_back_to_preview() {
        let releases = r#"[
            {"tag_name":"browser-v0.2.4","draft":false,"prerelease":false,"assets":[
                {"name":"verve-browser-v0.2.4-win32-x64.zip","browser_download_url":"https://example/standard.zip","size":10}
            ]},
            {"tag_name":"browser-v0.2.3","draft":false,"prerelease":false,"assets":[
                {"name":"verve-browser-rune-v0.2.3-win32-arm64.zip","browser_download_url":"https://example/preview.zip","size":10}
            ]}
        ]"#;
        for edition in [Edition::Gpui, Edition::Rune] {
            let plan = select_release(releases, edition, "x64", None).unwrap();
            assert_eq!(plan.archive_name, "verve-browser-v0.2.4-win32-x64.zip");
            assert!(select_release(releases, edition, "arm64", None).is_err());
        }
    }

    #[test]
    fn selects_latest_browser_release_skipping_electron_and_drafts() {
        let payload = r#"[
            {"tag_name":"electron-v39.2.0-verve.6","draft":false,"prerelease":false,"assets":[]},
            {"tag_name":"browser-v0.2.2","draft":true,"prerelease":false,"assets":[
                {"name":"verve-browser-v0.2.2-win32-x64.zip","browser_download_url":"https://example/draft.zip","size":10}
            ]},
            {"tag_name":"browser-v0.2.1","draft":false,"prerelease":false,"assets":[
                {"name":"verve-browser-v0.2.1-win32-x64.zip","browser_download_url":"https://example/gpui.zip","size":57000000},
                {"name":"verve-browser-rune-v0.2.1-win32-x64.zip","browser_download_url":"https://example/rune.zip","size":78000000},
                {"name":"SHASUMS256.txt","browser_download_url":"https://example/SHASUMS256.txt","size":900}
            ]}
        ]"#;
        let gpui = select_release(payload, Edition::Gpui, "x64", None).expect("gpui plan");
        assert_eq!(gpui.version, "0.2.1");
        assert_eq!(gpui.archive_url, "https://example/gpui.zip");
        assert_eq!(
            gpui.shasums_url.as_deref(),
            Some("https://example/SHASUMS256.txt")
        );

        let rune = select_release(payload, Edition::Rune, "x64", Some("0.2.1")).expect("rune plan");
        assert_eq!(rune.archive_name, "verve-browser-rune-v0.2.1-win32-x64.zip");
        assert_eq!(rune.archive_url, "https://example/rune.zip");
    }
}
