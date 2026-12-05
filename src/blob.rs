//! `Blob`s as the runtime keeps them, for embedders that make or read one (a canvas's `toBlob`,
//! a dropped file) instead of reaching into how they are stored.

pub use crate::web::{blob_bytes, file_with_path, is_blob, new_blob, path_of_file};

use boa_engine::Context;

/// The bytes `URL.createObjectURL` gave `url` in this realm, while it is not revoked.
pub fn object_url_bytes(url: &str, context: &Context) -> Option<Vec<u8>> {
    crate::shared(context).blobs.borrow().get(url).cloned()
}
