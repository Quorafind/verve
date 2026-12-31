//! Extension package loader supporting unpacked directories, `.zip` archives, and Chrome `.crx`
//! packages (CRX2 and CRX3).
//!
//! All archive extraction is hardened against Zip Slip (path traversal, absolute paths, drive
//! prefixes, NUL bytes, symlink escape), zip bombs (cumulative uncompressed byte cap and entry
//! count cap), and CRC-32 corruption.

use std::fs::{self, File};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::DeflateDecoder;

use crate::id::ExtensionId;
use crate::manifest::Manifest;

const CRX_MAGIC: &[u8; 4] = b"Cr24";
const EOCD_SIG: u32 = 0x0605_4b50;
const CD_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;

/// Maximum compressed package size accepted (64 MiB).
pub const MAX_PACKAGE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum total extracted bytes per extension (128 MiB).
pub const MAX_EXTRACTED_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum file count inside one extension package.
pub const MAX_PACKAGE_ENTRIES: usize = 8_192;

/// Source format detected when loading an extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageFormat {
    Unpacked,
    Zip,
    Crx2,
    Crx3,
}

impl PackageFormat {
    /// Persisted registry string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unpacked => "unpacked",
            Self::Zip => "zip",
            Self::Crx2 => "crx2",
            Self::Crx3 => "crx3",
        }
    }

    /// Parses a persisted registry format tag, defaulting unknown values to `Unpacked`.
    pub fn from_tag(s: &str) -> Self {
        match s {
            "zip" => Self::Zip,
            "crx2" => Self::Crx2,
            "crx3" => Self::Crx3,
            _ => Self::Unpacked,
        }
    }
}

/// Result of loading or unpacking an extension package on disk.
#[derive(Clone, Debug)]
pub struct LoadedPackage {
    pub id: ExtensionId,
    pub manifest: Manifest,
    pub root: PathBuf,
    pub format: PackageFormat,
}

/// Creates an isolated ephemeral staging directory for packed `.zip`/`.crx` extensions loaded
/// inside an in-memory profile (e.g. `--in-memory` or `--snap` CLI sessions).
pub fn ephemeral_package_root() -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!(
        "verve-ext-mem-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    fs::create_dir_all(&dir).map_err(|e| format!("Cannot create temp extension dir: {e}"))?;
    Ok(dir)
}

/// Inspects `source` (directory, `.zip`, or `.crx`), validates its manifest, and either loads it
/// in-place (for unpacked directories when `install_dir` is `None`) or installs an isolated copy
/// under `install_dir/<extension_id>/`.
pub fn load_package(source: &Path, install_dir: Option<&Path>) -> Result<LoadedPackage, String> {
    let meta =
        fs::metadata(source).map_err(|e| format!("Cannot read {}: {e}", source.display()))?;
    if meta.is_dir() {
        load_unpacked(source, install_dir)
    } else if meta.is_file() {
        if meta.len() > MAX_PACKAGE_BYTES {
            return Err(format!(
                "Extension package exceeds {} MiB limit.",
                MAX_PACKAGE_BYTES / (1024 * 1024)
            ));
        }
        let Some(target_base) = install_dir else {
            return Err(
                "Packed .zip/.crx extensions require an installation directory.".to_owned(),
            );
        };
        load_archive(source, target_base)
    } else {
        Err("Extension source must be a directory or a .zip/.crx file.".to_owned())
    }
}

fn load_unpacked(source: &Path, install_dir: Option<&Path>) -> Result<LoadedPackage, String> {
    let manifest_path = source.join("manifest.json");
    let text = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("Cannot read manifest.json in {}: {e}", source.display()))?;
    let manifest = Manifest::parse(&text)?;
    let id = match &manifest.key {
        Some(key) => ExtensionId::from_manifest_key(key)?,
        None => ExtensionId::from_path(source),
    };
    let root = match install_dir {
        Some(base) => {
            let dest = base.join(id.as_str());
            copy_dir_sandboxed(source, &dest)?;
            dest
        }
        None => fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf()),
    };
    Ok(LoadedPackage {
        id,
        manifest,
        root,
        format: PackageFormat::Unpacked,
    })
}

fn load_archive(source: &Path, install_base: &Path) -> Result<LoadedPackage, String> {
    let bytes = fs::read(source).map_err(|e| format!("Cannot read package: {e}"))?;
    let (format, crx_id, zip_slice) = unwrap_crx_or_zip(&bytes)?;

    let stage = install_base.join(format!(
        ".stage-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let extract_res = extract_zip_bytes(zip_slice, &stage);
    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(&stage);
        return Err(err);
    }
    let pkg_root = match resolve_extracted_root(&stage) {
        Ok(root) => root,
        Err(err) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(err);
        }
    };
    let manifest_text = match fs::read_to_string(pkg_root.join("manifest.json")) {
        Ok(t) => t,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(format!("Package missing manifest.json: {e}"));
        }
    };
    let manifest = match Manifest::parse(&manifest_text) {
        Ok(m) => m,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(e);
        }
    };
    let id = match crx_id {
        Some(id) => id,
        None => match &manifest.key {
            Some(key) => match ExtensionId::from_manifest_key(key) {
                Ok(id) => id,
                Err(e) => {
                    let _ = fs::remove_dir_all(&stage);
                    return Err(e);
                }
            },
            None => ExtensionId::from_bytes(&bytes),
        },
    };
    let final_dir = install_base.join(id.as_str());
    if final_dir.exists() {
        let _ = fs::remove_dir_all(&final_dir);
    }
    fs::create_dir_all(install_base).map_err(|e| e.to_string())?;
    let rename_res = fs::rename(&pkg_root, &final_dir);
    if pkg_root != stage {
        let _ = fs::remove_dir_all(&stage);
    }
    rename_res.map_err(|e| {
        let _ = fs::remove_dir_all(&stage);
        format!("Failed to finalize extension install: {e}")
    })?;
    Ok(LoadedPackage {
        id,
        manifest,
        root: final_dir,
        format,
    })
}

/// Resolves the root directory containing `manifest.json` inside an extracted archive,
/// automatically unwrapping a single top-level wrapper folder (such as `uBlock0.chromium/`).
fn resolve_extracted_root(stage: &Path) -> Result<PathBuf, String> {
    if stage.join("manifest.json").is_file() {
        return Ok(stage.to_path_buf());
    }
    let entries = fs::read_dir(stage).map_err(|e| format!("Cannot read extracted archive: {e}"))?;
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == "__MACOSX" || name_str.starts_with('.') {
            continue;
        }
        candidates.push(entry.path());
    }
    if candidates.len() == 1
        && candidates[0].is_dir()
        && candidates[0].join("manifest.json").is_file()
    {
        return Ok(candidates.remove(0));
    }
    Err("Package missing manifest.json at archive root.".to_owned())
}

/// Parses CRX2/CRX3 framing (if present) and returns `(format, optional_id, zip_payload)`.
pub fn unwrap_crx_or_zip(
    bytes: &[u8],
) -> Result<(PackageFormat, Option<ExtensionId>, &[u8]), String> {
    if bytes.len() >= 4 && &bytes[..4] == CRX_MAGIC {
        if bytes.len() < 12 {
            return Err("Truncated CRX header.".to_owned());
        }
        let version = read_u32(bytes, 4);
        match version {
            2 => parse_crx2(bytes),
            3 => parse_crx3(bytes),
            other => Err(format!("Unsupported CRX version {other}.")),
        }
    } else {
        Ok((PackageFormat::Zip, None, bytes))
    }
}

fn parse_crx2(bytes: &[u8]) -> Result<(PackageFormat, Option<ExtensionId>, &[u8]), String> {
    if bytes.len() < 16 {
        return Err("Truncated CRX2 header.".to_owned());
    }
    let pk_len = read_u32(bytes, 8) as usize;
    let sig_len = read_u32(bytes, 12) as usize;
    let zip_offset = 16usize
        .checked_add(pk_len)
        .and_then(|n| n.checked_add(sig_len))
        .ok_or("CRX2 header length overflow.")?;
    if zip_offset > bytes.len() || pk_len == 0 {
        return Err("CRX2 header out of bounds.".to_owned());
    }
    let id = ExtensionId::from_bytes(&bytes[16..16 + pk_len]);
    Ok((PackageFormat::Crx2, Some(id), &bytes[zip_offset..]))
}

fn parse_crx3(bytes: &[u8]) -> Result<(PackageFormat, Option<ExtensionId>, &[u8]), String> {
    let header_len = read_u32(bytes, 8) as usize;
    let zip_offset = 12usize
        .checked_add(header_len)
        .ok_or("CRX3 header length overflow.")?;
    if zip_offset > bytes.len() {
        return Err("CRX3 header out of bounds.".to_owned());
    }
    let header = &bytes[12..zip_offset];
    let id = extract_crx3_id(header);
    Ok((PackageFormat::Crx3, id, &bytes[zip_offset..]))
}

/// Decodes CRX3 protobuf `CrxFileHeader` field 10000 (`signed_header_data` -> field 1 `crx_id`,
/// 16 raw bytes) or falls back to RSA public key in field 2 (`sha256_with_rsa` -> field 1
/// `public_key`).
fn extract_crx3_id(mut buf: &[u8]) -> Option<ExtensionId> {
    let mut rsa_key: Option<&[u8]> = None;
    while let Some((field, wire, value, rest)) = next_proto_field(buf) {
        buf = rest;
        if field == 10000 && wire == 2 {
            // SignedData: field 1 is 16-byte raw crx_id.
            let mut inner = value;
            while let Some((ifield, iwire, ival, irest)) = next_proto_field(inner) {
                inner = irest;
                if ifield == 1 && iwire == 2 && ival.len() == 16 {
                    let mut out = String::with_capacity(ExtensionId::LEN);
                    for &b in ival {
                        out.push((b'a' + (b >> 4)) as char);
                        out.push((b'a' + (b & 0x0f)) as char);
                    }
                    return ExtensionId::parse(&out).ok();
                }
            }
        } else if (field == 2 || field == 3) && wire == 2 && rsa_key.is_none() {
            let mut proof = value;
            while let Some((pfield, pwire, pval, prest)) = next_proto_field(proof) {
                proof = prest;
                if pfield == 1 && pwire == 2 && !pval.is_empty() {
                    rsa_key = Some(pval);
                    break;
                }
            }
        }
    }
    rsa_key.map(ExtensionId::from_bytes)
}

fn next_proto_field(buf: &[u8]) -> Option<(u64, u64, &[u8], &[u8])> {
    let (tag, rest) = read_varint(buf)?;
    let field = tag >> 3;
    let wire = tag & 0x7;
    match wire {
        0 => {
            let (_, after) = read_varint(rest)?;
            Some((field, wire, &[], after))
        }
        1 => (rest.len() >= 8).then(|| (field, wire, &rest[..8], &rest[8..])),
        2 => {
            let (len, after_len) = read_varint(rest)?;
            let len = usize::try_from(len).ok()?;
            (after_len.len() >= len).then(|| (field, wire, &after_len[..len], &after_len[len..]))
        }
        5 => (rest.len() >= 4).then(|| (field, wire, &rest[..4], &rest[4..])),
        _ => None,
    }
}

fn read_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0u64;
    for (shift_idx, &byte) in buf.iter().take(10).enumerate() {
        value |= u64::from(byte & 0x7f) << (shift_idx * 7);
        if byte & 0x80 == 0 {
            return Some((value, &buf[shift_idx + 1..]));
        }
    }
    None
}

fn read_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn read_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

struct ZipEntry {
    name: String,
    method: u16,
    crc32: u32,
    comp_size: u64,
    uncomp_size: u64,
    local_offset: u64,
}

fn extract_zip_bytes(zip: &[u8], dest_root: &Path) -> Result<(), String> {
    fs::create_dir_all(dest_root).map_err(|e| e.to_string())?;
    let mut cursor = Cursor::new(zip);
    let entries = parse_zip_cd(&mut cursor, zip.len() as u64)?;
    if entries.len() > MAX_PACKAGE_ENTRIES {
        return Err(format!(
            "Extension archive exceeds {MAX_PACKAGE_ENTRIES} files."
        ));
    }
    let mut total_written = 0u64;
    for entry in entries {
        let target = safe_join(dest_root, &entry.name)?;
        if entry.name.ends_with('/') {
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            continue;
        }
        total_written = total_written
            .checked_add(entry.uncomp_size)
            .ok_or("Archive size overflow.")?;
        if total_written > MAX_EXTRACTED_BYTES {
            return Err("Extension archive exceeds extracted size budget.".to_owned());
        }
        extract_one_entry(&mut cursor, &entry, &target)?;
    }
    Ok(())
}

fn parse_zip_cd(cursor: &mut Cursor<&[u8]>, total_len: u64) -> Result<Vec<ZipEntry>, String> {
    if total_len < 22 {
        return Err("Archive is too small to be a valid ZIP.".to_owned());
    }
    let search_len = total_len.min(65_557) as usize;
    let start = total_len - search_len as u64;
    cursor
        .seek(SeekFrom::Start(start))
        .map_err(|e| e.to_string())?;
    let mut tail = vec![0u8; search_len];
    cursor.read_exact(&mut tail).map_err(|e| e.to_string())?;
    let pos = (0..=search_len - 22)
        .rev()
        .find(|&p| {
            read_u32(&tail, p) == EOCD_SIG
                && p + 22 + usize::from(read_u16(&tail, p + 20)) == search_len
        })
        .ok_or("Invalid ZIP: missing end-of-central-directory record.")?;
    let count = usize::from(read_u16(&tail, pos + 10));
    let cd_size = u64::from(read_u32(&tail, pos + 12));
    let cd_offset = u64::from(read_u32(&tail, pos + 16));
    if cd_offset.checked_add(cd_size).is_none_or(|e| e > total_len) {
        return Err("Invalid ZIP: central directory out of bounds.".to_owned());
    }
    cursor
        .seek(SeekFrom::Start(cd_offset))
        .map_err(|e| e.to_string())?;
    let mut cd = vec![0u8; cd_size as usize];
    cursor.read_exact(&mut cd).map_err(|e| e.to_string())?;
    decode_cd_entries(&cd, count)
}

fn decode_cd_entries(cd: &[u8], count: usize) -> Result<Vec<ZipEntry>, String> {
    let mut out = Vec::with_capacity(count.min(MAX_PACKAGE_ENTRIES));
    let mut pos = 0usize;
    while pos + 46 <= cd.len() {
        if read_u32(cd, pos) != CD_SIG {
            return Err("Invalid ZIP central directory signature.".to_owned());
        }
        let method = read_u16(cd, pos + 10);
        let crc32 = read_u32(cd, pos + 16);
        let comp_size = u64::from(read_u32(cd, pos + 20));
        let uncomp_size = u64::from(read_u32(cd, pos + 24));
        let name_len = usize::from(read_u16(cd, pos + 28));
        let extra_len = usize::from(read_u16(cd, pos + 30));
        let comment_len = usize::from(read_u16(cd, pos + 32));
        let local_offset = u64::from(read_u32(cd, pos + 42));
        let end = pos + 46 + name_len + extra_len + comment_len;
        if end > cd.len() {
            return Err("Truncated ZIP central directory entry.".to_owned());
        }
        let name = String::from_utf8(cd[pos + 46..pos + 46 + name_len].to_vec())
            .map_err(|_| "Non-UTF-8 filename in extension archive.")?;
        out.push(ZipEntry {
            name,
            method,
            crc32,
            comp_size,
            uncomp_size,
            local_offset,
        });
        pos = end;
    }
    Ok(out)
}

fn extract_one_entry(
    cursor: &mut Cursor<&[u8]>,
    entry: &ZipEntry,
    target: &Path,
) -> Result<(), String> {
    cursor
        .seek(SeekFrom::Start(entry.local_offset))
        .map_err(|e| e.to_string())?;
    let mut hdr = [0u8; 30];
    cursor.read_exact(&mut hdr).map_err(|e| e.to_string())?;
    if read_u32(&hdr, 0) != LFH_SIG {
        return Err(format!("Corrupt ZIP local header for '{}'.", entry.name));
    }
    let skip = u64::from(read_u16(&hdr, 26)) + u64::from(read_u16(&hdr, 28));
    cursor
        .seek(SeekFrom::Current(skip as i64))
        .map_err(|e| e.to_string())?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut limited = cursor.take(entry.comp_size);
    let mut file = File::create(target).map_err(|e| e.to_string())?;
    let (written, crc) = match entry.method {
        0 => copy_and_crc(&mut limited, &mut file, entry.uncomp_size)?,
        8 => {
            let mut dec = DeflateDecoder::new(&mut limited);
            copy_and_crc(&mut dec, &mut file, entry.uncomp_size)?
        }
        other => return Err(format!("Unsupported ZIP compression method {other}.")),
    };
    if written != entry.uncomp_size || crc != entry.crc32 {
        return Err(format!("CRC/size mismatch extracting '{}'.", entry.name));
    }
    Ok(())
}

fn copy_and_crc(
    reader: &mut impl Read,
    writer: &mut impl Write,
    limit: u64,
) -> Result<(u64, u32), String> {
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = [0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        total = total.checked_add(n as u64).ok_or("File size overflow.")?;
        if total > limit {
            return Err("Archive entry exceeded declared uncompressed size.".to_owned());
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    Ok((total, hasher.finalize()))
}

fn safe_join(root: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.contains('\0') || raw.contains(':') {
        return Err(format!("Unsafe archive entry path: '{raw}'."));
    }
    let normalized = raw.replace('\\', "/");
    let mut out = root.to_path_buf();
    let mut depth = 0usize;
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(part) => {
                out.push(part);
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("Archive path traversal rejected: '{raw}'."));
            }
        }
    }
    if depth == 0 && !normalized.ends_with('/') {
        return Err("Empty archive entry path.".to_owned());
    }
    Ok(out)
}

/// Recursively copies an unpacked extension directory while rejecting symlinks that escape the
/// source root and enforcing file count and total size caps.
fn copy_dir_sandboxed(src: &Path, dst: &Path) -> Result<(), String> {
    let canonical_src = fs::canonicalize(src).map_err(|e| e.to_string())?;
    if dst.exists() {
        fs::remove_dir_all(dst).map_err(|e| e.to_string())?;
    }
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    let mut entries = 0usize;
    let mut bytes = 0u64;
    copy_dir_inner(
        &canonical_src,
        &canonical_src,
        dst,
        &mut entries,
        &mut bytes,
    )
}

fn copy_dir_inner(
    root: &Path,
    cur_src: &Path,
    cur_dst: &Path,
    entries: &mut usize,
    bytes: &mut u64,
) -> Result<(), String> {
    for entry in fs::read_dir(cur_src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        *entries += 1;
        if *entries > MAX_PACKAGE_ENTRIES {
            return Err(format!(
                "Unpacked extension exceeds {MAX_PACKAGE_ENTRIES} entries."
            ));
        }
        let path = entry.path();
        let sym = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if sym.file_type().is_symlink() {
            let resolved = fs::canonicalize(&path)
                .map_err(|e| format!("Broken symlink in extension ({}): {e}", path.display()))?;
            if !resolved.starts_with(root) {
                return Err(format!(
                    "Symlink escapes extension root: {}",
                    path.display()
                ));
            }
        }
        let target = cur_dst.join(entry.file_name());
        let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
        if meta.is_dir() {
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            copy_dir_inner(root, &path, &target, entries, bytes)?;
        } else if meta.is_file() {
            *bytes = bytes.checked_add(meta.len()).ok_or("Size overflow.")?;
            if *bytes > MAX_EXTRACTED_BYTES {
                return Err("Unpacked extension exceeds size limit.".to_owned());
            }
            fs::copy(&path, &target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Builds a minimal stored ZIP in memory for tests or packaging helpers.
pub fn build_stored_zip(files: &[(&str, &[u8])]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, data) in files {
        let offset = out.len() as u32;
        let crc = crc32fast::hash(data);
        let name_bytes = name.as_bytes();
        // Local file header
        out.extend_from_slice(&LFH_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);
        // Central directory entry
        cd.extend_from_slice(&CD_SIG.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}
