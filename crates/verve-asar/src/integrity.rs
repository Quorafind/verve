//! The integrity record an archive keeps for a packed file: the SHA-256 of the whole file, as
//! `@electron/asar` writes it and Electron's `EnableEmbeddedAsarIntegrityValidation` fuse checks
//! it on the `fs` read path (`ValidateIntegrityOrDie` in `shell/common/asar/asar_util.cc`). The
//! per-block digests beside it are Chromium's streaming validator's; reading a whole file does
//! not need them, but a record without them is not a record: `FillFileInfoWithNode` in Electron's
//! `archive.cc` (v39.2.0) takes it only with `algorithm` `"SHA256"`, a `hash`, a `blockSize`
//! above 0 and a `blocks` list, and ends the process for a validated archive's packed file that
//! has none. Only packed files are checked; Electron does not check unpacked ones.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use verve::encoding::hex;

/// A file's digest, as the header has it.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Integrity {
    #[serde(default)]
    algorithm: String,
    #[serde(default)]
    hash: String,
    #[serde(default, rename = "blockSize")]
    block_size: u64,
    blocks: Option<Vec<serde::de::IgnoredAny>>,
}

impl Integrity {
    /// The record a header's `integrity` value is, or `None` when it is not one at all.
    pub(crate) fn from_value(value: serde_json::Value) -> Option<Self> {
        serde_json::from_value(value).ok()
    }

    /// Whether this is a record Electron accepts: all four fields, SHA-256.
    pub(crate) fn is_complete(&self) -> bool {
        self.algorithm == "SHA256"
            && !self.hash.is_empty()
            && self.block_size > 0
            && self.blocks.is_some()
    }

    /// Whether `bytes`, the whole file, hash to what the header says.
    pub(crate) fn accepts(&self, bytes: &[u8]) -> bool {
        self.hash.eq_ignore_ascii_case(&hex(&Sha256::digest(bytes)))
    }
}
