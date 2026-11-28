//! The overlay that lays archives over the disk. A path is inside an archive when one of its
//! names ends in `.asar` and the path up to there is a file that is an archive; the rest is the
//! path inside. Anything else is not the overlay's, and the disk answers.
//!
//! `process.noAsar` is the kernel's (`Runtime::set_no_asar`), and `original-fs` never asks an
//! overlay. Electron also ignores asar when `ELECTRON_NO_ASAR` is set, but only in processes
//! that are neither the browser nor a renderer; that is the host's to decide ([`AsarOptions`]).

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sha2::{Digest, Sha256};
use verve::vfs::{DirEntry, Kind, Metadata, Overlay};

use super::archive::{Archive, AsarError, Entry, FileEntry, Place, plain};
use super::extract::Extracted;

/// What a host is told when a file does not match its archive's digest.
pub type IntegrityFailure = Arc<dyn Fn(&AsarError) + Send + Sync>;

/// What a host says about an archive as it is opened, given where it was opened, where it really
/// is, and the SHA-256 of the header bytes that were parsed (lowercase hex). `Ok(true)` makes the
/// archive a validated one: every packed file in it must have a digest and match it. `Ok(false)`
/// leaves it alone, as Electron leaves an archive outside its executable's folder. `Err` refuses
/// the archive with the host's words, as an integrity failure.
///
/// A name that ends in `.asar` and is a folder, or a file that cannot be opened at all, is asked
/// about too, with no hash: Electron's `getOrCreateArchive` does not give such a name an archive,
/// and a host that validates must not let the disk answer for it instead.
pub type HeaderCheck =
    Arc<dyn Fn(&Path, &Path, Option<&str>) -> Result<bool, String> + Send + Sync>;

/// How an [`AsarOverlay`] treats the archives it opens.
#[derive(Clone, Default)]
pub struct AsarOptions {
    /// Check each packed file against the digest in its archive's header every time it is
    /// read — what Electron does when `EnableEmbeddedAsarIntegrityValidation` is on. A file
    /// that fails is an error ([`AsarError::is_integrity`]), reported to `on_integrity_failure`
    /// first.
    pub validate_integrity: bool,
    /// Asked about each archive as it is opened, before its header is parsed. Electron's
    /// `Archive::Init` does this for the archives under its executable's folder with the header
    /// it then parses, so the answer is about the tree the overlay will read.
    pub header_check: Option<HeaderCheck>,
    /// Called, on the thread that read the file, before the read fails. Electron treats this as
    /// fatal (`LOG(FATAL)`); whether to print and exit is the host's to decide.
    pub on_integrity_failure: Option<IntegrityFailure>,
    /// Claim no path, so the disk answers all: what Electron does under `ELECTRON_NO_ASAR` in
    /// a process whose `process.type` is neither `browser` nor `renderer`.
    pub disabled: bool,
}

/// What a name ending in `.asar` turned out to be.
#[derive(Clone)]
enum Slot {
    Archive(Arc<Archive>),
    /// A file whose header is not an archive's.
    Invalid,
    /// A folder, or anything else that is not an archive.
    Plain,
}

/// Archives laid over the disk. Shared by every realm of a process: an archive is opened once.
pub struct AsarOverlay {
    options: AsarOptions,
    enabled: bool,
    archives: Mutex<Slots>,
    extracted: Extracted,
}

/// What is known of the names ending in `.asar`: by the real path of the archive, so that no
/// other spelling of it is opened again unchecked, and the spellings seen.
#[derive(Default)]
struct Slots {
    by_real: HashMap<PathBuf, Slot>,
    spellings: HashMap<PathBuf, PathBuf>,
}

impl AsarOverlay {
    /// An overlay with no archive opened yet.
    pub fn new(options: AsarOptions) -> Self {
        Self {
            enabled: !options.disabled,
            options,
            archives: Mutex::default(),
            extracted: Extracted::new(),
        }
    }

    fn slots(&self) -> MutexGuard<'_, Slots> {
        self.archives.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `result`, once the host has been told if it is an integrity failure.
    fn report<T>(&self, result: io::Result<T>) -> io::Result<T> {
        if let (Err(error), Some(tell)) = (&result, &self.options.on_integrity_failure)
            && let Some(failure) = AsarError::of(error).filter(|e| e.is_integrity())
        {
            tell(failure);
        }
        result
    }

    /// Opens the archive at `path` now, so that a refusal by the host's header check is found out
    /// before anything is read. The failure is returned and not reported to
    /// `on_integrity_failure`: the caller is the one who says what to do with it.
    ///
    /// # Errors
    /// The integrity error of an archive the header check refuses, and `Invalid package` when
    /// `path` is not an archive that can be opened: a folder, a file that is not one, or one that
    /// cannot be read.
    pub fn open(&self, path: &Path) -> io::Result<()> {
        match self.slot(path)? {
            Slot::Archive(_) => Ok(()),
            Slot::Invalid | Slot::Plain => Err(AsarError::invalid(path)),
        }
    }

    /// The header hash (see `Archive::header_hash`) of the archive at `path`, opening it if it is
    /// not open; `None` for anything that is not an archive.
    pub fn header_hash(&self, path: &Path) -> Option<String> {
        match self.slot(path).ok()? {
            Slot::Archive(archive) => Some(archive.header_hash().to_owned()),
            Slot::Invalid | Slot::Plain => None,
        }
    }

    /// What `prefix`, a path that ends in `.asar`, is. A name that does not exist yet is not
    /// remembered, since the archive may be put there later; nor is an archive that was refused
    /// (it is asked again, and refused again, on every use), nor a folder or a file that cannot be
    /// opened (the host is asked again). An archive is remembered by its real path, so that
    /// another spelling of it is the same, already checked, archive.
    fn slot(&self, prefix: &Path) -> io::Result<Slot> {
        {
            let slots = self.slots();
            if let Some(slot) = slots
                .spellings
                .get(prefix)
                .and_then(|key| slots.by_real.get(key))
            {
                return Ok(slot.clone());
            }
        }
        let Ok(meta) = std::fs::metadata(prefix) else {
            return self.missing(prefix);
        };
        let key = plain(std::fs::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf()));
        // The guard is taken once: the temporary of an `if let` lives through its body, and taking
        // the lock again there waits for itself.
        {
            let mut slots = self.slots();
            if let Some(slot) = slots.by_real.get(&key).cloned() {
                slots.spellings.insert(prefix.to_path_buf(), key);
                return Ok(slot);
            }
        }
        let slot = if meta.is_file() {
            match Archive::open_real(prefix, key.clone(), &self.options) {
                Ok(archive) => Slot::Archive(archive),
                Err(error) => match AsarError::of(&error) {
                    Some(failure) if failure.is_integrity() => return Err(error),
                    Some(_) => Slot::Invalid,
                    None => return self.not_an_archive(prefix, &key),
                },
            }
        } else {
            return self.not_an_archive(prefix, &key);
        };
        let mut slots = self.slots();
        slots.spellings.insert(prefix.to_path_buf(), key.clone());
        // The real path itself is a spelling too: the module loader reads through it.
        slots.spellings.insert(key.clone(), key.clone());
        Ok(slots.by_real.entry(key).or_insert(slot).clone())
    }

    /// A folder or an unreadable file under a name that ends in `.asar`: plain, unless the host
    /// that validates archives refuses it. The refusal is an `Invalid package` error, which an app
    /// can catch, as Electron's is when `getOrCreateArchive` gives no archive; it is not an
    /// integrity failure, which ends the process. The disk does not answer for the name.
    fn not_an_archive(&self, prefix: &Path, real: &Path) -> io::Result<Slot> {
        if let Some(check) = &self.options.header_check {
            check(prefix, real, None).map_err(|_| AsarError::invalid(prefix))?;
        }
        Ok(Slot::Plain)
    }

    /// A name that ends in `.asar` and is not there. Where the host validates, one below its
    /// folder is not there for the disk either: the name could be a folder by the time the disk is
    /// asked.
    fn missing(&self, prefix: &Path) -> io::Result<Slot> {
        if let Some(check) = &self.options.header_check
            && check(prefix, prefix, None).is_err()
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Slot::Plain)
    }

    /// The archive `path` is in and the path inside it; `None` when it is in none.
    fn locate(&self, path: &Path) -> Option<io::Result<(Arc<Archive>, String)>> {
        if !self.enabled {
            return None;
        }
        let mut prefix = PathBuf::new();
        let mut components = path.components();
        while let Some(component) = components.next() {
            prefix.push(component);
            let Component::Normal(name) = component else {
                continue;
            };
            if !name.to_str().is_some_and(is_archive_name) {
                continue;
            }
            match self.slot(&prefix) {
                Err(error) => return Some(Err(error)),
                Ok(Slot::Archive(archive)) => {
                    return Some(Ok((archive, inner_path(components.as_path()))));
                }
                // A file that fails to be an archive is still a file: it reads as one.
                Ok(Slot::Invalid) if components.as_path().as_os_str().is_empty() => {}
                Ok(Slot::Invalid) => return Some(Err(AsarError::invalid(&prefix))),
                Ok(Slot::Plain) => {}
            }
        }
        None
    }

    /// Runs `ask` on the archive `path` is in, when it is in one. An integrity failure of the
    /// archive or of what `ask` read is told to the host before it is returned.
    fn within<T>(
        &self,
        path: &Path,
        ask: impl FnOnce(&Archive, &str) -> io::Result<T>,
    ) -> Option<io::Result<T>> {
        let result = self
            .locate(path)?
            .and_then(|(archive, inner)| ask(&archive, &inner));
        Some(self.report(result))
    }

    fn metadata(archive: &Archive, inner: &str, follow: bool) -> io::Result<Metadata> {
        let found = archive.resolve(inner, follow)?;
        let (size, executable) = match found.entry {
            Entry::Dir(_) => (0, false),
            Entry::File(file) => (file.size, file.executable),
            Entry::Link(target) => (target.len() as u64, false),
        };
        let kind = found.entry.kind();
        // Electron's `statMode`: `0o644` and the type, `0o111` more for a folder, a link or an
        // executable, and `0o022` for a link.
        let mut permissions = 0o644;
        if executable || kind != Kind::File {
            permissions |= 0o111;
        }
        if kind == Kind::Symlink {
            permissions |= 0o022;
        }
        Ok(Metadata::new(
            kind,
            size,
            archive.mtime_ms(),
            kind.mode() | permissions,
        ))
    }

    /// The real file a packed file is extracted to, or an unpacked file or folder where it is.
    fn real_path(&self, archive: &Archive, inner: &str) -> io::Result<PathBuf> {
        let found = archive.resolve(inner, true)?;
        match found.entry {
            Entry::File(file) => match file.place {
                Place::Unpacked => Ok(archive.unpacked_path(&found.path)),
                Place::Packed(_) => self.extracted.file(archive, &found),
            },
            Entry::Dir(_) => {
                let folder = archive.unpacked_path(&found.path);
                if folder.is_dir() {
                    Ok(folder)
                } else {
                    Err(AsarError::not_dir())
                }
            }
            Entry::Link(_) => Err(AsarError::not_found(archive.path(), inner)),
        }
    }
}

impl Overlay for AsarOverlay {
    fn stat(&self, path: &Path) -> Option<io::Result<Metadata>> {
        self.within(path, |archive, inner| Self::metadata(archive, inner, true))
    }

    fn lstat(&self, path: &Path) -> Option<io::Result<Metadata>> {
        self.within(path, |archive, inner| Self::metadata(archive, inner, false))
    }

    fn read(&self, path: &Path) -> Option<io::Result<Cow<'static, [u8]>>> {
        self.within(path, |archive, inner| archive.read(inner).map(Cow::Owned))
    }

    fn read_dir(&self, path: &Path) -> Option<io::Result<Vec<DirEntry>>> {
        self.within(path, |archive, inner| {
            let names = archive.list(inner)?;
            Ok(names
                .into_iter()
                .map(|(name, kind)| DirEntry::new(name, kind))
                .collect())
        })
    }

    fn realpath(&self, path: &Path) -> Option<io::Result<PathBuf>> {
        self.within(path, |archive, inner| {
            let found = archive.resolve(inner, true)?;
            let mut real = archive.real_path().to_path_buf();
            real.extend(found.path.split('/').filter(|part| !part.is_empty()));
            Ok(real)
        })
    }

    /// Anything inside an archive is refused as the operating system refuses a path through a
    /// file: `ENOTDIR`. The archive itself is a file on the disk, and the disk's to answer.
    fn write_denied(&self, path: &Path) -> Option<io::Error> {
        let (_, inner) = self.locate(path)?.ok()?;
        (!inner.is_empty()).then(|| io::ErrorKind::NotADirectory.into())
    }

    fn access_denied(&self, path: &Path) -> Option<io::Error> {
        let (archive, inner) = self.locate(path)?.ok()?;
        let found = archive.resolve(&inner, true).ok()?;
        match found.entry {
            // Electron asks the real file about an unpacked one.
            Entry::File(FileEntry {
                place: Place::Unpacked,
                ..
            }) => {
                let real = std::fs::metadata(archive.unpacked_path(&found.path)).ok()?;
                real.permissions()
                    .readonly()
                    .then(|| io::ErrorKind::PermissionDenied.into())
            }
            _ => Some(AsarError::no_access(&inner)),
        }
    }

    fn materialize(&self, path: &Path) -> Option<io::Result<PathBuf>> {
        self.within(path, |archive, inner| self.real_path(archive, inner))
    }

    fn error_message(&self, err: &io::Error, _: &Path) -> Option<String> {
        AsarError::of(err).map(|error| error.message().to_owned())
    }

    /// A packed file is named by the archive's path and time, and where in it the file is and
    /// how long: a new archive that still holds the file where it was is the same file.
    fn cache_key(&self, path: &Path) -> Option<[u8; 32]> {
        let (archive, inner) = self.locate(path)?.ok()?;
        let found = archive.resolve(&inner, true).ok()?;
        let Entry::File(FileEntry {
            size,
            place: Place::Packed(offset),
            ..
        }) = found.entry
        else {
            return None;
        };
        let mut hash = Sha256::new();
        hash.update(archive.path().to_string_lossy().as_bytes());
        hash.update(offset.to_le_bytes());
        hash.update(size.to_le_bytes());
        hash.update(archive.mtime_ms().to_bits().to_le_bytes());
        Some(hash.finalize().into())
    }
}

/// Whether a name is an archive's: it ends in `.asar`, in any case, as Electron matches it.
fn is_archive_name(name: &str) -> bool {
    name.len()
        .checked_sub(5)
        .and_then(|at| name.get(at..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(".asar"))
}

/// The path inside an archive: the names of `rest`, `/`-separated.
fn inner_path(rest: &Path) -> String {
    let names: Vec<_> = rest
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy()),
            _ => None,
        })
        .collect();
    names.join("/")
}
