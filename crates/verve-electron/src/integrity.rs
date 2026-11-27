//! `ElectronAsarIntegrity`: the hash of an `app.asar`'s header that a packager writes into the
//! executable, and that `EnableEmbeddedAsarIntegrityValidation` makes the launcher compare with the
//! archive it is about to run (the file digests inside are `verve-asar`'s).
//!
//! On Windows the record is the resource `INTEGRITY`/`ELECTRONASAR`, a JSON array of
//! `{ "file": "resources\\app.asar", "alg": "SHA256", "value": "<hex>" }` that electron-builder
//! 26 writes with `resedit`; on macOS it is the `ElectronAsarIntegrity` dictionary of
//! `Info.plist`, keyed by `Resources/app.asar`. The messages are those of Electron 39.8.10's
//! `archive_win.cc` and `asar_util.cc`, which end the process with them.

use std::path::Path;

#[cfg(any(windows, test))]
use serde_json::Value;

/// What a packager recorded for one archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    file: String,
    alg: String,
    value: String,
}

/// The records of this executable.
///
/// # Errors
///
/// What Electron's `FindResource failed` says: the executable has none. Linux has no such
/// record, and Electron does not check there.
pub fn embedded_records(exe: &Path) -> Result<Vec<Record>, String> {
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

/// Compares the header hash of `app_asar` with its record, as Electron does before it loads the
/// archive. `base` is what the record's path is relative to: the executable's folder on Windows,
/// `Contents` on macOS.
///
/// # Errors
///
/// The `FATAL` line Electron 39.8.10 prints for a missing record or a hash that differs.
pub fn check(
    records: &[Record],
    base: &Path,
    app_asar: &Path,
    header_hash: &str,
) -> Result<(), String> {
    let relative = app_asar.strip_prefix(base).unwrap_or(app_asar);
    let windows_path = relative.to_string_lossy().replace('/', "\\");
    let wanted = windows_path.to_ascii_lowercase();
    let record = records
        .iter()
        .find(|record| record.file.replace('/', "\\").to_ascii_lowercase() == wanted)
        .ok_or_else(|| format!("Failed to find file integrity info for {windows_path}"))?;
    if !record.alg.is_empty() && !record.alg.eq_ignore_ascii_case("sha256") {
        return Err(format!(
            "Integrity check failed for asar archive: {} is not SHA256",
            record.alg
        ));
    }
    if record.value.eq_ignore_ascii_case(header_hash) {
        return Ok(());
    }
    Err(format!(
        "Integrity check failed for asar archive ({} vs {header_hash})",
        record.value
    ))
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
        let base = Path::new("C:/app");
        let asar = base.join("resources").join("app.asar");
        assert_eq!(check(&records, base, &asar, HASH), Ok(()));
    }

    #[test]
    fn an_archive_without_a_record_is_named_as_electron_names_it() {
        let base = Path::new("C:/app");
        let asar = base.join("resources").join("app.asar");
        let other = [record("resources\\other.asar", HASH)];
        assert_eq!(
            check(&other, base, &asar, HASH),
            Err("Failed to find file integrity info for resources\\app.asar".into())
        );
    }

    #[test]
    fn a_different_hash_says_what_it_was_and_what_it_should_be() {
        let base = Path::new("C:/app");
        let asar = base.join("resources").join("app.asar");
        let zeros = "0".repeat(64);
        let records = [record("resources\\app.asar", &zeros)];
        assert_eq!(
            check(&records, base, &asar, HASH),
            Err(format!(
                "Integrity check failed for asar archive ({zeros} vs {HASH})"
            ))
        );
    }

    #[test]
    fn an_algorithm_other_than_sha256_fails() {
        let base = Path::new("C:/app");
        let asar = base.join("resources").join("app.asar");
        let mut weak = record("resources\\app.asar", HASH);
        weak.alg = "MD5".into();
        assert!(check(&[weak], base, &asar, HASH).is_err());
    }
}
