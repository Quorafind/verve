//! Where the code cache of an app lives, and the isolates that use it (P42).
//!
//! `<userData>/Code Cache/verve/<generation>/main/` for the main process and `.../renderer/` for
//! the pages. They never share a pack: a flush reads the pack, merges, writes a temporary file and
//! renames it into place with no lock, so two isolates flushing at the end of the run (the main
//! process and a page do, within a moment) lose one of the two's new entries, and at shutdown
//! there is no next flush to write it. The pages share the renderer's pack among themselves, where
//! a lost update only costs one recompile. `<userData>` is the profile the app
//! starts with: `--user-data-dir`, or the default of its `productName` or `name`, as `app.getPath`
//! says before the app moves it. An app that calls `app.setPath('userData', ...)` afterwards keeps
//! this directory for the run, and the next start uses the default again.
//!
//! `<generation>` is the first 16 hex digits of the SHA-256 of the header of the app's `app.asar`
//! (what names its version), or `dev` for an app run from a folder. Entries are also keyed by
//! build, global scope and the whole source, so a generation only exists to drop a whole old
//! version at once: once the first window is up, the other generations' directories are deleted,
//! and the `dev` one is emptied when it holds more than [`DEV_LIMIT`].
//!
//! `VERVE_CODE_CACHE=0` (or `off`, `false`) keeps no code. An app that was not launched (a test's
//! hub) has none either. A directory that cannot be opened leaves the isolate without a cache; it
//! is said once with `VERVE_ELECTRON_LOG=perf`.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use verve::Runtime;

use super::{Hub, lock};
use crate::log::diag;

/// How large the `dev` generation may grow before it is emptied.
const DEV_LIMIT: u64 = 64 << 20;
/// How long after the first window the old generations wait to be deleted.
const SWEEP_AFTER: Duration = Duration::from_secs(3);

impl Hub {
    /// Names the version of the app for the code cache: see the module's notes.
    pub fn set_code_cache_generation(&self, hash: String) {
        let short: String = hash.chars().take(16).collect();
        *lock(&self.cache_generation) = Some(short);
    }

    /// The code cache's generation directory, decided once; `None` when there is none to use.
    /// Each role has a directory of its own in it (`set_up_code_cache`).
    pub(crate) fn code_cache_dir(&self) -> Option<PathBuf> {
        self.code_cache
            .get_or_init(|| {
                if !self.told.load(Ordering::SeqCst) || off() {
                    return None;
                }
                let launch = self.launch();
                let user_data = crate::api::app::default_user_data(&launch);
                let generation = lock(&self.cache_generation)
                    .clone()
                    .unwrap_or_else(|| "dev".to_owned());
                let dir = user_data.join("Code Cache").join("verve").join(&generation);
                if generation == "dev" && size_of_dir(&dir) > DEV_LIMIT {
                    let _ = std::fs::remove_dir_all(&dir);
                }
                Some(dir)
            })
            .clone()
    }

    /// Gives `runtime` the app's code cache, before it loads any of the app's code. `role` is
    /// for the log.
    pub(crate) fn set_up_code_cache(&self, runtime: &mut Runtime, role: &str) {
        let Some(generation) = self.code_cache_dir() else {
            return;
        };
        let dir = generation.join(if role == "main" { "main" } else { "renderer" });
        if let Err(error) = runtime.set_code_cache_dir_with_user_secret(&dir) {
            diag!(
                self.log(),
                Perf,
                Info,
                "no code cache for {role} in {}: {error}",
                dir.display()
            );
        }
    }

    /// Deletes the directories of the other generations, once, a little after the first window,
    /// on a thread of its own that nothing waits for.
    pub(crate) fn sweep_old_generations(&self) {
        let Some(current) = self.code_cache_dir() else {
            return;
        };
        if self.cache_swept.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("code-cache-sweep".into())
            .spawn(move || {
                std::thread::sleep(SWEEP_AFTER);
                sweep_generations(&current);
            });
    }
}

/// Whether the environment says to keep no code.
fn off() -> bool {
    std::env::var("VERVE_CODE_CACHE").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false"
        )
    })
}

/// Deletes the sibling directories of `current`, which are other generations'. Anything that is
/// not a directory is left alone, and so is a failure.
pub(crate) fn sweep_generations(current: &Path) {
    let Some(parent) = current.parent() else {
        return;
    };
    let Ok(listing) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in listing.filter_map(Result::ok) {
        let path = entry.path();
        if path != current && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// The bytes in the files of `dir` and of the directories in it; 0 for one that is not there.
fn size_of_dir(dir: &Path) -> u64 {
    let Ok(listing) = std::fs::read_dir(dir) else {
        return 0;
    };
    listing
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            Some(if meta.is_dir() {
                size_of_dir(&entry.path())
            } else {
                meta.len()
            })
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_other_generations_are_swept() {
        let root = std::env::temp_dir().join(format!("verve-gen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for generation in ["aaaa", "bbbb", "dev"] {
            std::fs::create_dir_all(root.join(generation)).expect("a generation");
            std::fs::write(root.join(generation).join("x.pack"), b"x").expect("a pack");
        }
        std::fs::write(root.join("note"), b"x").expect("a file");
        std::fs::create_dir_all(root.join("bbbb/main")).expect("a role");
        std::fs::write(root.join("bbbb/main/y.pack"), b"y").expect("a pack");
        sweep_generations(&root.join("bbbb"));
        assert!(root.join("bbbb/x.pack").exists());
        assert!(root.join("bbbb/main/y.pack").exists());
        assert!(!root.join("aaaa").exists());
        assert!(!root.join("dev").exists());
        assert!(root.join("note").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
