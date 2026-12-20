//! Packed files written out to real ones: what a program that is not this runtime — a child
//! process, a native module — can open by path. Electron does the same for `execFile` and
//! friends, into a temporary folder it removes on exit.
//!
//! The folder is made new, under a name no one can guess, and readable by its owner alone; each
//! file in it is created new too. A directory or a link someone else put in the way is an
//! error, not a place to write, since the file is about to be run.

use std::collections::HashMap;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use sha2::{Digest, Sha256};
use verve::encoding::hex;
use verve::vfs::Kind;

use super::archive::{Archive, AsarError, Entry, Resolved};

/// How many names are tried for the folder before giving up: each is a fresh 64-bit draw.
const ATTEMPTS: usize = 8;

type Made = Arc<Mutex<Option<PathBuf>>>;

/// The files extracted so far, in a folder of this overlay's own that goes when it does.
pub(super) struct Extracted {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    root: Option<PathBuf>,
    made: HashMap<(PathBuf, String), Made>,
}

impl Extracted {
    /// Nothing extracted yet; the folder is made when the first file is.
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::default(),
        }
    }

    /// The real file `found`, in `archive`, is written to: once for each file, under its own
    /// name inside a folder named for where it came from, so two files with one name do not
    /// meet. Extractions of different files do not wait for one another.
    pub(super) fn file(&self, archive: &Archive, found: &Resolved<'_>) -> io::Result<PathBuf> {
        let key = (archive.path().to_path_buf(), found.path.clone());
        let (root, made) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let root = match &state.root {
                Some(root) => root.clone(),
                None => {
                    let root = private_root(&std::env::temp_dir())?;
                    state.root = Some(root.clone());
                    root
                }
            };
            (root, Arc::clone(state.made.entry(key).or_default()))
        };
        let mut slot = made.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(path) = slot.as_ref() {
            return Ok(path.clone());
        }
        let path = write_file(&root, archive, found)?;
        *slot = Some(path.clone());
        Ok(path)
    }
}

impl Drop for Extracted {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(root) = &state.root {
            // Best effort: a folder left in the temporary directory is only untidy.
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

/// A new folder in `parent` with a name of its own, which only this user can enter.
fn private_root(parent: &Path) -> io::Result<PathBuf> {
    let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
    for _ in 0..ATTEMPTS {
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let name = format!(
            "verve-electron-asar-{}-{}",
            std::process::id(),
            hex(&random)
        );
        let root = parent.join(name);
        match private_dir(&root) {
            Ok(()) => return Ok(root),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = error,
            Err(error) => return Err(error),
        }
    }
    Err(last)
}

/// Makes the folder `path`, which must not exist: one that does is someone else's.
fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn write_file(root: &Path, archive: &Archive, found: &Resolved<'_>) -> io::Result<PathBuf> {
    let bytes = archive.read_found(found)?;
    let name = found.path.rsplit('/').next().unwrap_or(&found.path);
    if !is_safe_file_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe entry file name",
        ));
    }
    let origin = format!("{}\0{}", archive.path().display(), found.path);
    let folder = root.join(&hex(&Sha256::digest(origin))[..16]);
    private_dir(&folder)?;
    let path = folder.join(name);
    let executable = matches!(found.entry, Entry::File(file) if file.executable);
    let written = create_new(&path, executable)
        .and_then(|mut file| file.write_all(&bytes))
        .and_then(|()| {
            if is_native_addon(name) {
                extract_sibling_libs(&folder, archive, found, name)?;
            }
            Ok(())
        });
    if let Err(error) = written {
        let _ = std::fs::remove_dir_all(&folder);
        return Err(error);
    }
    Ok(path)
}

/// Extracts sibling shared libraries (`.dll`, `.so`, `.so.*`, `.dylib`) from the same archive
/// directory alongside a materialized `.node` addon so OS dynamic loaders (`LoadLibraryExW` /
/// `dlopen`) resolve co-located dependencies (e.g. `libvips`) by their original file names.
fn extract_sibling_libs(
    folder: &Path,
    archive: &Archive,
    found: &Resolved<'_>,
    primary_name: &str,
) -> io::Result<()> {
    let parent_dir = found.path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let entries = archive.list(parent_dir)?;
    for (sib_name, kind) in entries {
        if sib_name == primary_name || kind == Kind::Dir || !is_sibling_shared_lib(&sib_name) {
            continue;
        }
        let sib_inner = if parent_dir.is_empty() {
            sib_name.clone()
        } else {
            format!("{parent_dir}/{sib_name}")
        };
        let sib_found = match archive.resolve(&sib_inner, true) {
            Ok(resolved) => resolved,
            Err(err) if AsarError::of(&err).is_some_and(AsarError::is_integrity) => {
                return Err(err);
            }
            Err(_) => continue,
        };
        let Entry::File(file) = sib_found.entry else {
            continue;
        };
        let bytes = archive.read_found(&sib_found)?;
        let sib_path = folder.join(&sib_name);
        create_new(&sib_path, file.executable).and_then(|mut f| f.write_all(&bytes))?;
    }
    Ok(())
}

/// Guards against path traversal or drive-qualified names when joining onto the extraction folder.
fn is_safe_file_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\\', '\0', ':'])
}

/// Whether `name` is a Node-API / V8 native addon binary (`.node`).
fn is_native_addon(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("node"))
}

/// Whether `name` is a safe sibling shared library name (`.dll`, `.dylib`, `.so`, or `.so.*`).
fn is_sibling_shared_lib(name: &str) -> bool {
    if !is_safe_file_name(name) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".dll") || lower.ends_with(".dylib") || lower.ends_with(".so") {
        return true;
    }
    lower
        .split_once(".so.")
        .is_some_and(|(stem, rest)| !stem.is_empty() && !rest.is_empty())
}

/// A file that must not exist yet — so no link is followed — private to this user.
fn create_new(path: &Path, executable: bool) -> io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if executable { 0o700 } else { 0o600 });
    }
    #[cfg(not(unix))]
    let _ = executable;
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_that_exists_is_never_taken_over() {
        let parent =
            std::env::temp_dir().join(format!("verve-asar-extract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&parent).unwrap();
        let planted = parent.join("planted");
        std::fs::create_dir(&planted).unwrap();
        let error = private_dir(&planted).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        // A file made new refuses one that is there, a link or not.
        let file = planted.join("f");
        std::fs::write(&file, "mine").unwrap();
        let error = create_new(&file, false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
        // Roots made in the same place do not meet.
        let (a, b) = (
            private_root(&parent).unwrap(),
            private_root(&parent).unwrap(),
        );
        assert_ne!(a, b);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn sibling_shared_lib_filter_matches_expected_extensions_and_rejects_traversal() {
        assert!(is_native_addon("sharp.node"));
        assert!(is_native_addon("ADDON.NODE"));
        assert!(!is_native_addon("libvips.dll"));

        assert!(is_sibling_shared_lib("libvips-42.dll"));
        assert!(is_sibling_shared_lib("VCRUNTIME.DLL"));
        assert!(is_sibling_shared_lib("libvips.dylib"));
        assert!(is_sibling_shared_lib("libvips.so"));
        assert!(is_sibling_shared_lib("libvips.so.42"));
        assert!(is_sibling_shared_lib("libfoo.so.1.2.3"));

        assert!(!is_sibling_shared_lib("addon.node"));
        assert!(!is_sibling_shared_lib("index.js"));
        assert!(!is_sibling_shared_lib(".so.42"));
        assert!(!is_sibling_shared_lib("libfoo.so."));
        assert!(!is_sibling_shared_lib("../evil.dll"));
        assert!(!is_sibling_shared_lib("sub/lib.so"));
        assert!(!is_sibling_shared_lib("sub\\lib.dll"));
        assert!(!is_sibling_shared_lib("C:evil.dll"));
        assert!(!is_sibling_shared_lib(".."));
    }
}
