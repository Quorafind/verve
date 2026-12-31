//! Windows: `userData/Local State` holds the key wrapped by the user's DPAPI, and it is made on
//! first use. Linux has nothing to wrap it with yet.

use std::path::Path;

use crate::api::MainState;
use crate::oscrypt::{OpenError, dpapi as oscrypt};

pub(super) struct Key([u8; 32]);

impl Key {
    pub(super) fn seal(&self, plain: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).expect("the system's randomness");
        oscrypt::seal(&self.0, &nonce, plain)
    }

    pub(super) fn open(&self, data: &[u8]) -> Result<Vec<u8>, OpenError> {
        oscrypt::open(&self.0, data)
    }
}

/// The profile's key, read from `Local State` or made.
pub(super) fn read(state: &MainState) -> Option<Key> {
    let path = state.app.paths.borrow().user_data().join("Local State");
    let text = std::fs::read_to_string(&path).ok();
    let known = text.as_deref().and_then(oscrypt::wrapped_key);
    known
        .and_then(|wrapped| crate::os::dpapi_unprotect(&wrapped))
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .or_else(|| make_key(&path, text.as_deref()))
        .map(Key)
}

/// A new key, wrapped and written to `Local State` beside the fields already in it.
fn make_key(path: &Path, text: Option<&str>) -> Option<[u8; 32]> {
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).ok()?;
    let wrapped = crate::os::dpapi_protect(&key)?;
    std::fs::create_dir_all(path.parent()?).ok()?;
    // Written beside and renamed over, so a crash leaves the old file, never half of a new one;
    // synced first, so the rename cannot outrun the data.
    let beside = path.with_extension("tmp");
    let written = std::fs::File::create(&beside).and_then(|mut file| {
        std::io::Write::write_all(
            &mut file,
            oscrypt::with_wrapped_key(text, &wrapped).as_bytes(),
        )?;
        file.sync_all()
    });
    if written.is_err() || std::fs::rename(&beside, path).is_err() {
        let _ = std::fs::remove_file(&beside);
        return None;
    }
    Some(key)
}
