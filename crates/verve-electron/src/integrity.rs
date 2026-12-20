//! `ElectronAsarIntegrity`: the hash of an `app.asar`'s header that a packager writes into the
//! executable, and that `EnableEmbeddedAsarIntegrityValidation` makes the launcher compare with the
//! archive it is about to run (the file digests inside are `verve-asar`'s).
//!
//! On Windows the record is the resource `INTEGRITY`/`ELECTRONASAR`, a JSON array of
//! `{ "file": "resources\\app.asar", "alg": "SHA256", "value": "<hex>" }` that electron-builder
//! 26 writes with `resedit`; on macOS it is the `ElectronAsarIntegrity` dictionary of
//! `Info.plist`, keyed by `Resources/app.asar`. The messages are those of Electron 39.8.10's
//! `archive_win.cc` and `asar_util.cc`, which end the process with them.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[cfg(any(windows, test))]
use serde_json::Value;
use verve_asar::HeaderCheck;

/// What a packager recorded for one archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    file: String,
    alg: String,
    value: String,
}

impl Record {
    /// A record, as a test writes one.
    #[cfg(all(test, any(windows, target_os = "macos")))]
    pub(crate) fn new(file: &str, alg: &str, value: &str) -> Self {
        Self {
            file: file.into(),
            alg: alg.into(),
            value: value.into(),
        }
    }
}

/// The records of this executable.
///
/// # Errors
///
/// What Electron's `FindResource failed` says: the executable has none. Linux has no such
/// record, and Electron does not check there.
pub(crate) fn embedded_records(exe: &Path) -> Result<Vec<Record>, String> {
    #[cfg(windows)]
    {
        let _ = exe;
        let json = resource_text().ok_or("FindResource failed.")?;
        parse_json(&json)
    }
    #[cfg(target_os = "macos")]
    {
        let plist = exe
            .parent()
            .and_then(Path::parent)
            .map(|dir| dir.join("Info.plist"));
        let text = plist.and_then(|path| std::fs::read_to_string(path).ok());
        Ok(parse_plist(&text.ok_or("Info.plist could not be read")?))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = exe;
        Ok(Vec::new())
    }
}

/// The text of the `INTEGRITY`/`ELECTRONASAR` resource, if the executable has it.
#[cfg(windows)]
fn resource_text() -> Option<String> {
    use windows_sys::Win32::System::LibraryLoader::{
        FindResourceW, GetModuleHandleW, LoadResource, LockResource, SizeofResource,
    };
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(Some(0)).collect() };
    let (name, kind) = (wide("ELECTRONASAR"), wide("INTEGRITY"));
    // SAFETY: the names end with NUL and outlive the calls; a resource's memory is mapped for
    // the life of the module, and `SizeofResource` is its length.
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let found = FindResourceW(module, name.as_ptr(), kind.as_ptr());
        if found.is_null() {
            return None;
        }
        let loaded = LoadResource(module, found);
        let size = SizeofResource(module, found) as usize;
        let data = LockResource(loaded).cast::<u8>();
        if loaded.is_null() || data.is_null() {
            return None;
        }
        Some(String::from_utf8_lossy(std::slice::from_raw_parts(data, size)).into_owned())
    }
}

/// The records a Windows resource holds.
#[cfg(any(windows, test))]
fn parse_json(text: &str) -> Result<Vec<Record>, String> {
    let json: Value = serde_json::from_str(text)
        .map_err(|error| format!("the integrity record is not JSON: {error}"))?;
    let field = |entry: &Value, name: &str| entry[name].as_str().map(str::to_owned);
    let list = json
        .as_array()
        .ok_or("the integrity record is not a list")?;
    list.iter()
        .map(|entry| {
            Ok(Record {
                file: field(entry, "file").ok_or("an integrity record has no file")?,
                alg: field(entry, "alg").unwrap_or_default(),
                value: field(entry, "value").ok_or("an integrity record has no value")?,
            })
        })
        .collect()
}

/// The records of an `Info.plist`'s `ElectronAsarIntegrity` dictionary: for each archive, its
/// `algorithm` and `hash`. Only the XML form is read, which is what packagers write.
#[cfg(any(target_os = "macos", test))]
fn parse_plist(text: &str) -> Vec<Record> {
    let Some(start) = text.find("<key>ElectronAsarIntegrity</key>") else {
        return Vec::new();
    };
    let mut records = Vec::new();
    let mut depth = 0_i32;
    let (mut file, mut alg, mut last_key) = (String::new(), String::new(), String::new());
    let mut rest = &text[start..];
    while let Some(open) = rest.find('<') {
        rest = &rest[open..];
        let Some(close) = rest.find('>') else { break };
        let tag = &rest[1..close];
        rest = &rest[close + 1..];
        match tag {
            "dict" => depth += 1,
            "/dict" => {
                depth -= 1;
                if depth <= 0 {
                    break;
                }
            }
            "key" | "string" => {
                let end = rest.find('<').unwrap_or(rest.len());
                let content = rest[..end].to_owned();
                match (tag, depth, last_key.as_str()) {
                    ("key", 1, _) => file = content.clone(),
                    ("string", 2, "algorithm") => alg = content.clone(),
                    ("string", 2, "hash") => records.push(Record {
                        file: file.clone(),
                        alg: alg.clone(),
                        value: content.clone(),
                    }),
                    _ => {}
                }
                if tag == "key" {
                    last_key = content;
                }
            }
            _ => {}
        }
    }
    records
}

/// Where Electron looks for the archives it validates, `DIR_ASSETS`: the executable's folder, and
/// on macOS the bundle's `Contents`, which is what the record's `Resources/app.asar` is relative to.
fn assets_dir(exe: &Path) -> PathBuf {
    let dir = exe.parent().unwrap_or(Path::new("."));
    if cfg!(target_os = "macos") {
        dir.parent().unwrap_or(dir).to_path_buf()
    } else {
        dir.to_path_buf()
    }
}

/// `path` as a list of names, with `.` and `..` read lexically, Windows' verbatim prefix gone and,
/// where the file system ignores case, without a case: that is how `FilePath::AppendRelativePath`
/// compares them.
fn names(path: &Path) -> Vec<String> {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let fold = !cfg!(all(unix, not(target_os = "macos")));
    let mut names: Vec<String> = Vec::new();
    for component in path.components() {
        let text = match component {
            Component::ParentDir => {
                names.pop();
                continue;
            }
            Component::CurDir | Component::RootDir => continue,
            Component::Prefix(prefix) => prefix.as_os_str().to_string_lossy().into_owned(),
            Component::Normal(name) => name.to_string_lossy().into_owned(),
        };
        let text = strip_verbatim(&text);
        names.push(if fold { text.to_lowercase() } else { text });
    }
    names
}

fn strip_verbatim(text: &str) -> String {
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    text.strip_prefix(r"\\?\").unwrap_or(text).to_owned()
}

/// `path` without Windows' verbatim prefix, as Node's `realpath` gives it.
fn plain_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    let stripped = strip_verbatim(&text);
    if stripped.len() == text.len() {
        path
    } else {
        PathBuf::from(stripped)
    }
}

/// The names of `path` below `base`, or `None` when it is not below it.
fn below(base: &Path, path: &Path) -> Option<Vec<String>> {
    let (base, path) = (names(base), names(path));
    path.strip_prefix(base.as_slice()).map(<[String]>::to_vec)
}

/// The header check of an executable whose records `records` gives: asked about each archive as it
/// is opened, it leaves alone one outside the executable's folder (Electron's `RelativePath()` has
/// no value for it), and for one inside it finds the record, compares the hash with it and makes the
/// archive a validated one. Where Electron has no record to check against (Linux) it validates
/// nothing.
pub(crate) fn header_check_with(
    exe: &Path,
    records: impl Fn() -> Result<Vec<Record>, String> + Send + Sync + 'static,
) -> HeaderCheck {
    let base = assets_dir(exe);
    // The same folder as it really is, taken once: the exe may have been started through a
    // junction, a link, an 8.3 name or a `subst` drive, and the real paths the overlay passes in
    // are canonical.
    let real_base = plain_path(std::fs::canonicalize(&base).unwrap_or_else(|_| base.clone()));
    let loaded: OnceLock<Result<Vec<Record>, String>> = OnceLock::new();
    Arc::new(move |opened, real, hash| {
        if cfg!(not(any(windows, target_os = "macos"))) {
            return Ok(false);
        }
        // Every way to say where it is counts: the name as given; the name's own place, which is
        // its folder as it really is and its file name, where a link at the name is not followed;
        // and the archive's real path. A link out of the folder does not take an archive out of it,
        // and a path into it by another name does not either.
        let place = opened
            .parent()
            .zip(opened.file_name())
            .map(|(folder, name)| {
                plain_path(std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf()))
                    .join(name)
            });
        let Some(relative) = below(&base, opened)
            .or_else(|| below(&real_base, opened))
            .or_else(|| place.as_deref().and_then(|place| below(&real_base, place)))
            .or_else(|| below(&base, real))
            .or_else(|| below(&real_base, real))
        else {
            return Ok(false);
        };
        let Some(hash) = hash else {
            // A folder, or a file that cannot be opened: Electron gives it no archive, and the
            // disk must not answer for it.
            return Err(format!(
                "{} below the executable's folder is not an archive that can be opened",
                relative.join("\\")
            ));
        };
        let records = loaded
            .get_or_init(&records)
            .as_ref()
            .map_err(Clone::clone)?;
        lookup(records, &relative.join("\\"), hash).map(|()| true)
    })
}

/// [`header_check_with`] for the records this executable carries.
pub(crate) fn header_check(exe: &Path) -> HeaderCheck {
    let own = exe.to_path_buf();
    header_check_with(exe, move || embedded_records(&own))
}

/// Compares `header_hash` with the record for `relative`, a `\`-separated path below the assets
/// folder, as Electron does before it parses the archive. A record is an entry with a file, the
/// algorithm `sha256` and a value; Electron skips the others, so an archive that has only those
/// has none.
///
/// # Errors
///
/// The `FATAL` line Electron 39.8.10 prints for a missing record or a hash that differs.
fn lookup(records: &[Record], relative: &str, header_hash: &str) -> Result<(), String> {
    let wanted = relative.to_lowercase();
    let record = records
        .iter()
        .filter(|record| record.alg.eq_ignore_ascii_case("sha256") && !record.value.is_empty())
        .find(|record| record.file.replace('/', "\\").to_lowercase() == wanted)
        .ok_or_else(|| format!("Failed to find file integrity info for {wanted}"))?;
    if record.value.eq_ignore_ascii_case(header_hash) {
        return Ok(());
    }
    Err(format!(
        "Integrity check failed for asar archive ({} vs {header_hash})",
        record.value.to_ascii_lowercase()
    ))
}

/// The executable and the resources folder of a fixture laid out as the platform lays an app out:
/// `<dir>/electron.exe` with `<dir>/resources`, or `<dir>/X.app/Contents/MacOS/electron` with
/// `<dir>/X.app/Contents/Resources`, whose assets folder is `Contents`.
#[cfg(test)]
pub(crate) fn test_layout(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("verve-integrity-{name}-{}", std::process::id()));
    if cfg!(target_os = "macos") {
        let contents = dir.join("X.app").join("Contents");
        (
            contents.join("MacOS").join("electron"),
            contents.join("Resources"),
        )
    } else {
        (dir.join("electron.exe"), dir.join("resources"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "5b57804e9e6d1e15355db0a99bf82fbfb330c32e1685e5aa0b085e009414470b";

    fn record(file: &str, value: &str) -> Record {
        Record {
            file: file.into(),
            alg: "SHA256".into(),
            value: value.into(),
        }
    }

    #[test]
    fn the_resource_electron_builder_writes_is_read() {
        let json = format!(r#"[{{"file":"resources\\app.asar","alg":"SHA256","value":"{HASH}"}}]"#);
        assert_eq!(
            parse_json(&json),
            Ok(vec![record("resources\\app.asar", HASH)])
        );
        assert!(parse_json("not json").is_err());
    }

    #[test]
    fn the_plist_dictionary_is_read() {
        let plist = format!(
            "<plist><dict><key>CFBundleName</key><string>App</string>\
             <key>ElectronAsarIntegrity</key><dict><key>Resources/app.asar</key><dict>\
             <key>algorithm</key><string>SHA256</string><key>hash</key><string>{HASH}</string>\
             </dict></dict><key>LSMinimumSystemVersion</key><string>12.0</string></dict></plist>"
        );
        assert_eq!(
            parse_plist(&plist),
            vec![record("Resources/app.asar", HASH)]
        );
        assert!(parse_plist("<plist><dict></dict></plist>").is_empty());
    }

    #[test]
    fn a_matching_hash_passes_whatever_the_case_of_the_path() {
        let records = [record("Resources\\App.asar", &HASH.to_uppercase())];
        assert_eq!(lookup(&records, "resources\\app.asar", HASH), Ok(()));
    }

    #[test]
    fn an_archive_without_a_record_is_named_as_electron_names_it() {
        let other = [record("resources\\other.asar", HASH)];
        assert_eq!(
            lookup(&other, "resources\\App.asar", HASH),
            Err("Failed to find file integrity info for resources\\app.asar".into())
        );
    }

    #[test]
    fn a_different_hash_says_what_it_was_and_what_it_should_be() {
        let zeros = "0".repeat(64);
        let records = [record("resources\\app.asar", &zeros)];
        assert_eq!(
            lookup(&records, "resources\\app.asar", HASH),
            Err(format!(
                "Integrity check failed for asar archive ({zeros} vs {HASH})"
            ))
        );
    }

    /// Electron skips an entry without `sha256` or without a value, so an archive that has only
    /// such entries has no record.
    #[test]
    fn an_entry_electron_skips_is_no_record() {
        let mut weak = record("resources\\app.asar", HASH);
        weak.alg = "MD5".into();
        let mut none = record("resources\\app.asar", HASH);
        none.alg = String::new();
        let empty = record("resources\\app.asar", "");
        for skipped in [weak, none, empty] {
            let error = lookup(&[skipped], "resources\\app.asar", HASH).unwrap_err();
            assert!(
                error.starts_with("Failed to find file integrity info"),
                "{error}"
            );
        }
    }

    fn check_of(exe: &Path, records: Vec<Record>) -> HeaderCheck {
        header_check_with(exe, move || Ok(records.clone()))
    }

    /// Electron 39.2.0 `Archive::Init` checks every archive under `DIR_ASSETS`, not only
    /// `resources/app.asar`; one outside is not its business. Where it has no record to check
    /// (Linux) nothing is checked.
    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn every_archive_below_the_executables_folder_is_checked_and_one_outside_is_not() {
        let (exe, resources) = test_layout("every");
        let check = check_of(&exe, vec![record("resources\\app.asar", HASH)]);
        let under = |name: &str| {
            let path = resources.join(name);
            check(&path, &path, Some(HASH))
        };
        assert_eq!(under("app.asar"), Ok(true));
        let missing = under("plugins.asar").unwrap_err();
        assert_eq!(
            missing,
            "Failed to find file integrity info for resources\\plugins.asar"
        );
        let elsewhere = std::env::temp_dir().join("other").join("user.asar");
        assert_eq!(check(&elsewhere, &elsewhere, Some("0")), Ok(false));
        assert_eq!(check(&elsewhere, &elsewhere, None), Ok(false));
        // The hash of other bytes is refused.
        let path = resources.join("app.asar");
        assert!(check(&path, &path, Some(&"0".repeat(64))).is_err());
    }

    /// The executable was started through a junction (or a link): the archive's real path is in
    /// the folder it really is, and a name below the folder as it was reached that is swapped for a
    /// link to somewhere else is still below it, so the disk is not asked.
    #[test]
    #[cfg(windows)]
    fn an_executable_started_through_a_junction_is_still_the_folder_of_its_archives() {
        crate::test_util::bounded(20, || {
            let (_, resources) = test_layout("junction-real");
            let real = resources.parent().expect("a folder").to_path_buf();
            std::fs::create_dir_all(&resources).expect("a folder");
            let alias = real.with_file_name(format!(
                "{}-alias",
                real.file_name().unwrap().to_string_lossy()
            ));
            let _ = std::fs::remove_dir(&alias);
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&alias)
                .arg(&real)
                .output()
                .expect("cmd");
            assert!(made.status.success());
            let check = check_of(
                &alias.join("electron.exe"),
                vec![record(r"resources\app.asar", HASH)],
            );
            // The archive by its real path, opened by the alias, and a name swapped for a link.
            let by_real = resources.join("app.asar");
            assert_eq!(check(&by_real, &by_real, Some(HASH)), Ok(true));
            let outside = std::env::temp_dir().join("evil-folder");
            let swapped = resources.join("link.asar");
            let refused = check(&swapped, &outside, None).unwrap_err();
            assert!(
                refused.contains("not an archive that can be opened"),
                "{refused}"
            );
            let _ = std::fs::remove_dir(&alias);
        });
    }

    /// A name below the folder that is a folder, or a file nobody can open, has no archive in
    /// Electron, and here the disk may not answer for it.
    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn a_name_below_the_folder_that_is_no_archive_is_refused() {
        let (exe, resources) = test_layout("not-archive");
        let check = check_of(&exe, vec![record("resources\\app.asar", HASH)]);
        let path = resources.join("app.asar");
        let refused = check(&path, &path, None).unwrap_err();
        assert!(
            refused.contains("not an archive that can be opened"),
            "{refused}"
        );
    }

    /// A path into the folder by another name (a `..`, another case) is still in it, and so is an
    /// archive that really lies there behind a link from elsewhere.
    #[test]
    #[cfg(windows)]
    fn another_spelling_of_the_path_is_still_below_the_folder() {
        let (exe, resources) = test_layout("spelling");
        let check = check_of(&exe, vec![record("resources\\app.asar", HASH)]);
        let spelled = resources
            .parent()
            .expect("a folder")
            .join("x")
            .join("..")
            .join("RESOURCES")
            .join("app.asar");
        assert_eq!(check(&spelled, &spelled, Some(HASH)), Ok(true));
        let outside = std::env::temp_dir().join("other").join("link.asar");
        let real = resources.join("app.asar");
        assert_eq!(check(&outside, &real, Some(HASH)), Ok(true));
    }

    #[test]
    #[cfg(not(any(windows, target_os = "macos")))]
    fn nothing_is_checked_where_electron_has_no_record() {
        let (exe, resources) = test_layout("linux");
        let check = check_of(&exe, Vec::new());
        let path = resources.join("app.asar");
        assert_eq!(check(&path, &path, Some(HASH)), Ok(false));
    }

    /// Electron 39.8.10: no resource at all is `FindResource failed.`, once an archive below the
    /// folder is opened.
    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn no_records_at_all_fail_the_archives_that_need_them_only() {
        let (exe, resources) = test_layout("none");
        let check = header_check_with(&exe, || Err("FindResource failed.".to_owned()));
        let under = resources.join("app.asar");
        assert_eq!(
            check(&under, &under, Some(HASH)),
            Err("FindResource failed.".into())
        );
        let outside = std::env::temp_dir().join("elsewhere.asar");
        assert_eq!(check(&outside, &outside, Some(HASH)), Ok(false));
    }
}
