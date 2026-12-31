//! Window-independent data collectors for DevTools Storage, Cache, and Files tabs.
//!
//! Combines authoritative host-side state (cookies, extension storage/memory/VFS, HTTP & code
//! cache directories, profile paths) with an optional read-only active-page probe for
//! `localStorage`, `sessionStorage`, `IndexedDB`, and loaded DOM resources.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use url::Url;
use verve_extensions::{CookieFilter, ExtensionId, StorageAreaKind};

use crate::cookies::BrowserCookies;
use crate::diag;
use crate::locations::{Location, Locations};

/// Configured HTTP memory cache cap in bytes (16 MiB).
pub const HTTP_MEMORY_CACHE_CAP: u64 = 16 * 1024 * 1024;
/// Configured HTTP disk cache cap in bytes (128 MiB).
pub const HTTP_DISK_CACHE_CAP: u64 = 128 * 1024 * 1024;

const MAX_SCAN_FILES: usize = 512;
const MAX_PREVIEW_BYTES: usize = 16 * 1024;
const MAX_PREVIEW_LINES: usize = 140;

/// Read-only JavaScript probe evaluated on the active tab to collect page-side storage and DOM
/// asset metadata without mutating document state.
pub const PAGE_INSPECT_SCRIPT: &str = r#"(() => {
    const cap = (s, n) => {
        const str = String(s ?? '');
        return str.length > n ? str.slice(0, n) + '…' : str;
    };
    const readArea = (area) => {
        const out = [];
        try {
            if (!area) return out;
            const len = Math.min(area.length || 0, 120);
            for (let i = 0; i < len; i++) {
                const k = area.key(i);
                if (k == null) continue;
                const v = area.getItem(k) ?? '';
                out.push({ key: cap(k, 160), value: cap(v, 240), bytes: k.length + v.length });
            }
        } catch (_) {}
        return out;
    };
    const resources = [];
    const pushRes = (kind, name, detail, bytes) => {
        if (resources.length < 180) {
            resources.push({ kind, name: cap(name, 220), detail: cap(detail, 140), bytes: bytes || 0 });
        }
    };
    try {
        const htmlLen = document.documentElement ? document.documentElement.outerHTML.length : 0;
        pushRes('DOC', location.href || document.URL || '', document.title || 'Document', htmlLen);
        document.querySelectorAll('link[href]').forEach((el) => {
            const rel = (el.getAttribute('rel') || 'link').toLowerCase();
            const kind = rel.includes('stylesheet') ? 'CSS' : 'LINK';
            pushRes(kind, el.getAttribute('href') || '', rel, 0);
        });
        document.querySelectorAll('style').forEach((el, idx) => {
            const cls = el.className ? '.' + String(el.className).trim().replace(/\s+/g, '.') : '';
            const txt = el.textContent || '';
            const kind = cls.includes('darkreader') ? 'EXT' : 'STYLE';
            pushRes(kind, `<style#${idx + 1}${cls}>`, cls || 'inline stylesheet', txt.length);
        });
        document.querySelectorAll('script[src]').forEach((el) => {
            pushRes('JS', el.getAttribute('src') || '', el.type || 'text/javascript', 0);
        });
        document.querySelectorAll('img[src]').forEach((el) => {
            const src = el.getAttribute('src') || '';
            const dims = el.naturalWidth ? `${el.naturalWidth}x${el.naturalHeight}` : 'img';
            pushRes('IMG', src.startsWith('data:') ? 'data:image/...' : src, dims, src.length);
        });
    } catch (_) {}
    return JSON.stringify({
        origin: (() => { try { return location.origin || ''; } catch (_) { return ''; } })(),
        url: (() => { try { return location.href || ''; } catch (_) { return ''; } })(),
        title: (() => { try { return document.title || ''; } catch (_) { return ''; } })(),
        htmlBytes: (() => { try { return document.documentElement ? document.documentElement.outerHTML.length : 0; } catch (_) { return 0; } })(),
        localStorage: readArea(typeof localStorage !== 'undefined' ? localStorage : null),
        sessionStorage: readArea(typeof sessionStorage !== 'undefined' ? sessionStorage : null),
        resources,
    });
})()"#;

/// One Cookie row rendered in the Storage tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CookieRow {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: String,
    pub url: String,
    pub matches_active: bool,
}

/// One key/value entry from `localStorage` or `sessionStorage`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct KvRow {
    pub key: String,
    pub value: String,
    #[serde(default)]
    pub bytes: usize,
}

/// One IndexedDB database summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdbRow {
    pub origin: String,
    pub name: String,
    pub version: u64,
}

/// One Chrome extension's storage usage summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtStorageRow {
    pub id: ExtensionId,
    pub name: String,
    pub local_keys: usize,
    pub sync_keys: usize,
    pub session_keys: usize,
    pub bytes: u64,
}

/// Combined snapshot rendered by the DevTools Storage tab.
#[derive(Clone, Debug, Default)]
pub struct StorageSnapshot {
    pub origin: String,
    pub cookies: Vec<CookieRow>,
    pub local_storage: Vec<KvRow>,
    pub session_storage: Vec<KvRow>,
    pub indexed_db: Vec<IdbRow>,
    pub extensions: Vec<ExtStorageRow>,
}

/// One disk file entry shown in the Cache tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskFileRow {
    pub category: &'static str,
    pub name: String,
    pub bytes: u64,
}

/// One installed Chrome extension's memory and cache usage row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtCacheRow {
    pub id: ExtensionId,
    pub name: String,
    pub version: String,
    pub worker_rss_bytes: u64,
    pub dnr_bytes: u64,
    pub storage_bytes: u64,
    pub total_bytes: u64,
    pub limit_bytes: u64,
    pub suspended: bool,
    pub dnr_rules: usize,
}

/// Combined snapshot rendered by the DevTools Cache tab.
#[derive(Clone, Debug, Default)]
pub struct CacheSnapshot {
    pub process_private_mb: Option<f64>,
    pub http_disk_dir: Option<String>,
    pub http_disk_files: usize,
    pub http_disk_bytes: u64,
    pub code_cache_dir: Option<String>,
    pub code_cache_files: usize,
    pub code_cache_bytes: u64,
    pub top_files: Vec<DiskFileRow>,
    pub extensions: Vec<ExtCacheRow>,
}

/// One resource discovered in the active page DOM.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PageResourceRow {
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub bytes: usize,
}

/// One file inside an installed Chrome extension's VFS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtFileRow {
    pub extension_id: ExtensionId,
    pub extension_name: String,
    pub rel_path: String,
    pub bytes: u64,
}

/// One browser data/storage directory on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserPathRow {
    pub label: &'static str,
    pub path: String,
    pub files: usize,
    pub bytes: u64,
    pub exists: bool,
}

/// Inline text preview of a selected extension file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePreview {
    pub title: String,
    pub bytes: u64,
    pub lines: Vec<String>,
    pub truncated: bool,
}

/// Combined snapshot rendered by the DevTools Files tab.
#[derive(Clone, Debug, Default)]
pub struct FilesSnapshot {
    pub page_url: String,
    pub page_title: String,
    pub html_bytes: usize,
    pub page_resources: Vec<PageResourceRow>,
    pub extension_files: Vec<ExtFileRow>,
    pub browser_paths: Vec<BrowserPathRow>,
    pub preview: Option<FilePreview>,
}

/// Parsed payload returned by [`PAGE_INSPECT_SCRIPT`].
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageInspectPayload {
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub html_bytes: usize,
    #[serde(default)]
    pub local_storage: Vec<KvRow>,
    #[serde(default)]
    pub session_storage: Vec<KvRow>,
    #[serde(default)]
    pub resources: Vec<PageResourceRow>,
}

/// Parses the string value returned by `eval_console(PAGE_INSPECT_SCRIPT)`.
pub fn parse_page_inspect(raw: &str) -> Option<PageInspectPayload> {
    let trimmed = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<PageInspectPayload>(trimmed) {
        return Some(parsed);
    }
    // `eval_console` may format string results wrapped in quotes or escaped JSON.
    let unquoted: String = serde_json::from_str(trimmed).ok()?;
    serde_json::from_str(&unquoted).ok()
}

/// Builds a fresh host-side [`StorageSnapshot`] for `active_url`, optionally merged with the most
/// recent [`PageInspectPayload`] from the active tab.
pub fn collect_storage(
    cookies: &BrowserCookies,
    active_url: &str,
    page: Option<&PageInspectPayload>,
) -> StorageSnapshot {
    let parsed_url = Url::parse(active_url).ok();
    let active_host = parsed_url
        .as_ref()
        .and_then(Url::host_str)
        .map(str::to_ascii_lowercase);
    let origin = page
        .map(|p| p.origin.clone())
        .filter(|o| !o.is_empty())
        .or_else(|| parsed_url.as_ref().map(origin_label))
        .unwrap_or_else(|| active_url.to_owned());

    let mut cookie_rows: Vec<CookieRow> = cookies
        .query_extension_cookies(&CookieFilter::default())
        .into_iter()
        .map(|rec| {
            let domain_clean = rec.domain.trim_start_matches('.').to_ascii_lowercase();
            let matches_active = active_host
                .as_deref()
                .is_some_and(|h| h == domain_clean || h.ends_with(&format!(".{domain_clean}")));
            let scheme = if rec.secure { "https" } else { "http" };
            let url = format!("{scheme}://{domain_clean}{}", rec.path);
            CookieRow {
                name: rec.name,
                value: truncate_text(&rec.value, 160),
                domain: rec.domain,
                path: rec.path,
                secure: rec.secure,
                http_only: rec.http_only,
                same_site: rec.same_site,
                url,
                matches_active,
            }
        })
        .collect();
    cookie_rows.sort_by(|a, b| {
        b.matches_active
            .cmp(&a.matches_active)
            .then_with(|| a.domain.cmp(&b.domain))
            .then_with(|| a.name.cmp(&b.name))
    });

    let mgr = cookies.extensions().manager();
    let storage = mgr.storage();
    let ext_rows = mgr
        .list()
        .into_iter()
        .map(|ext| {
            let local_keys = storage
                .read_items(&ext.id, StorageAreaKind::Local, None)
                .len();
            let sync_keys = storage
                .read_items(&ext.id, StorageAreaKind::Sync, None)
                .len();
            let session_keys = storage
                .read_items(&ext.id, StorageAreaKind::Session, None)
                .len();
            let bytes = storage.estimated_bytes_for_extension(&ext.id) as u64;
            ExtStorageRow {
                id: ext.id,
                name: ext.name,
                local_keys,
                sync_keys,
                session_keys,
                bytes,
            }
        })
        .collect();

    StorageSnapshot {
        origin,
        cookies: cookie_rows,
        local_storage: page.map_or_else(Vec::new, |p| p.local_storage.clone()),
        session_storage: page.map_or_else(Vec::new, |p| p.session_storage.clone()),
        indexed_db: Vec::new(),
        extensions: ext_rows,
    }
}

/// Deletes one cookie from the active profile jar (used by Storage tab row delete button).
pub fn remove_cookie(cookies: &BrowserCookies, url: &str, name: &str) -> bool {
    cookies
        .remove_extension_cookie(url, name)
        .ok()
        .flatten()
        .is_some()
}

/// Builds a fresh [`CacheSnapshot`] covering process memory, HTTP/code disk caches, and Chrome
/// extension memory/compression caps.
pub fn collect_cache(cookies: &BrowserCookies, locations: Option<&Locations>) -> CacheSnapshot {
    let http_dir = resolve_cache_dir("VERVE_CACHE_DIR", "http_cache", locations);
    let code_dir = resolve_cache_dir("VERVE_CODE_CACHE", "code_cache", locations);

    let mut top_files = Vec::new();
    let (http_disk_files, http_disk_bytes) = http_dir
        .as_deref()
        .map(|p| scan_dir_stats(p, "HTTP", &mut top_files))
        .unwrap_or((0, 0));
    let (code_cache_files, code_cache_bytes) = code_dir
        .as_deref()
        .map(|p| scan_dir_stats(p, "JS", &mut top_files))
        .unwrap_or((0, 0));
    top_files.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
    top_files.truncate(60);

    let mgr = cookies.extensions().manager();
    let summaries = mgr.list();
    let snaps = mgr.memory_snapshots();
    let dnr_total = mgr.dnr().compiled_rule_count();
    let ext_count = summaries.len();
    let extensions = summaries
        .into_iter()
        .map(|summary| {
            let snap = snaps.iter().find(|s| s.extension_id == summary.id);
            let (worker_rss_bytes, dnr_bytes, storage_bytes, total_bytes, limit_bytes, suspended) =
                match snap {
                    Some(s) => (
                        s.worker_rss_bytes,
                        s.host_dnr_bytes,
                        s.host_storage_bytes,
                        s.total_bytes,
                        s.limit_bytes,
                        s.worker_suspended,
                    ),
                    None => (
                        0,
                        0,
                        0,
                        summary.memory_bytes,
                        summary.memory_limit_bytes,
                        summary.worker_suspended,
                    ),
                };
            let dnr_rules = if ext_count == 1 { dnr_total } else { 0 };
            ExtCacheRow {
                id: summary.id,
                name: summary.name,
                version: summary.version,
                worker_rss_bytes,
                dnr_bytes,
                storage_bytes,
                total_bytes,
                limit_bytes,
                suspended,
                dnr_rules,
            }
        })
        .collect();

    CacheSnapshot {
        process_private_mb: diag::process_private_mb().or_else(|| {
            verve_extensions::sandbox::os::current_process_memory_bytes()
                .filter(|&b| b > 0)
                .map(|b| b as f64 / (1024.0 * 1024.0))
        }),
        http_disk_dir: http_dir.map(|p| p.display().to_string()),
        http_disk_files,
        http_disk_bytes,
        code_cache_dir: code_dir.map(|p| p.display().to_string()),
        code_cache_files,
        code_cache_bytes,
        top_files,
        extensions,
    }
}

/// Builds a fresh [`FilesSnapshot`] covering active page DOM resources, installed Chrome
/// extension package VFS files, and browser data paths.
pub fn collect_files(
    cookies: &BrowserCookies,
    locations: Option<&Locations>,
    profile_id: u64,
    active_url: &str,
    active_title: &str,
    page: Option<&PageInspectPayload>,
    existing_preview: Option<FilePreview>,
) -> FilesSnapshot {
    let mgr = cookies.extensions().manager();
    let mut extension_files = Vec::new();
    for summary in mgr.list() {
        if let Some(ctx) = mgr.context_of(&summary.id) {
            for (rel_path, bytes) in ctx.vfs.list_files(120) {
                extension_files.push(ExtFileRow {
                    extension_id: summary.id.clone(),
                    extension_name: summary.name.clone(),
                    rel_path,
                    bytes,
                });
            }
        }
    }

    let browser_paths = collect_browser_paths(locations, profile_id);

    let (page_url, page_title, html_bytes, page_resources) = match page {
        Some(p) => (
            if p.url.is_empty() {
                active_url.to_owned()
            } else {
                p.url.clone()
            },
            if p.title.is_empty() {
                active_title.to_owned()
            } else {
                p.title.clone()
            },
            p.html_bytes,
            p.resources.clone(),
        ),
        None => (
            active_url.to_owned(),
            active_title.to_owned(),
            0,
            vec![PageResourceRow {
                kind: "DOC".to_owned(),
                name: active_url.to_owned(),
                detail: active_title.to_owned(),
                bytes: 0,
            }],
        ),
    };

    FilesSnapshot {
        page_url,
        page_title,
        html_bytes,
        page_resources,
        extension_files,
        browser_paths,
        preview: existing_preview,
    }
}

fn collect_browser_paths(locations: Option<&Locations>, profile_id: u64) -> Vec<BrowserPathRow> {
    let Some(locs) = locations else {
        return vec![BrowserPathRow {
            label: "Session",
            path: "In-memory temporary session (no disk workspace)".to_owned(),
            files: 0,
            bytes: 0,
            exists: false,
        }];
    };
    [
        ("Workspace", Location::Workspace),
        ("Active Profile", Location::Profile(profile_id)),
        ("Cache", Location::Cache),
        ("History", Location::History),
        ("Snapshots", Location::Snapshots),
    ]
    .into_iter()
    .map(|(label, kind)| {
        let path = locs.path(kind);
        let exists = path.exists();
        let mut sink = Vec::new();
        let (files, bytes) = if exists {
            scan_dir_stats(&path, "DIR", &mut sink)
        } else {
            (0, 0)
        };
        BrowserPathRow {
            label,
            path: path.display().to_string(),
            files,
            bytes,
            exists,
        }
    })
    .collect()
}

/// Loads a bounded UTF-8 preview for one file inside an installed extension's confined VFS.
pub fn preview_extension_file(
    cookies: &BrowserCookies,
    ext_id: &ExtensionId,
    rel_path: &str,
) -> FilePreview {
    let title = format!(
        "{rel_path} ({})",
        &ext_id.as_str()[..8.min(ext_id.as_str().len())]
    );
    let mgr = cookies.extensions().manager();
    let Some(ctx) = mgr.context_of(ext_id) else {
        return FilePreview {
            title,
            bytes: 0,
            lines: vec!["Extension is disabled or unloaded.".to_owned()],
            truncated: false,
        };
    };
    match ctx.vfs.read_bytes(rel_path) {
        Ok(bytes) => {
            let total = bytes.len() as u64;
            let slice = &bytes[..bytes.len().min(MAX_PREVIEW_BYTES)];
            match std::str::from_utf8(slice) {
                Ok(text) => {
                    let mut lines: Vec<String> = text
                        .lines()
                        .take(MAX_PREVIEW_LINES)
                        .map(|l| truncate_text(l, 220))
                        .collect();
                    let truncated =
                        bytes.len() > MAX_PREVIEW_BYTES || text.lines().count() > MAX_PREVIEW_LINES;
                    if lines.is_empty() {
                        lines.push("(empty file)".to_owned());
                    }
                    FilePreview {
                        title,
                        bytes: total,
                        lines,
                        truncated,
                    }
                }
                Err(_) => FilePreview {
                    title,
                    bytes: total,
                    lines: vec![format!(
                        "Binary file ({}) — text preview unavailable.",
                        format_bytes(total)
                    )],
                    truncated: false,
                },
            }
        }
        Err(err) => FilePreview {
            title,
            bytes: 0,
            lines: vec![format!("Could not read file: {err}")],
            truncated: false,
        },
    }
}

/// Formats a byte count into a compact human-readable label (`B`, `KB`, `MB`, `GB`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let v = bytes as f64;
    if v >= GB {
        format!("{:.2} GB", v / GB)
    } else if v >= MB {
        format!("{:.1} MB", v / MB)
    } else if v >= KB {
        format!("{:.1} KB", v / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Builds a JS snippet that removes one key from `localStorage` or `sessionStorage`.
pub fn remove_storage_key_script(is_session: bool, key: &str) -> String {
    let area = if is_session {
        "sessionStorage"
    } else {
        "localStorage"
    };
    let encoded = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        "(() => {{ try {{ {area}.removeItem({encoded}); return 'ok'; }} catch (e) {{ return String(e); }} }})()"
    )
}

fn origin_label(url: &Url) -> String {
    if url.scheme() == "chrome-extension"
        && let Some(host) = url.host_str()
    {
        return format!("chrome-extension://{}", host.to_ascii_lowercase());
    }
    let ser = url.origin().ascii_serialization();
    if ser == "null" {
        url.as_str().to_owned()
    } else {
        ser
    }
}

fn resolve_cache_dir(env_var: &str, leaf: &str, locations: Option<&Locations>) -> Option<PathBuf> {
    if let Some(dir) = crate::locations::cache_override(env_var, leaf) {
        if dir.as_os_str().is_empty() {
            return None;
        }
        return Some(dir);
    }
    locations.map(|l| l.path(Location::Cache).join(leaf))
}

fn scan_dir_stats(
    root: &Path,
    category: &'static str,
    top_files: &mut Vec<DiskFileRow>,
) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if files >= MAX_SCAN_FILES {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if files >= MAX_SCAN_FILES {
                break;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let len = meta.len();
                files += 1;
                bytes = bytes.saturating_add(len);
                let name = path
                    .strip_prefix(root)
                    .ok()
                    .and_then(Path::to_str)
                    .unwrap_or_default()
                    .to_owned();
                if !name.is_empty() {
                    top_files.push(DiskFileRow {
                        category,
                        name,
                        bytes: len,
                    });
                }
            }
        }
    }
    (files, bytes)
}

fn truncate_text(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_dom::CookieBackend;

    #[test]
    fn parses_raw_and_quoted_page_inspect_json() {
        let raw = r#"{"origin":"https://a.test","url":"https://a.test/p","title":"Hi","htmlBytes":420,"localStorage":[{"key":"k","value":"v","bytes":2}],"sessionStorage":[],"resources":[{"kind":"CSS","name":"app.css","detail":"stylesheet","bytes":0}]}"#;
        let p = parse_page_inspect(raw).expect("raw json");
        assert_eq!(p.origin, "https://a.test");
        assert_eq!(p.local_storage.len(), 1);
        assert_eq!(p.resources[0].kind, "CSS");

        let quoted = serde_json::to_string(raw).expect("quote");
        let p2 = parse_page_inspect(&quoted).expect("quoted json");
        assert_eq!(p2.title, "Hi");
    }

    #[test]
    fn format_bytes_and_storage_snapshot_collect_cookies() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");

        let jar = BrowserCookies::new();
        jar.set("https://active.test/app", "token=xyz; Path=/");
        jar.set("https://other.test/", "theme=dark; Path=/");
        let snap = collect_storage(&jar, "https://active.test/app", None);
        assert_eq!(snap.origin, "https://active.test");
        assert_eq!(snap.cookies.len(), 2);
        assert!(snap.cookies[0].matches_active);
        assert_eq!(snap.cookies[0].name, "token");
        assert!(remove_cookie(&jar, &snap.cookies[0].url, "token"));
        assert_eq!(
            collect_storage(&jar, "https://active.test/app", None)
                .cookies
                .len(),
            1
        );
    }
}
