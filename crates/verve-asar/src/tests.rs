//! The archive reader on its own: the format, the tree, links, unpacked files, integrity.

use sha2::{Digest, Sha256};
use verve::encoding::hex;
use verve::vfs::{Kind, Overlay as _};

use crate::archive::{Archive, AsarError, Entry, Place};
use std::sync::Arc;

use crate::overlay::{AsarOptions, AsarOverlay, HeaderCheck};

#[path = "../tests/support/mod.rs"]
mod support;

use support::{Dir, Pack, bounded, raw};

fn options(validate_integrity: bool) -> AsarOptions {
    AsarOptions {
        validate_integrity,
        ..AsarOptions::default()
    }
}

fn message(error: &std::io::Error) -> String {
    AsarError::of(error).map_or_else(|| error.to_string(), |e| e.message().to_owned())
}

#[test]
fn nested_files_are_read_from_where_the_header_puts_them() {
    let dir = Dir::new("nested");
    let at = dir.at("app.asar");
    Pack::new()
        .file("package.json", b"{\"main\":\"main.js\"}")
        .file("dist/main.js", b"console.log(1)")
        .file("dist/deep/er/x.txt", b"deep")
        .file("empty.txt", b"")
        .write(&at);
    let archive = Archive::open(&at, &options(false)).unwrap();
    assert_eq!(
        archive.read("package.json").unwrap(),
        b"{\"main\":\"main.js\"}"
    );
    assert_eq!(archive.read("dist/main.js").unwrap(), b"console.log(1)");
    assert_eq!(archive.read("dist/deep/er/x.txt").unwrap(), b"deep");
    assert_eq!(archive.read("empty.txt").unwrap(), b"");
    // The same path, written any way a caller might.
    assert_eq!(
        archive.read("dist/./deep//er/../er/x.txt").unwrap(),
        b"deep"
    );
}

#[test]
fn a_folder_lists_its_names_with_their_kinds() {
    let dir = Dir::new("list");
    let at = dir.at("app.asar");
    Pack::new()
        .file("b.txt", b"b")
        .file("a/inner.txt", b"i")
        .link("l", "b.txt")
        .write(&at);
    let archive = Archive::open(&at, &options(false)).unwrap();
    assert_eq!(
        archive.list("").unwrap(),
        [
            ("a".to_owned(), Kind::Dir),
            ("b.txt".to_owned(), Kind::File),
            ("l".to_owned(), Kind::Symlink),
        ]
    );
    assert_eq!(
        archive.list("a").unwrap(),
        [("inner.txt".to_owned(), Kind::File)]
    );
}

#[test]
fn missing_entries_and_files_read_as_folders_fail_in_electrons_words() {
    let dir = Dir::new("errors");
    let at = dir.at("app.asar");
    Pack::new().file("a.txt", b"a").write(&at);
    let archive = Archive::open(&at, &options(false)).unwrap();
    let missing = archive.read("nope/x.txt").unwrap_err();
    assert_eq!(
        message(&missing),
        format!("ENOENT, nope/x.txt not found in {}", at.display())
    );
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    let through_a_file = archive.read("a.txt/x").unwrap_err();
    assert_eq!(through_a_file.kind(), std::io::ErrorKind::NotFound);
    let not_dir = archive.list("a.txt").unwrap_err();
    assert_eq!(message(&not_dir), "ENOTDIR, not a directory");
    assert_eq!(not_dir.kind(), std::io::ErrorKind::NotADirectory);
    let dir_read = archive.read("").unwrap_err();
    assert_eq!(dir_read.kind(), std::io::ErrorKind::IsADirectory);
}

#[test]
fn links_are_followed_on_the_way_and_at_the_end_when_asked() {
    let dir = Dir::new("links");
    let at = dir.at("app.asar");
    Pack::new()
        .file("lib/main.js", b"main")
        .link("latest", "lib/main.js")
        .link("libs", "lib")
        .link("again", "latest")
        .link("loop-a", "loop-b")
        .link("loop-b", "loop-a")
        .link("up", "lib/../../out")
        .write(&at);
    let archive = Archive::open(&at, &options(false)).unwrap();
    assert_eq!(archive.read("latest").unwrap(), b"main");
    assert_eq!(archive.read("libs/main.js").unwrap(), b"main");
    assert_eq!(archive.read("again").unwrap(), b"main");
    assert_eq!(archive.resolve("again", true).unwrap().path, "lib/main.js");
    assert_eq!(
        archive.resolve("libs/main.js", true).unwrap().path,
        "lib/main.js"
    );
    // Not followed at the end, a link is the link.
    let link = archive.resolve("latest", false).unwrap();
    assert!(matches!(link.entry, Entry::Link(target) if target == "lib/main.js"));
    // A loop and a link out of the root are not found.
    assert_eq!(
        archive.read("loop-a").unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        archive.read("up").unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn unpacked_files_are_the_real_ones_beside_the_archive() {
    let dir = Dir::new("unpacked");
    let at = dir.at("app.asar");
    Pack::new()
        .file("a.txt", b"packed")
        .unpacked("native/addon.node", b"MZ-not-really")
        .write(&at);
    let archive = Archive::open(&at, &options(false)).unwrap();
    assert_eq!(archive.read("native/addon.node").unwrap(), b"MZ-not-really");
    let found = archive.resolve("native/addon.node", true).unwrap();
    let Entry::File(file) = found.entry else {
        panic!("a file");
    };
    assert!(matches!(file.place, Place::Unpacked));
    assert_eq!(file.size, 13);
    assert_eq!(
        archive.unpacked_path("native/addon.node"),
        dir.at("app.asar.unpacked")
            .join("native")
            .join("addon.node")
    );
    // The folder its file is in lists as the archive lists it.
    assert_eq!(
        archive.list("native").unwrap(),
        [("addon.node".to_owned(), Kind::File)]
    );
}

#[test]
fn a_folder_marked_unpacked_unpacks_what_is_in_it() {
    let dir = Dir::new("unpacked-dir");
    let at = dir.at("app.asar");
    let json = br#"{"files":{"bin":{"unpacked":true,"files":{"tool":{"size":4}}}}}"#;
    std::fs::write(&at, raw(json, b"")).unwrap();
    std::fs::create_dir_all(dir.at("app.asar.unpacked/bin")).unwrap();
    std::fs::write(dir.at("app.asar.unpacked/bin/tool"), b"tool").unwrap();
    let archive = Archive::open(&at, &options(false)).unwrap();
    assert_eq!(archive.read("bin/tool").unwrap(), b"tool");
}

#[test]
fn executable_files_say_so() {
    let dir = Dir::new("executable");
    let at = dir.at("app.asar");
    Pack::new()
        .executable("run.sh", b"#!/bin/sh")
        .file("a", b"a")
        .write(&at);
    let archive = Archive::open(&at, &options(false)).unwrap();
    let executable = |inner: &str| match archive.resolve(inner, true).unwrap().entry {
        Entry::File(file) => file.executable,
        _ => panic!("a file"),
    };
    assert!(executable("run.sh"));
    assert!(!executable("a"));
}

#[test]
fn a_file_that_is_not_an_archive_is_an_invalid_package() {
    let dir = Dir::new("invalid");
    let cases: [(&str, Vec<u8>); 5] = [
        ("empty", Vec::new()),
        ("text", b"this is not an archive at all".to_vec()),
        ("json", raw(b"not json", b"")),
        ("no-files", raw(b"{}", b"")),
        ("cut", raw(br#"{"files":{}}"#, b"")[..14].to_vec()),
    ];
    for (name, bytes) in cases {
        let at = dir.at(&format!("{name}.asar"));
        std::fs::write(&at, bytes).unwrap();
        let error = Archive::open(&at, &options(false)).err().unwrap();
        assert_eq!(
            message(&error),
            format!("Invalid package {}", at.display()),
            "{name}"
        );
    }
    // A header that claims more than Electron's reader accepts.
    let at = dir.at("huge.asar");
    let mut huge = raw(br#"{"files":{}}"#, b"");
    huge[4..8].copy_from_slice(&(300u32 << 20).to_le_bytes());
    std::fs::write(&at, huge).unwrap();
    assert!(Archive::open(&at, &options(false)).is_err());
}

#[test]
fn an_offset_past_two_to_the_fifty_third_is_read_exactly_and_refused_as_out_of_the_archive() {
    let dir = Dir::new("offset");
    let at = dir.at("app.asar");
    // 2^53 + 1 is not a number JSON-as-doubles can hold; as a string it is exact.
    let json = br#"{"files":{"far":{"size":1,"offset":"9007199254740993"},"near":{"size":2,"offset":"0"}}}"#;
    std::fs::write(&at, raw(json, b"ok")).unwrap();
    let archive = Archive::open(&at, &options(false)).unwrap();
    assert_eq!(archive.read("near").unwrap(), b"ok");
    let error = archive.read("far").unwrap_err();
    assert_eq!(message(&error), format!("Invalid package {}", at.display()));
}

#[test]
fn integrity_is_checked_block_by_block_only_when_asked() {
    let dir = Dir::new("integrity");
    let at = dir.at("app.asar");
    Pack::new()
        .with_integrity(4)
        .file("a.txt", b"0123456789")
        .file("empty.txt", b"")
        .write(&at);
    let archive = Archive::open(&at, &options(true)).unwrap();
    assert_eq!(archive.read("a.txt").unwrap(), b"0123456789");
    assert_eq!(archive.read("empty.txt").unwrap(), b"");

    // One byte of the last block changes on the disk.
    let mut bytes = std::fs::read(&at).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&at, bytes).unwrap();
    let checked = Archive::open(&at, &options(true)).unwrap();
    let error = checked.read("a.txt").unwrap_err();
    assert!(AsarError::of(&error).unwrap().is_integrity());
    assert!(message(&error).starts_with("Integrity check failed for asar archive"));
    let unchecked = Archive::open(&at, &options(false)).unwrap();
    assert!(unchecked.read("a.txt").is_ok());
}

#[test]
fn the_header_hash_is_the_sha256_of_the_json() {
    let dir = Dir::new("hash");
    let at = dir.at("app.asar");
    Pack::new().file("a.txt", b"a").write(&at);
    let bytes = std::fs::read(&at).unwrap();
    let json_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let expected = hex(&Sha256::digest(&bytes[16..16 + json_len]));
    assert_eq!(
        Archive::open(&at, &options(false)).unwrap().header_hash(),
        expected
    );
}

/// Opens `json` as the header of an archive holding `abc` at offset 0, with `options`.
fn open_header(name: &str, json: &str, options: &AsarOptions) -> std::io::Result<Arc<Archive>> {
    let dir = Dir::new(name);
    let at = dir.at("app.asar");
    std::fs::write(&at, raw(json.as_bytes(), b"abc")).unwrap();
    Archive::open(&at, options)
}

fn checked(check: HeaderCheck) -> AsarOptions {
    AsarOptions {
        header_check: Some(check),
        ..AsarOptions::default()
    }
}

#[test]
fn a_packed_file_of_a_validated_archive_without_a_complete_digest_is_a_failure() {
    let digest = hex(&Sha256::digest(b"abc"));
    let complete =
        format!(r#"{{"algorithm":"SHA256","hash":"{digest}","blockSize":4194304,"blocks":["x"]}}"#);
    let cases = [
        // No record at all.
        String::new(),
        // One without the block list, one without a block size, one with another algorithm.
        format!(r#","integrity":{{"algorithm":"SHA256","hash":"{digest}","blockSize":4}}"#),
        format!(r#","integrity":{{"algorithm":"SHA256","hash":"{digest}","blocks":[]}}"#),
        format!(
            r#","integrity":{{"algorithm":"sha1","hash":"{digest}","blockSize":4,"blocks":[]}}"#
        ),
        // And one that is not even an object.
        r#","integrity":"abc""#.to_owned(),
    ];
    for (n, bad) in cases.iter().enumerate() {
        let json = format!(
            r#"{{"files":{{"good":{{"size":3,"offset":"0","integrity":{complete}}},"bad":{{"size":3,"offset":"0"{bad}}},"free":{{"size":3,"unpacked":true}}}}}}"#
        );
        let archive = open_header("no-digest", &json, &options(true)).unwrap();
        assert_eq!(archive.read("good").unwrap(), b"abc");
        for look in [
            archive.read("bad").map(drop),
            archive.resolve("bad", true).map(drop),
        ] {
            let error = look.unwrap_err();
            assert!(AsarError::of(&error).unwrap().is_integrity(), "case {n}");
            assert_eq!(
                message(&error),
                "Failed to read integrity for file in ASAR archive"
            );
        }
        // Electron looks nothing up for an unpacked file.
        assert!(archive.resolve("free", true).is_ok());
        // An archive nobody asked to validate reads the same file.
        let plain = open_header("no-digest-plain", &json, &options(false)).unwrap();
        assert_eq!(plain.read("bad").unwrap(), b"abc");
    }
}

#[test]
fn the_header_check_sees_the_hash_of_the_bytes_that_are_parsed() {
    let dir = Dir::new("header-check");
    let at = dir.at("app.asar");
    Pack::new().file("a.txt", b"a").write(&at);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let archive = Archive::open(
        &at,
        &checked(Arc::new(move |opened, _, hash| {
            sink.lock()
                .unwrap()
                .push((opened.to_path_buf(), hash.map(str::to_owned)));
            Ok(false)
        })),
    )
    .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, at);
    assert_eq!(seen[0].1.as_deref(), Some(archive.header_hash()));
    // `Ok(false)` leaves the archive unvalidated: this one has no digests and still reads.
    assert_eq!(archive.read("a.txt").unwrap(), b"a");
}

#[test]
fn a_header_check_that_refuses_an_archive_fails_it_in_the_hosts_words() {
    let dir = Dir::new("header-refused");
    let at = dir.at("app.asar");
    Pack::new().file("a.txt", b"a").write(&at);
    let refuse: HeaderCheck =
        Arc::new(|_, _, hash| Err(format!("no record for {}", hash.unwrap_or("-"))));
    let error = Archive::open(&at, &checked(refuse)).err().unwrap();
    assert!(AsarError::of(&error).unwrap().is_integrity());
    assert!(message(&error).starts_with("no record for "));
}

#[test]
fn an_archive_replaced_after_it_was_opened_is_not_read_as_the_new_one() {
    let dir = Dir::new("replaced");
    let at = dir.at("app.asar");
    Pack::new()
        .with_integrity(4)
        .file("a.txt", b"0123456789")
        .write(&at);
    let archive = Archive::open(&at, &checked(Arc::new(|_, _, _| Ok(true)))).unwrap();
    let hash = archive.header_hash().to_owned();
    // The attacker's archive: other contents under a header of its own, with digests that agree.
    Pack::new()
        .with_integrity(4)
        .file("a.txt", b"EVIL-EVIL!")
        .write(&at);
    assert_eq!(archive.header_hash(), hash);
    // The tree is the one that was checked, and its digests do not take the new bytes.
    let error = archive.read("a.txt").unwrap_err();
    assert!(AsarError::of(&error).unwrap().is_integrity());
}

#[test]
fn an_overlay_asks_the_header_check_about_every_archive_it_opens() {
    let dir = Dir::new("every-archive");
    Pack::new()
        .with_integrity(4)
        .file("x.js", b"ok")
        .write(&dir.at("app.asar"));
    Pack::new()
        .file("y.js", b"no")
        .write(&dir.at("plugins.asar"));
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&asked);
    let told = Arc::new(std::sync::Mutex::new(Vec::new()));
    let tell = Arc::clone(&told);
    let overlay = AsarOverlay::new(AsarOptions {
        header_check: Some(Arc::new(move |opened, _, _| {
            let name = opened.file_name().unwrap().to_string_lossy().into_owned();
            sink.lock().unwrap().push(name.clone());
            if name == "plugins.asar" {
                Err("Failed to find file integrity info for plugins.asar".to_owned())
            } else {
                Ok(true)
            }
        })),
        on_integrity_failure: Some(Arc::new(move |error| {
            tell.lock().unwrap().push(error.message().to_owned());
        })),
        ..AsarOptions::default()
    });
    let x = overlay.read(&dir.at("app.asar").join("x.js")).unwrap();
    assert_eq!(x.unwrap().as_ref(), b"ok");
    let y = overlay.read(&dir.at("plugins.asar").join("y.js")).unwrap();
    assert!(AsarError::of(&y.unwrap_err()).unwrap().is_integrity());
    assert_eq!(
        *told.lock().unwrap(),
        ["Failed to find file integrity info for plugins.asar"]
    );
    // `open` says the same without telling the host, and the refused archive is asked again.
    assert!(overlay.open(&dir.at("plugins.asar")).is_err());
    assert_eq!(told.lock().unwrap().len(), 1);
    assert_eq!(
        *asked.lock().unwrap(),
        ["app.asar", "plugins.asar", "plugins.asar"]
    );
}

/// A host that validates: an archive is `Ok(true)`, anything that is not one is refused.
fn strict() -> AsarOptions {
    checked(Arc::new(|opened, _, hash| match hash {
        Some(_) => Ok(true),
        None => Err(format!("{} is not an archive", opened.display())),
    }))
}

#[test]
fn a_folder_named_like_an_archive_is_refused_when_the_host_validates_and_the_disks_otherwise() {
    let dir = Dir::new("folder-asar");
    let at = dir.at("app.asar");
    std::fs::create_dir_all(&at).unwrap();
    std::fs::write(at.join("package.json"), "{}").unwrap();
    let told = Arc::new(std::sync::Mutex::new(0));
    let tell = Arc::clone(&told);
    let overlay = AsarOverlay::new(AsarOptions {
        on_integrity_failure: Some(Arc::new(move |_| *tell.lock().unwrap() += 1)),
        ..strict()
    });
    // An invalid package an app can catch, not an integrity failure that ends the process.
    let error = overlay.open(&at).unwrap_err();
    assert!(!AsarError::of(&error).unwrap().is_integrity());
    // The disk does not answer for it.
    let read = overlay.read(&at.join("package.json")).unwrap();
    let error = read.unwrap_err();
    assert!(message(&error).starts_with("Invalid package"));
    assert_eq!(*told.lock().unwrap(), 0);
    // A host that asks nothing leaves the folder to the disk, and `open` says it is no archive.
    let plain = AsarOverlay::new(AsarOptions::default());
    assert!(
        !AsarError::of(&plain.open(&at).unwrap_err())
            .unwrap()
            .is_integrity()
    );
    assert!(plain.read(&at.join("package.json")).is_none());
}

/// A file held open so that nobody else can open it: the way to make an archive unreadable on
/// Windows without touching permissions.
#[cfg(windows)]
#[test]
fn an_archive_that_cannot_be_opened_is_refused_when_the_host_validates() {
    bounded(20, || {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = Dir::new("locked-asar");
        let at = dir.at("app.asar");
        Pack::new().file("a.txt", b"a").write(&at);
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&at)
            .unwrap();
        let error = AsarOverlay::new(strict()).open(&at).unwrap_err();
        assert!(!AsarError::of(&error).unwrap().is_integrity());
        drop(held);
        assert!(AsarOverlay::new(strict()).open(&at).is_ok());
    });
}

#[test]
fn another_spelling_of_an_opened_archive_is_the_same_archive_even_if_a_folder_is_there_now() {
    bounded(20, || {
        let dir = Dir::new("spelling");
        let at = dir.at("app.asar");
        // Validated archives need every packed file's digest (`strict()` validates).
        Pack::new().with_integrity(4).file("a.txt", b"a").write(&at);
        std::fs::create_dir_all(dir.at("sub")).unwrap();
        let overlay = AsarOverlay::new(strict());
        overlay.open(&at).unwrap();
        // The archive is replaced by a folder that holds a file of the same name.
        let moved = dir.at("moved");
        std::fs::rename(&at, &moved).unwrap();
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join("a.txt"), "EVIL").unwrap();
        let other = dir.at("sub").join("..").join("app.asar").join("a.txt");
        let read = overlay.read(&other).unwrap().unwrap();
        assert_eq!(read.as_ref(), b"a");
    });
}

/// The archive's real path is the one the caller took before the open, and the file that was
/// opened must be the file at it: a name that was swapped between the two is no archive.
#[test]
fn an_archive_whose_real_path_is_another_file_than_the_one_opened_is_refused() {
    let dir = Dir::new("identity");
    let (genuine, other) = (dir.at("genuine.asar"), dir.at("other.asar"));
    Pack::new().file("a.txt", b"a").write(&genuine);
    Pack::new().file("a.txt", b"b").write(&other);
    let options = AsarOptions::default();
    // The opened file is `genuine`; the real path taken before says `other`.
    let error = Archive::open_real(&genuine, other.clone(), &options)
        .err()
        .unwrap();
    assert!(message(&error).starts_with("Invalid package"));
    // The same file under its own real path is fine, and that path is kept as it was given.
    let real = genuine.clone();
    let archive = Archive::open_real(&genuine, real.clone(), &options).unwrap();
    assert_eq!(archive.real_path(), real);
}

/// A link put at the name after the archive was opened does not change where the archive says it
/// is, and a file read through that answer is the archive's.
#[test]
#[cfg(windows)]
fn the_real_path_of_an_opened_archive_is_answered_from_the_cache() {
    bounded(20, || {
        let dir = Dir::new("real-cached");
        let at = dir.at("app.asar");
        Pack::new().file("a.txt", b"a").write(&at);
        let overlay = AsarOverlay::new(AsarOptions::default());
        overlay.open(&at).unwrap();
        let real = overlay.realpath(&at.join("a.txt")).unwrap().unwrap();
        // The archive is moved away and a junction to a folder with a file of the same name put there.
        let evil = dir.at("evil");
        std::fs::create_dir_all(&evil).unwrap();
        std::fs::write(evil.join("a.txt"), "EVIL").unwrap();
        std::fs::rename(&at, dir.at("moved")).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&at)
            .arg(&evil)
            .output()
            .unwrap();
        assert!(made.status.success());
        let read = overlay.read(&real).unwrap().unwrap();
        assert_eq!(read.as_ref(), b"a");
    });
}

/// A `.asar` name that is not there is not left to the disk where the host validates.
#[test]
fn a_missing_archive_name_is_not_found_and_not_left_to_the_disk_where_the_host_validates() {
    let dir = Dir::new("missing-name");
    let at = dir.at("gone.asar");
    let overlay = AsarOverlay::new(strict());
    let read = overlay.read(&at.join("a.txt")).unwrap();
    assert_eq!(read.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    let plain = AsarOverlay::new(AsarOptions::default());
    assert!(plain.read(&at.join("a.txt")).is_none());
}

#[test]
#[ignore = "wall-clock bound; run with --ignored on a quiet machine"]
fn a_header_of_ten_thousand_files_opens_quickly() {
    let dir = Dir::new("large");
    let at = dir.at("app.asar");
    let mut pack = Pack::new();
    for n in 0..10_000 {
        pack = pack.file(&format!("node_modules/pkg{}/lib/file{n}.js", n % 100), b"x");
    }
    pack.write(&at);
    let started = std::time::Instant::now();
    let archive = Archive::open(&at, &options(false)).unwrap();
    // The brief's bound is 20 ms for a release build; a debug build gets room.
    assert!(started.elapsed() < std::time::Duration::from_millis(500));
    assert_eq!(
        archive.read("node_modules/pkg7/lib/file107.js").unwrap(),
        b"x"
    );
}

#[test]
fn only_the_whole_files_digest_is_compared() {
    let dir = Dir::new("whole-digest");
    let at = dir.at("app.asar");
    // A header as `@electron/asar` writes it, with block digests nothing here compares.
    let digest = hex(&Sha256::digest(b"abc"));
    let json = format!(
        r#"{{"files":{{"a":{{"size":3,"offset":"0","integrity":{{"algorithm":"SHA256","hash":"{}","blockSize":4194304,"blocks":["x"]}}}},"b":{{"size":3,"offset":"0","integrity":{{"algorithm":"SHA256","hash":"{}","blockSize":4194304,"blocks":["x"]}}}}}}}}"#,
        digest.to_uppercase(),
        "0".repeat(64)
    );
    std::fs::write(&at, raw(json.as_bytes(), b"abc")).unwrap();
    let archive = Archive::open(&at, &options(true)).unwrap();
    assert_eq!(archive.read("a").unwrap(), b"abc");
    let error = archive.read("b").unwrap_err();
    assert!(AsarError::of(&error).unwrap().is_integrity());
}

#[test]
fn a_header_that_lies_about_where_a_file_is_is_refused_not_trusted() {
    let dir = Dir::new("lies");
    let at = dir.at("app.asar");
    let json = br#"{"files":{
        "max":{"size":1,"offset":"18446744073709551615"},
        "wrap":{"size":18446744073709551615,"offset":"1"},
        "past":{"size":100,"offset":"0"},
        "huge":{"size":18446744073709551615,"offset":"0"}}}"#;
    std::fs::write(&at, raw(json, b"ok")).unwrap();
    let archive = Archive::open(&at, &options(false)).unwrap();
    for name in ["max", "wrap", "past", "huge"] {
        let error = archive.read(name).unwrap_err();
        assert_eq!(
            message(&error),
            format!("Invalid package {}", at.display()),
            "{name}"
        );
    }
}

#[test]
fn a_header_nested_past_the_parsers_limit_is_an_invalid_package() {
    let dir = Dir::new("deep");
    let at = dir.at("app.asar");
    let depth = 200;
    let json = format!(
        "{}{}",
        r#"{"files":{"d":"#.repeat(depth),
        "{}".to_owned() + &"}}".repeat(depth)
    );
    std::fs::write(&at, raw(json.as_bytes(), b"")).unwrap();
    let error = Archive::open(&at, &options(false)).err().unwrap();
    assert_eq!(message(&error), format!("Invalid package {}", at.display()));
}

#[test]
fn names_that_are_paths_are_left_out_of_their_folder() {
    let dir = Dir::new("names");
    let at = dir.at("app.asar");
    let json = br#"{"files":{"ok":{"size":0,"offset":"0"},"a/b":{"size":0,"offset":"0"},
        "x\\..\\f":{"size":0,"offset":"0"},"..":{"size":0,"offset":"0"},".":{"size":0,"offset":"0"}}}"#;
    std::fs::write(&at, raw(json, b"")).unwrap();
    let archive = Archive::open(&at, &options(false)).unwrap();
    assert_eq!(archive.list("").unwrap(), [("ok".to_owned(), Kind::File)]);
}

#[cfg(windows)]
#[test]
fn a_link_written_with_backslashes_is_followed_on_windows() {
    let dir = Dir::new("backslash-link");
    let at = dir.at("app.asar");
    Pack::new()
        .file("lib/main.js", b"main")
        .link("latest", "lib\\main.js")
        .write(&at);
    let archive = Archive::open(&at, &options(false)).unwrap();
    assert_eq!(archive.read("latest").unwrap(), b"main");
}

#[test]
fn the_real_path_is_found_once_when_the_archive_is_opened() {
    let dir = Dir::new("real-path");
    let at = dir.at("app.asar");
    Pack::new().file("a", b"a").write(&at);
    let archive = Archive::open(&at, &options(false)).unwrap();
    assert!(archive.real_path().ends_with("app.asar"));
}

#[test]
fn materializing_a_node_addon_extracts_sibling_shared_libraries_in_same_folder() {
    let dir = Dir::new("sibling-libs");
    let at = dir.at("app.asar");
    Pack::new()
        .file("native/addon.node", b"NODE-BIN")
        .file("native/libvips-42.dll", b"DLL-BYTES")
        .file("native/libvips.so.42", b"SO42-BYTES")
        .file("native/libvips.dylib", b"DYLIB-BYTES")
        .link("native/libvips.so", "native/libvips.so.42")
        .file("native/readme.txt", b"IGNORED")
        .file("native/sub/nested.dll", b"NESTED-IGNORED")
        .file("native/helper.bin", b"PLAIN-FILE")
        .write(&at);

    let overlay = AsarOverlay::new(options(false));
    let addon_path = overlay
        .materialize(&at.join("native/addon.node"))
        .expect("inside asar")
        .expect("materialize .node");
    assert_eq!(std::fs::read(&addon_path).expect("read .node"), b"NODE-BIN");
    let folder = addon_path.parent().expect("extract parent dir");
    assert_eq!(
        std::fs::read(folder.join("libvips-42.dll")).expect("sibling dll"),
        b"DLL-BYTES"
    );
    assert_eq!(
        std::fs::read(folder.join("libvips.so.42")).expect("sibling versioned so"),
        b"SO42-BYTES"
    );
    assert_eq!(
        std::fs::read(folder.join("libvips.so")).expect("sibling symlinked so"),
        b"SO42-BYTES"
    );
    assert_eq!(
        std::fs::read(folder.join("libvips.dylib")).expect("sibling dylib"),
        b"DYLIB-BYTES"
    );
    assert!(!folder.join("readme.txt").exists());
    assert!(!folder.join("sub").exists());

    // Repeated materialization hits the extraction cache and returns the exact same path.
    let cached = overlay
        .materialize(&at.join("native/addon.node"))
        .expect("inside asar")
        .expect("cached .node");
    assert_eq!(cached, addon_path);

    // Non-.node files do NOT extract sibling shared libraries.
    let plain_path = overlay
        .materialize(&at.join("native/helper.bin"))
        .expect("inside asar")
        .expect("materialize plain file");
    let plain_folder = plain_path.parent().expect("plain parent dir");
    assert!(!plain_folder.join("libvips-42.dll").exists());
    assert!(!plain_folder.join("libvips.so.42").exists());
}
