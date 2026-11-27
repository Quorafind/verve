//! What a packager finds in a release `electron.exe`: the fuse section `@electron/fuses` flips and
//! the resources `rcedit` rewrites. The tests read the file named by `VERVE_RELEASE_EXE` and are
//! ignored without it, because they need a release build that no test builds:
//!
//! ```text
//! cargo build --release -p verve-gpui --bin electron --features jit
//! VERVE_RELEASE_EXE=target/release/electron.exe cargo test -p verve-gpui --test release_exe -- --ignored
//! ```
#![allow(clippy::unwrap_used)]

use std::path::PathBuf;

/// The sentinel `@electron/fuses` 2.1.3 searches for. It is spelled here, in a test, and once in
/// the executable.
const SENTINEL: &[u8] = b"dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX";

/// The numbers and strings of `electron.rc` are Electron's API version, which is what
/// `process.versions.electron` and `--version` say. No release build is needed to know.
#[test]
fn the_resource_script_names_the_electron_version_the_runtime_reports() {
    let rc = include_str!("../resources/windows/electron.rc");
    let version = verve_electron::ELECTRON_VERSION;
    let numbers = format!("{},0", version.replace('.', ","));
    for key in ["FILEVERSION", "PRODUCTVERSION"] {
        assert!(
            rc.contains(&format!("{key} {numbers}")),
            "{key} is not {numbers}"
        );
    }
    for key in ["FileVersion", "ProductVersion"] {
        assert!(
            rc.contains(&format!("VALUE \"{key}\", \"{version}\"")),
            "{key} is not {version}"
        );
    }
}

fn release_exe() -> Vec<u8> {
    let path = std::env::var_os("VERVE_RELEASE_EXE").expect("VERVE_RELEASE_EXE names the exe");
    std::fs::read(PathBuf::from(path)).unwrap()
}

fn find_all(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    haystack
        .windows(needle.len())
        .enumerate()
        .filter(|(_, window)| *window == needle)
        .map(|(at, _)| at)
        .collect()
}

#[cfg(windows)]
fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// Whether `bytes` holds a `VERSIONINFO` string `key` = `value`: the key and its NUL in UTF-16,
/// up to two bytes of alignment, then the value.
#[cfg(windows)]
fn has_version_string(bytes: &[u8], key: &str, value: &str) -> bool {
    let mut needle = utf16(key);
    needle.extend([0, 0]);
    find_all(bytes, &needle).into_iter().any(|at| {
        let after = &bytes[at + needle.len()..];
        let value = utf16(value);
        [0, 2].iter().any(|pad| after[*pad..].starts_with(&value))
    })
}

#[test]
#[ignore = "needs VERVE_RELEASE_EXE, a release electron.exe"]
fn the_fuse_wire_is_in_the_file_once_with_electron_39s_defaults() {
    let exe = release_exe();
    let found = find_all(&exe, SENTINEL);
    assert_eq!(found.len(), 1, "the sentinel must appear exactly once");
    let wire = found[0] + SENTINEL.len();
    assert_eq!(exe[wire], 1, "the version byte is the number 1");
    assert_eq!(exe[wire + 1], 8, "Electron 39's wire has 8 fuses");
    assert_eq!(&exe[wire + 2..wire + 10], b"10110001");
}

#[test]
#[ignore = "needs VERVE_RELEASE_EXE, a release electron.exe"]
#[cfg(windows)]
fn the_version_information_and_manifest_are_in_the_resources() {
    let exe = release_exe();
    assert!(!find_all(&exe, &utf16("VS_VERSION_INFO")).is_empty());
    for (key, value) in [
        ("CompanyName", "Verve"),
        ("FileDescription", "Electron"),
        ("FileVersion", "39.2.0"),
        ("InternalName", "electron"),
        ("OriginalFilename", "electron.exe"),
        ("ProductName", "Electron"),
        ("ProductVersion", "39.2.0"),
    ] {
        assert!(has_version_string(&exe, key, value), "{key} = {value}");
    }
    assert!(!find_all(&exe, b"PerMonitorV2").is_empty());
    assert!(!find_all(&exe, b"Microsoft.Windows.Common-Controls").is_empty());
}

/// The headers of the PE file: a section named `.fuses`, a resource section, and the `windows`
/// subsystem (2), so that starting the program opens no console.
#[test]
#[ignore = "needs VERVE_RELEASE_EXE, a release electron.exe"]
#[cfg(windows)]
fn the_pe_has_the_fuse_and_resource_sections_and_the_gui_subsystem() {
    let exe = release_exe();
    let u16_at = |at: usize| usize::from(u16::from_le_bytes([exe[at], exe[at + 1]]));
    let u32_at = |at: usize| u32::from_le_bytes(exe[at..at + 4].try_into().unwrap()) as usize;
    let pe = u32_at(0x3c);
    assert_eq!(&exe[pe..pe + 4], b"PE\0\0");
    let sections = u16_at(pe + 6);
    let optional = pe + 24;
    assert_eq!(u16_at(optional + 68), 2, "IMAGE_SUBSYSTEM_WINDOWS_GUI");
    let table = optional + u16_at(pe + 20);
    let names: Vec<&[u8]> = (0..sections)
        .map(|n| {
            let name = &exe[table + n * 40..table + n * 40 + 8];
            name.split(|byte| *byte == 0).next().unwrap()
        })
        .collect();
    assert!(names.contains(&&b".fuses"[..]), "sections: {names:?}");
    assert!(names.contains(&&b".rsrc"[..]), "sections: {names:?}");
}
