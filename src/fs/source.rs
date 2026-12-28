use crate::vfs::View;
use std::io;
use std::path::{Path, PathBuf};

pub(crate) fn read(view: &View, path: &Path) -> io::Result<Vec<u8>> {
    let mut timed = crate::timing::named(crate::timing::Account::File, || {
        path.to_string_lossy().into_owned()
    });
    let read = match view.read(path) {
        Some(bytes) => bytes.map(|bytes| bytes.into_owned()),
        None => std::fs::read(path),
    };
    if let (Some(timed), Ok(bytes)) = (timed.as_mut(), &read) {
        timed.bytes(bytes.len());
    }
    read
}

pub(crate) fn read_to_string(view: &View, path: &Path) -> io::Result<String> {
    let bytes = read(view, path)?;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(crate) fn realpath(view: &View, path: &Path) -> io::Result<PathBuf> {
    match view.realpath(path) {
        Some(found) => found,
        None => std::fs::canonicalize(path),
    }
}

pub(crate) fn is_file(view: &View, path: &Path) -> bool {
    match view.stat(path) {
        Some(info) => info.is_ok_and(|meta| meta.kind == crate::vfs::Kind::File),
        None => path.is_file(),
    }
}

pub(crate) fn is_dir(view: &View, path: &Path) -> bool {
    match view.stat(path) {
        Some(info) => info.is_ok_and(|meta| meta.kind == crate::vfs::Kind::Dir),
        None => path.is_dir(),
    }
}
