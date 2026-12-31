//! Dual-mode offline payload trailer embedded at the end of `verve-setup.exe`.
//!
//! Layout at EOF (fixed 60-byte trailer):
//!   [zip_bytes: payload_len]
//!   [meta_json: meta_len (UTF-8, <= 64 KiB)]
//!   [meta_len: u32 LE]
//!   [payload_len: u64 LE]
//!   [sha256: 32 bytes (SHA-256 of zip_bytes)]
//!   [magic: 16 bytes = b"VRVSETUP1\0\0\0\0\0\0\0"]

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cli::Edition;

pub const MAGIC: &[u8; 16] = b"VRVSETUP1\0\0\0\0\0\0\0";
pub const TRAILER_LEN: u64 = 4 + 8 + 32 + 16;
const MAX_META_LEN: u32 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddedMeta {
    pub version: String,
    pub edition: String,
    pub filename: String,
}

impl EmbeddedMeta {
    pub fn parsed_edition(&self) -> Edition {
        match Edition::standard_for(&self.version) {
            Edition::Rune => Edition::Rune,
            Edition::Gpui => Edition::parse(&self.edition).unwrap_or(Edition::Gpui),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbeddedPayload {
    pub meta: EmbeddedMeta,
    pub payload_offset: u64,
    pub payload_len: u64,
    pub sha256: [u8; 32],
}

impl EmbeddedPayload {
    /// Inspects `exe_path` for a valid offline trailer. Returns `Ok(None)` when the binary is
    /// a standard online bootstrapper without an appended payload.
    pub fn detect(exe_path: &Path) -> io::Result<Option<Self>> {
        let mut file = File::open(exe_path)?;
        let total_len = file.metadata()?.len();
        if total_len < TRAILER_LEN {
            return Ok(None);
        }
        file.seek(SeekFrom::End(-(TRAILER_LEN as i64)))?;
        let mut trailer = [0u8; TRAILER_LEN as usize];
        file.read_exact(&mut trailer)?;
        if &trailer[44..60] != MAGIC {
            return Ok(None);
        }
        let meta_len = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
        let payload_len = u64::from_le_bytes([
            trailer[4],
            trailer[5],
            trailer[6],
            trailer[7],
            trailer[8],
            trailer[9],
            trailer[10],
            trailer[11],
        ]);
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&trailer[12..44]);
        if meta_len == 0 || meta_len > MAX_META_LEN || payload_len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupted offline installer trailer lengths",
            ));
        }
        let needed = TRAILER_LEN
            .checked_add(u64::from(meta_len))
            .and_then(|v| v.checked_add(payload_len))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "offline trailer overflow")
            })?;
        if needed > total_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated offline installer payload",
            ));
        }
        let meta_offset = total_len - TRAILER_LEN - u64::from(meta_len);
        let payload_offset = meta_offset - payload_len;
        file.seek(SeekFrom::Start(meta_offset))?;
        let mut meta_bytes = vec![0u8; meta_len as usize];
        file.read_exact(&mut meta_bytes)?;
        let meta: EmbeddedMeta = serde_json::from_slice(&meta_bytes).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid offline installer metadata: {err}"),
            )
        })?;
        Ok(Some(Self {
            meta,
            payload_offset,
            payload_len,
            sha256,
        }))
    }

    /// Streams the embedded ZIP payload out to `dest`, verifying its SHA-256 digest on the fly.
    pub fn extract_verified(
        &self,
        exe_path: &Path,
        dest: &Path,
        mut on_progress: impl FnMut(u64, u64),
    ) -> io::Result<()> {
        let mut src = File::open(exe_path)?;
        src.seek(SeekFrom::Start(self.payload_offset))?;
        let mut out = File::create(dest)?;
        let mut hasher = Sha256::new();
        let mut remaining = self.payload_len;
        let mut copied = 0u64;
        let mut buf = [0u8; 64 * 1024];
        while remaining > 0 {
            let chunk = remaining.min(buf.len() as u64) as usize;
            src.read_exact(&mut buf[..chunk])?;
            hasher.update(&buf[..chunk]);
            out.write_all(&buf[..chunk])?;
            remaining -= chunk as u64;
            copied += chunk as u64;
            on_progress(copied, self.payload_len);
        }
        out.flush()?;
        let digest = hasher.finalize();
        if digest.as_slice() != self.sha256 {
            let _ = std::fs::remove_file(dest);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "embedded offline payload failed SHA-256 verification",
            ));
        }
        Ok(())
    }
}

/// Appends a ZIP payload and signed trailer to a copy of a stub executable.
#[cfg(test)]
pub fn pack_offline(stub: &[u8], zip_bytes: &[u8], meta: &EmbeddedMeta) -> Vec<u8> {
    let meta_json = serde_json::to_vec(meta).expect("serialize meta");
    let digest = Sha256::digest(zip_bytes);
    let mut out =
        Vec::with_capacity(stub.len() + zip_bytes.len() + meta_json.len() + TRAILER_LEN as usize);
    out.extend_from_slice(stub);
    out.extend_from_slice(zip_bytes);
    out.extend_from_slice(&meta_json);
    out.extend_from_slice(&(meta_json.len() as u32).to_le_bytes());
    out.extend_from_slice(&(zip_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&digest);
    out.extend_from_slice(MAGIC);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_stub_without_trailer_returns_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("VerveSetup.exe");
        std::fs::write(&path, b"MZ-fake-stub-binary-data-without-trailer").expect("write stub");
        assert_eq!(EmbeddedPayload::detect(&path).expect("detect"), None);
    }

    #[test]
    fn offline_trailer_roundtrip_and_tamper_rejection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("VerveSetupOffline.exe");
        let zip_data = b"PK\x03\x04dummy-zip-payload-content-for-sha256-check";
        let meta = EmbeddedMeta {
            version: "0.2.1".to_owned(),
            edition: "gpui".to_owned(),
            filename: "verve-browser-v0.2.1-win32-x64.zip".to_owned(),
        };
        let mut packed = pack_offline(b"MZ-stub-prefix", zip_data, &meta);
        std::fs::write(&path, &packed).expect("write offline");

        let found = EmbeddedPayload::detect(&path)
            .expect("detect")
            .expect("embedded payload");
        assert_eq!(found.meta, meta);
        assert_eq!(found.payload_len, zip_data.len() as u64);

        let extracted = dir.path().join("out.zip");
        let mut last = (0, 0);
        found
            .extract_verified(&path, &extracted, |done, total| last = (done, total))
            .expect("verified extract");
        assert_eq!(last, (zip_data.len() as u64, zip_data.len() as u64));
        assert_eq!(std::fs::read(&extracted).expect("read out"), zip_data);

        // Flip one payload byte and verify SHA-256 catches corruption.
        packed[20] ^= 0xFF;
        std::fs::write(&path, &packed).expect("write tampered");
        let tampered = EmbeddedPayload::detect(&path)
            .expect("detect")
            .expect("header still parses");
        let bad_out = dir.path().join("bad.zip");
        assert!(
            tampered
                .extract_verified(&path, &bad_out, |_, _| {})
                .is_err()
        );
        assert!(!bad_out.exists());
    }
}
