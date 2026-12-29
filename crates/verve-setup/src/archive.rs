//! Minimal, hardened ZIP extractor built directly on `flate2` + `crc32fast`.
//!
//! Supports Stored (0) and Deflate (8) entries, checks every CRC-32 digest, rejects path
//! traversal / drive-prefixed entries (Zip Slip), and reports per-entry progress.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::DeflateDecoder;

const EOCD_SIG: u32 = 0x0605_4b50;
const CD_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;

#[derive(Debug)]
struct EntryMeta {
    name: String,
    method: u16,
    crc32: u32,
    comp_size: u64,
    uncomp_size: u64,
    local_header_offset: u64,
}

fn read_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn read_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Validates and normalizes an archive-relative path so no entry can escape `dest_root`.
fn safe_join(dest_root: &Path, raw: &str) -> io::Result<PathBuf> {
    if raw.contains('\0') || raw.contains(':') {
        return Err(invalid(format!("unsafe zip entry path: {raw:?}")));
    }
    let normalized = raw.replace('\\', "/");
    let rel = Path::new(&normalized);
    let mut out = dest_root.to_path_buf();
    let mut depth = 0usize;
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                out.push(part);
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(invalid(format!("zip path traversal rejected: {raw:?}")));
            }
        }
    }
    if depth == 0 && !normalized.ends_with('/') {
        return Err(invalid("empty zip entry name"));
    }
    Ok(out)
}

fn locate_central_directory(file: &mut File, total_len: u64) -> io::Result<(u64, u64, usize)> {
    if total_len < 22 {
        return Err(invalid("zip archive is too small"));
    }
    let search_len = total_len.min(65_557) as usize;
    let start = total_len - search_len as u64;
    file.seek(SeekFrom::Start(start))?;
    let mut tail = vec![0u8; search_len];
    file.read_exact(&mut tail)?;

    let mut eocd_at = None;
    for pos in (0..=search_len - 22).rev() {
        if read_u32(&tail, pos) == EOCD_SIG {
            let comment_len = usize::from(read_u16(&tail, pos + 20));
            if pos + 22 + comment_len == search_len {
                eocd_at = Some(pos);
                break;
            }
        }
    }
    let pos = eocd_at.ok_or_else(|| invalid("missing zip end-of-central-directory record"))?;
    let entries = usize::from(read_u16(&tail, pos + 10));
    let cd_size = u64::from(read_u32(&tail, pos + 12));
    let cd_offset = u64::from(read_u32(&tail, pos + 16));
    if cd_offset
        .checked_add(cd_size)
        .is_none_or(|end| end > total_len)
    {
        return Err(invalid("zip central directory out of bounds"));
    }
    Ok((cd_offset, cd_size, entries))
}

fn read_entries(file: &mut File, total_len: u64) -> io::Result<Vec<EntryMeta>> {
    let (cd_offset, cd_size, count) = locate_central_directory(file, total_len)?;
    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)?;

    let mut entries = Vec::with_capacity(count);
    let mut cursor = 0usize;
    while cursor + 46 <= cd.len() {
        if read_u32(&cd, cursor) != CD_SIG {
            return Err(invalid("invalid central directory entry signature"));
        }
        let method = read_u16(&cd, cursor + 10);
        let crc32 = read_u32(&cd, cursor + 16);
        let comp_size = u64::from(read_u32(&cd, cursor + 20));
        let uncomp_size = u64::from(read_u32(&cd, cursor + 24));
        let name_len = usize::from(read_u16(&cd, cursor + 28));
        let extra_len = usize::from(read_u16(&cd, cursor + 30));
        let comment_len = usize::from(read_u16(&cd, cursor + 32));
        let local_header_offset = u64::from(read_u32(&cd, cursor + 42));
        let next = cursor + 46 + name_len + extra_len + comment_len;
        if next > cd.len() {
            return Err(invalid("truncated central directory entry"));
        }
        let name = String::from_utf8(cd[cursor + 46..cursor + 46 + name_len].to_vec())
            .map_err(|_| invalid("non-UTF-8 zip entry name"))?;
        entries.push(EntryMeta {
            name,
            method,
            crc32,
            comp_size,
            uncomp_size,
            local_header_offset,
        });
        cursor = next;
    }
    Ok(entries)
}

/// Extracts `zip_path` into `dest_dir`, calling `on_entry(done, total, &name)` after each entry.
pub fn extract_zip(
    zip_path: &Path,
    dest_dir: &Path,
    mut on_entry: impl FnMut(usize, usize, &str),
) -> io::Result<usize> {
    let mut file = File::open(zip_path)?;
    let total_len = file.metadata()?.len();
    let entries = read_entries(&mut file, total_len)?;
    fs::create_dir_all(dest_dir)?;

    let total = entries.len();
    for (idx, entry) in entries.iter().enumerate() {
        let target = safe_join(dest_dir, &entry.name)?;
        if entry.name.ends_with('/') || entry.name.ends_with('\\') {
            fs::create_dir_all(&target)?;
            on_entry(idx + 1, total, &entry.name);
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        file.seek(SeekFrom::Start(entry.local_header_offset))?;
        let mut lfh = [0u8; 30];
        file.read_exact(&mut lfh)?;
        if read_u32(&lfh, 0) != LFH_SIG {
            return Err(invalid(format!(
                "invalid local header for zip entry '{}'",
                entry.name
            )));
        }
        let lfh_name_len = u64::from(read_u16(&lfh, 26));
        let lfh_extra_len = u64::from(read_u16(&lfh, 28));
        let data_offset = entry
            .local_header_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(lfh_name_len))
            .and_then(|v| v.checked_add(lfh_extra_len))
            .ok_or_else(|| invalid("zip data offset overflow"))?;
        if data_offset
            .checked_add(entry.comp_size)
            .is_none_or(|end| end > total_len)
        {
            return Err(invalid(format!(
                "zip entry '{}' data exceeds archive size",
                entry.name
            )));
        }
        file.seek(SeekFrom::Start(data_offset))?;
        let limited = (&mut file).take(entry.comp_size);
        let mut out = File::create(&target)?;
        let (written, crc) = match entry.method {
            0 => copy_and_crc(limited, &mut out)?,
            8 => {
                let mut decoder = DeflateDecoder::new(limited);
                copy_and_crc(&mut decoder, &mut out)?
            }
            other => {
                return Err(invalid(format!(
                    "unsupported zip compression method {other} for '{}'",
                    entry.name
                )));
            }
        };
        out.flush()?;
        if written != entry.uncomp_size {
            return Err(invalid(format!(
                "size mismatch extracting '{}' (expected {}, got {written})",
                entry.name, entry.uncomp_size
            )));
        }
        if crc != entry.crc32 {
            return Err(invalid(format!(
                "CRC-32 mismatch extracting '{}'",
                entry.name
            )));
        }
        on_entry(idx + 1, total, &entry.name);
    }
    Ok(total)
}

fn copy_and_crc(mut reader: impl Read, writer: &mut impl Write) -> io::Result<(u64, u32)> {
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    Ok((total, hasher.finalize()))
}

#[cfg(test)]
pub(crate) fn build_test_zip(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
    use flate2::{Compression, write::DeflateEncoder};

    let mut out = Vec::new();
    let mut central = Vec::new();
    for &(name, data, deflate) in files {
        let offset = out.len() as u32;
        let crc = crc32fast::hash(data);
        let (method, compressed): (u16, Vec<u8>) = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).expect("deflate write");
            (8, enc.finish().expect("deflate finish"))
        } else {
            (0, data.to_vec())
        };
        let name_bytes = name.as_bytes();
        // Local file header
        out.extend_from_slice(&LFH_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        // Central directory header
        central.extend_from_slice(&CD_SIG.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_stored_and_deflated_entries_with_crc_validation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip_path = dir.path().join("pkg.zip");
        let payload = build_test_zip(&[
            ("verve-browser.exe", b"MZ-hello-verve-stored", false),
            (
                "assets/readme.txt",
                b"Verve Browser deflate payload repeated repeated repeated!",
                true,
            ),
        ]);
        fs::write(&zip_path, payload).expect("write zip");
        let dest = dir.path().join("out");
        let mut seen = Vec::new();
        let count = extract_zip(&zip_path, &dest, |i, n, name| {
            seen.push((i, n, name.to_owned()))
        })
        .expect("extract");
        assert_eq!(count, 2);
        assert_eq!(seen.len(), 2);
        assert_eq!(
            fs::read(dest.join("verve-browser.exe")).expect("read exe"),
            b"MZ-hello-verve-stored"
        );
        assert_eq!(
            fs::read(dest.join("assets/readme.txt")).expect("read asset"),
            b"Verve Browser deflate payload repeated repeated repeated!"
        );
    }

    #[test]
    fn rejects_zip_slip_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip_path = dir.path().join("evil.zip");
        fs::write(
            &zip_path,
            build_test_zip(&[("../escape.txt", b"no", false)]),
        )
        .expect("write");
        let dest = dir.path().join("sandbox");
        assert!(extract_zip(&zip_path, &dest, |_, _, _| {}).is_err());
        assert!(!dir.path().join("escape.txt").exists());
    }

    #[test]
    fn rejects_corrupted_crc() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip_path = dir.path().join("corrupt.zip");
        let mut bytes = build_test_zip(&[("file.txt", b"integrity-check", false)]);
        // Flip one byte in stored file data right after the 30-byte header + 8-byte filename.
        bytes[38] ^= 0x55;
        fs::write(&zip_path, bytes).expect("write");
        assert!(extract_zip(&zip_path, &dir.path().join("out"), |_, _, _| {}).is_err());
    }
}
