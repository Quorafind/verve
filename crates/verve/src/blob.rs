//! `Blob`s as the runtime keeps them, for embedders that make or read one (a canvas's `toBlob`,
//! a dropped file) instead of reaching into how they are stored.

pub use crate::web::{blob_bytes, file_with_path, is_blob, new_blob, path_of_file};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use boa_engine::Context;

use crate::origin::OriginValue;

type BlobEntry = (Vec<u8>, String, Option<OriginValue>);

/// Thread-safe `blob:` URL store shared between a realm and the workers it spawns, so a blob URL
/// created on the page or in a worker can be read via `importScripts`, `fetch`, or `new Worker`.
#[derive(Clone, Default)]
pub(crate) struct BlobStore {
    inner: Arc<Mutex<HashMap<String, BlobEntry>>>,
}

impl BlobStore {
    fn key(url: &str) -> &str {
        url.split('#').next().unwrap_or(url)
    }

    pub(crate) fn insert(
        &self,
        url: String,
        bytes: Vec<u8>,
        kind: String,
        origin: Option<OriginValue>,
    ) {
        if let Ok(mut map) = self.inner.lock() {
            map.insert(url, (bytes, kind, origin));
        }
    }

    pub(crate) fn remove(&self, url: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.remove(Self::key(url));
        }
    }

    pub(crate) fn get(&self, url: &str) -> Option<(Vec<u8>, String)> {
        self.inner
            .lock()
            .ok()?
            .get(Self::key(url))
            .map(|(bytes, kind, _)| (bytes.clone(), kind.clone()))
    }

    pub(crate) fn bytes(&self, url: &str) -> Option<Vec<u8>> {
        self.inner
            .lock()
            .ok()?
            .get(Self::key(url))
            .map(|(bytes, _, _)| bytes.clone())
    }

    /// Returns the creator's [`OriginValue`] recorded when this `blob:` URL was minted, if any.
    pub(crate) fn origin(&self, url: &str) -> Option<OriginValue> {
        self.inner
            .lock()
            .ok()?
            .get(Self::key(url))
            .and_then(|(_, _, origin)| origin.clone())
    }
}

/// The bytes `URL.createObjectURL` gave `url` in this realm (or its workers), while it is not
/// revoked.
pub fn object_url_bytes(url: &str, context: &Context) -> Option<Vec<u8>> {
    crate::shared(context).blobs.borrow().bytes(url)
}

/// The bytes and MIME type `URL.createObjectURL` gave `url` in this realm (or its workers), while
/// it is not revoked.
pub fn object_url(url: &str, context: &Context) -> Option<(Vec<u8>, String)> {
    crate::shared(context).blobs.borrow().get(url)
}
