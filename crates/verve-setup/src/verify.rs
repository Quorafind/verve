//! SHA-256 verification and `SHASUMS256.txt` parsing.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

/// Finds the expected lowercase hex SHA-256 digest for `filename` inside a `SHASUMS256.txt` file.
pub fn lookup_shasum(text: &str, filename: &str) -> Option<String> {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, |c: char| c.is_ascii_whitespace());
        let hash = parts.next()?.trim();
        let name = parts
            .next()?
            .trim()
            .trim_start_matches('*')
            .trim_start_matches("./");
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && name.eq_ignore_ascii_case(filename)
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Computes the lowercase hex SHA-256 digest of a file on disk.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_binary_and_text_shasums() {
        let sample = "\
e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 *verve-browser-v0.2.1-win32-x64.zip\n\
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  ./verve-browser-rune-v0.2.1-win32-x64.zip\n";
        assert_eq!(
            lookup_shasum(sample, "verve-browser-v0.2.1-win32-x64.zip").as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(
            lookup_shasum(sample, "verve-browser-rune-v0.2.1-win32-x64.zip").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(lookup_shasum(sample, "missing.zip"), None);
    }

    #[test]
    fn hashes_empty_file_correctly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("empty.bin");
        std::fs::write(&path, b"").expect("write");
        assert_eq!(
            sha256_file(&path).expect("hash"),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
