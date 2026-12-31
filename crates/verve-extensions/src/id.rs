//! Chromium-compatible 32-character extension identifiers (`a`..=`p` base16 encoding of the first
//! 128 bits of a SHA-256 digest, matching Chromium's `crx_file::id_util::GenerateId`).

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

/// Canonical 32-character Chrome extension ID (`[a-p]{32}`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExtensionId(String);

/// Error returned when parsing an invalid [`ExtensionId`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidExtensionId(pub String);

impl fmt::Display for InvalidExtensionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid extension id: {}", self.0)
    }
}

impl std::error::Error for InvalidExtensionId {}

impl ExtensionId {
    /// Fixed character length of a Chrome extension ID.
    pub const LEN: usize = 32;

    /// Validates and wraps a 32-character lowercase `a`..=`p` extension ID.
    pub fn parse(raw: &str) -> Result<Self, InvalidExtensionId> {
        let lower = raw.to_ascii_lowercase();
        if !Self::is_valid(&lower) {
            return Err(InvalidExtensionId(raw.to_owned()));
        }
        Ok(Self(lower))
    }

    /// Returns whether `raw` is a valid lowercase Chrome extension ID.
    pub fn is_valid(raw: &str) -> bool {
        raw.len() == Self::LEN && raw.bytes().all(|b| (b'a'..=b'p').contains(&b))
    }

    /// Derives a deterministic Chrome extension ID from raw bytes (DER public key or path bytes).
    /// Matches Chromium's `GenerateId`: SHA-256 first 16 bytes mapped nibble-by-nibble to `a`..=`p`.
    pub fn from_bytes(data: &[u8]) -> Self {
        let digest = Sha256::digest(data);
        let mut out = String::with_capacity(Self::LEN);
        for &byte in &digest[..16] {
            out.push((b'a' + (byte >> 4)) as char);
            out.push((b'a' + (byte & 0x0f)) as char);
        }
        Self(out)
    }

    /// Derives a deterministic ID from a base64-encoded manifest `"key"` field (DER SubjectPublicKeyInfo).
    pub fn from_manifest_key(key_b64: &str) -> Result<Self, String> {
        use base64::Engine as _;
        let compact: String = key_b64.chars().filter(|c| !c.is_whitespace()).collect();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(compact.as_bytes())
            .map_err(|e| format!("invalid manifest key base64: {e}"))?;
        if decoded.is_empty() {
            return Err("manifest key must not be empty".to_owned());
        }
        Ok(Self::from_bytes(&decoded))
    }

    /// Derives a deterministic ID for an unpacked extension from its canonical filesystem path.
    pub fn from_path(path: &Path) -> Self {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        Self::from_bytes(canonical.to_string_lossy().as_bytes())
    }

    /// Returns the 32-character ID string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the `chrome-extension://<id>` origin string without trailing slash.
    pub fn origin(&self) -> String {
        format!("chrome-extension://{}", self.0)
    }

    /// Resolves an extension-relative path to a `chrome-extension://<id>/<path>` URL string.
    pub fn url_for(&self, relative: &str) -> String {
        let trimmed = relative.trim_start_matches('/');
        format!("chrome-extension://{}/{trimmed}", self.0)
    }
}

impl fmt::Display for ExtensionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ExtensionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for ExtensionId {
    type Err = InvalidExtensionId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for ExtensionId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ExtensionId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_chromium_mp_hex_id_deterministically() {
        let id1 = ExtensionId::from_bytes(b"verve-test-key");
        let id2 = ExtensionId::from_bytes(b"verve-test-key");
        assert_eq!(id1, id2);
        assert!(ExtensionId::is_valid(id1.as_str()));
        assert_eq!(id1.origin(), format!("chrome-extension://{id1}"));
        assert_eq!(
            id1.url_for("/popup.html"),
            format!("chrome-extension://{id1}/popup.html")
        );
    }

    #[test]
    fn rejects_invalid_ids() {
        assert!(ExtensionId::parse("short").is_err());
        assert!(ExtensionId::parse("0123456789abcdef0123456789abcdef").is_err());
        assert!(ExtensionId::parse("abcdefghijklmnopabcdefghijklmnop").is_ok());
        assert!(ExtensionId::parse("ABCDEFGHIJKLMNOPABCDEFGHIJKLMNOP").is_ok());
    }
}
