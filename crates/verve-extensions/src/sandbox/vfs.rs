//! Confined read-only Virtual File System (`ExtensionVfs`) for a single extension package.
//!
//! Guarantees that no script or `chrome-extension://` URL can read outside the extension's
//! installed directory via `..`, backslashes, NUL bytes, Windows drive prefixes, or symlinks
//! targeting paths outside the root.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use url::Url;

use crate::id::ExtensionId;
use crate::sandbox::SandboxError;
use crate::sandbox::capability::CapabilityGate;

/// Resource returned when serving a `chrome-extension://` URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServedResource {
    pub status: u16,
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

/// Remote IPC file provider allowing out-of-process extension workers and `chrome-extension://`
/// pages to read extension package files through the host's authoritative [`ExtensionVfs`].
pub trait RemoteVfsClient: Send + Sync + std::fmt::Debug {
    /// Reads an extension-relative normalized path from the host.
    fn read_bytes(&self, rel_path: &str) -> Result<Vec<u8>, SandboxError>;
}

#[derive(Clone, Debug)]
enum Backing {
    Directory(PathBuf),
    Memory(Arc<BTreeMap<String, Vec<u8>>>),
    Remote(Arc<dyn RemoteVfsClient>),
}

/// Strictly confined read-only file store for one extension.
#[derive(Clone, Debug)]
pub struct ExtensionVfs {
    extension_id: ExtensionId,
    backing: Backing,
    max_file_bytes: usize,
}

impl ExtensionVfs {
    /// Creates a disk-backed read-only VFS rooted at `root`.
    pub fn from_dir(
        extension_id: ExtensionId,
        root: &Path,
        max_file_bytes: usize,
    ) -> Result<Self, SandboxError> {
        let canonical = fs::canonicalize(root).map_err(|e| {
            SandboxError::VfsViolation(format!("Cannot canonicalize root {}: {e}", root.display()))
        })?;
        if !canonical.is_dir() {
            return Err(SandboxError::VfsViolation(format!(
                "Extension root {} is not a directory.",
                canonical.display()
            )));
        }
        Ok(Self {
            extension_id,
            backing: Backing::Directory(canonical),
            max_file_bytes,
        })
    }

    /// Creates an in-memory read-only VFS (useful for deterministic tests and virtual packages).
    pub fn from_memory(
        extension_id: ExtensionId,
        files: BTreeMap<String, Vec<u8>>,
        max_file_bytes: usize,
    ) -> Result<Self, SandboxError> {
        let mut normalized = BTreeMap::new();
        for (raw, bytes) in files {
            let key = normalize_rel_path(&raw)?;
            normalized.insert(key, bytes);
        }
        Ok(Self {
            extension_id,
            backing: Backing::Memory(Arc::new(normalized)),
            max_file_bytes,
        })
    }

    /// Creates a remote IPC-backed VFS delegating file reads to the host process.
    pub fn from_remote(
        extension_id: ExtensionId,
        client: Arc<dyn RemoteVfsClient>,
        max_file_bytes: usize,
    ) -> Self {
        Self {
            extension_id,
            backing: Backing::Remote(client),
            max_file_bytes,
        }
    }

    /// Owning extension ID.
    pub fn extension_id(&self) -> &ExtensionId {
        &self.extension_id
    }

    /// Reads an extension-relative file as raw bytes.
    pub fn read_bytes(&self, rel_path: &str) -> Result<Vec<u8>, SandboxError> {
        let key = normalize_rel_path(rel_path)?;
        match &self.backing {
            Backing::Remote(client) => {
                let data = client.read_bytes(&key)?;
                if data.len() > self.max_file_bytes {
                    return Err(SandboxError::QuotaExceeded(format!(
                        "File '{key}' exceeds {} byte limit.",
                        self.max_file_bytes
                    )));
                }
                Ok(data)
            }
            Backing::Memory(map) => {
                let data = map.get(&key).ok_or_else(|| {
                    SandboxError::VfsViolation(format!("File not found: '{key}'"))
                })?;
                if data.len() > self.max_file_bytes {
                    return Err(SandboxError::QuotaExceeded(format!(
                        "File '{key}' exceeds {} byte limit.",
                        self.max_file_bytes
                    )));
                }
                Ok(data.clone())
            }
            Backing::Directory(root) => {
                let joined = root.join(&key);
                let resolved = fs::canonicalize(&joined)
                    .map_err(|_| SandboxError::VfsViolation(format!("File not found: '{key}'")))?;
                if !resolved.starts_with(root) {
                    return Err(SandboxError::VfsViolation(format!(
                        "Path '{key}' escapes extension sandbox root."
                    )));
                }
                let meta = fs::metadata(&resolved)
                    .map_err(|e| SandboxError::VfsViolation(format!("Cannot stat '{key}': {e}")))?;
                if !meta.is_file() {
                    return Err(SandboxError::VfsViolation(format!(
                        "Path '{key}' is not a regular file."
                    )));
                }
                if meta.len() > self.max_file_bytes as u64 {
                    return Err(SandboxError::QuotaExceeded(format!(
                        "File '{key}' exceeds {} byte limit.",
                        self.max_file_bytes
                    )));
                }
                fs::read(&resolved)
                    .map_err(|e| SandboxError::VfsViolation(format!("Failed to read '{key}': {e}")))
            }
        }
    }

    /// Reads an extension-relative file as UTF-8 text.
    pub fn read_utf8(&self, rel_path: &str) -> Result<String, SandboxError> {
        let bytes = self.read_bytes(rel_path)?;
        String::from_utf8(bytes).map_err(|_| {
            SandboxError::VfsViolation(format!("File '{rel_path}' is not valid UTF-8."))
        })
    }

    /// Lists up to `limit` files stored inside this extension's confined VFS as sorted
    /// `(relative_path, byte_size)` pairs (used by DevTools Files inspection).
    pub fn list_files(&self, limit: usize) -> Vec<(String, u64)> {
        if limit == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        match &self.backing {
            Backing::Memory(map) => {
                for (path, bytes) in map.iter() {
                    out.push((path.clone(), bytes.len() as u64));
                }
            }
            Backing::Directory(root) => {
                collect_vfs_dir_files(root, root, limit.saturating_mul(4).max(256), &mut out);
            }
            Backing::Remote(_) => {}
        }
        out.sort_by(|a, b| {
            vfs_display_rank(&a.0)
                .cmp(&vfs_display_rank(&b.0))
                .then_with(|| a.0.cmp(&b.0))
        });
        out.truncate(limit);
        out
    }

    /// Resolves a `chrome-extension://<id>/<path>` URL with MIME typing and
    /// `web_accessible_resources` authorization against `gate`.
    pub fn serve_url(
        &self,
        url: &Url,
        initiator_url: Option<&Url>,
        initiator_ext: Option<&ExtensionId>,
        gate: &CapabilityGate,
    ) -> Result<ServedResource, SandboxError> {
        if url.scheme() != "chrome-extension" {
            return Err(SandboxError::VfsViolation(format!(
                "Unsupported extension scheme '{}'.",
                url.scheme()
            )));
        }
        let host = url.host_str().unwrap_or("");
        if !host.eq_ignore_ascii_case(self.extension_id.as_str()) {
            return Err(SandboxError::VfsViolation(format!(
                "URL host '{host}' does not match extension '{}'.",
                self.extension_id
            )));
        }
        let raw_path = percent_decode_path(url.path())?;
        let rel = normalize_rel_path(&raw_path)?;
        let internal_request = initiator_url.is_none() && initiator_ext.is_none();
        if !internal_request && !gate.is_web_accessible(&rel, initiator_url, initiator_ext) {
            return Err(SandboxError::PermissionDenied {
                extension_id: self.extension_id.clone(),
                permission: format!("web_accessible_resources:{rel}"),
            });
        }
        let bytes = self.read_bytes(&rel)?;
        let mime = verve_browser_components::mime::of_path(Path::new(&rel));
        Ok(ServedResource {
            status: 200,
            mime,
            bytes,
        })
    }
}

/// Normalizes and validates an extension-relative path (rejecting traversal, backslashes, drive
/// prefixes, and NUL bytes).
pub fn normalize_rel_path(raw: &str) -> Result<String, SandboxError> {
    if raw.contains('\0') || raw.contains('\\') || raw.contains(':') {
        return Err(SandboxError::VfsViolation(format!(
            "Illegal characters in extension path '{raw}'."
        )));
    }
    let stripped = raw.trim_start_matches('/');
    let mut parts = Vec::new();
    for comp in Path::new(stripped).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    SandboxError::VfsViolation("Non-UTF-8 path segment.".to_owned())
                })?;
                parts.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SandboxError::VfsViolation(format!(
                    "Path traversal rejected in '{raw}'."
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(SandboxError::VfsViolation(
            "Empty extension resource path.".to_owned(),
        ));
    }
    Ok(parts.join("/"))
}

fn percent_decode_path(path: &str) -> Result<String, SandboxError> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(SandboxError::VfsViolation(
                    "Truncated percent-encoding.".to_owned(),
                ));
            }
            let hi = decode_nibble(bytes[i + 1])?;
            let lo = decode_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| SandboxError::VfsViolation("Invalid UTF-8 in URL path.".to_owned()))
}

fn decode_nibble(b: u8) -> Result<u8, SandboxError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(SandboxError::VfsViolation(
            "Invalid percent-encoding hex digit.".to_owned(),
        )),
    }
}

fn vfs_display_rank(path: &str) -> u8 {
    if path == "manifest.json" {
        0
    } else if path.starts_with("_locales/") {
        2
    } else {
        1
    }
}

fn collect_vfs_dir_files(root: &Path, dir: &Path, limit: usize, out: &mut Vec<(String, u64)>) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        if out.len() >= limit {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_vfs_dir_files(root, &path, limit, out);
        } else if meta.is_file()
            && let Ok(rel) = path.strip_prefix(root)
            && let Some(text) = rel.to_str()
        {
            out.push((text.replace('\\', "/"), meta.len()));
        }
    }
}
