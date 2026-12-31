//! The launcher's rules, each with a test.

use super::*;

fn args(list: &[&str]) -> Vec<OsString> {
    list.iter().map(OsString::from).collect()
}

fn start(list: &[&str], exe: &Path) -> Start {
    match parse(args(list), exe, &Env::default()).expect("a launch") {
        Launch::Start(start) => *start,
        other => panic!("not an app: {other:?}"),
    }
}

/// A scratch folder named for the test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("verve-launcher-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch folder");
    dir
}

fn exe_in(dir: &Path) -> PathBuf {
    dir.join("bin").join("electron.exe")
}

/// Where the program of [`exe_in`] looks for its packaged app: `Contents/Resources` beside
/// `Contents/MacOS` in a bundle.
fn resources_in(dir: &Path) -> PathBuf {
    dir.join(if cfg!(target_os = "macos") {
        "Resources"
    } else {
        "bin/resources"
    })
}

/// Electron 39.8.10: `IsEnvSet` reads any value but the empty one as set, so
/// `ELECTRON_RUN_AS_NODE=0` runs as Node.
#[test]
fn run_as_node_takes_every_argument_unless_it_is_empty() {
    let on = Env::default().with("ELECTRON_RUN_AS_NODE", "1");
    let launch = parse(args(&["-e", "1"]), Path::new("e.exe"), &on);
    assert_eq!(
        launch,
        Ok(Launch::RunAsNode {
            args: args(&["-e", "1"])
        })
    );
    let zero = Env::default().with("ELECTRON_RUN_AS_NODE", "0");
    let launch = parse(args(&["-e", "1"]), Path::new("e.exe"), &zero);
    assert!(matches!(launch, Ok(Launch::RunAsNode { .. })));
    let empty = Env::default().with("ELECTRON_RUN_AS_NODE", "");
    let launch = parse(args(&["--version"]), Path::new("e.exe"), &empty);
    assert_eq!(launch, Ok(Launch::Version));
}

/// Electron 39.8.10 (observed from a console): the main process's output reaches the terminal
/// unless `ELECTRON_NO_ATTACH_CONSOLE` is set to something, and Node mode always attaches.
#[test]
fn the_console_is_attached_unless_electron_is_told_not_to() {
    let none = Env::default();
    assert!(attaches_console(&none));
    assert!(!attaches_console(
        &none.clone().with("ELECTRON_NO_ATTACH_CONSOLE", "1")
    ));
    assert!(!attaches_console(
        &none.clone().with("ELECTRON_NO_ATTACH_CONSOLE", "0")
    ));
    assert!(attaches_console(
        &none.clone().with("ELECTRON_NO_ATTACH_CONSOLE", "")
    ));
    let node = none
        .with("ELECTRON_NO_ATTACH_CONSOLE", "1")
        .with("ELECTRON_RUN_AS_NODE", "1");
    assert!(attaches_console(&node));
}

/// Electron 39.8.10 shows `dialog.showErrorBox('Error launching app', message)`.
#[test]
fn a_launch_error_is_the_box_electron_shows() {
    let (title, text) = launch_error_box("Unable to find Electron app at x\n\nbecause");
    assert_eq!(title, "Error");
    assert_eq!(
        text,
        "Error launching app\n\nUnable to find Electron app at x\n\nbecause"
    );
}

#[test]
fn the_flags_of_the_default_app_are_answered() {
    for (flag, want) in [
        ("-v", Launch::Version),
        ("--version", Launch::Version),
        ("-a", Launch::Abi),
        ("--abi", Launch::Abi),
        ("-h", Launch::Help),
        ("--help", Launch::Help),
        ("-i", Launch::Interactive),
        ("--interactive", Launch::Interactive),
    ] {
        let launch = parse(args(&[flag]), Path::new("e.exe"), &Env::default());
        assert_eq!(launch, Ok(want), "{flag}");
    }
}

#[test]
fn no_arguments_is_the_default_app() {
    let start = start(&[], Path::new("nowhere/electron.exe"));
    assert_eq!(start.target, Target::DefaultApp);
    assert!(start.argv.is_empty() && start.switches.is_empty());
}

#[test]
fn a_folder_runs_the_main_of_its_package_json() {
    let dir = scratch("folder");
    std::fs::write(
        dir.join("package.json"),
        r#"{"name":"a","main":"lib/start"}"#,
    )
    .unwrap();
    std::fs::create_dir(dir.join("lib")).unwrap();
    std::fs::write(dir.join("lib/start.js"), "").unwrap();
    let given = dir.to_string_lossy().into_owned();
    let start = start(&[&given, "one"], Path::new("e.exe"));
    assert_eq!(
        start.target,
        Target::App {
            app_path: dir.clone(),
            entry: dir.join("lib/start.js")
        }
    );
    assert_eq!(start.argv, [given, "one".to_owned()]);
}

#[test]
fn a_folder_without_main_runs_its_index() {
    let dir = scratch("index");
    std::fs::write(dir.join("package.json"), "{}").unwrap();
    let given = dir.to_string_lossy().into_owned();
    let Target::App { entry, .. } = start(&[&given], Path::new("e.exe")).target else {
        panic!("an app");
    };
    assert_eq!(entry, dir.join("index.js"));
}

/// Electron 39.8.10: a folder with an `index.js` and no `package.json` runs, named "Electron";
/// a folder with neither is no app.
#[test]
fn a_folder_with_only_an_index_runs_and_one_with_nothing_is_no_app() {
    let dir = scratch("only-index");
    std::fs::write(dir.join("index.js"), "").unwrap();
    let given = dir.to_string_lossy().into_owned();
    let started = start(&[&given], Path::new("e.exe"));
    assert_eq!(
        started.target,
        Target::App {
            app_path: dir.clone(),
            entry: dir.join("index.js")
        }
    );
    assert_eq!(started.manifest, Manifest::default());
    let bare = scratch("bare");
    let given = bare.to_string_lossy().into_owned();
    let error = parse(args(&[&given]), Path::new("e.exe"), &Env::default()).unwrap_err();
    assert!(
        error.starts_with("Unable to find Electron app at "),
        "{error}"
    );
}

/// Electron 39.8.10: an app given as a script is "Electron" whatever package.json is beside it.
#[test]
fn a_script_does_not_take_its_name_from_the_package_json_beside_it() {
    let dir = scratch("beside");
    std::fs::write(dir.join("package.json"), r#"{"name":"beside"}"#).unwrap();
    std::fs::write(dir.join("m.js"), "").unwrap();
    let given = dir.join("m.js").to_string_lossy().into_owned();
    assert_eq!(
        start(&[&given], Path::new("e.exe")).manifest,
        Manifest::default()
    );
    let folder = dir.to_string_lossy().into_owned();
    let named = start(&[&folder], Path::new("e.exe")).manifest;
    assert_eq!(named.name.as_deref(), Some("beside"));
}

#[test]
fn a_script_is_the_entry_and_its_folder_is_the_app() {
    let dir = scratch("script");
    let script = dir.join("main.mjs");
    std::fs::write(&script, "").unwrap();
    let given = script.to_string_lossy().into_owned();
    let start = start(&[&given], Path::new("e.exe"));
    assert_eq!(
        start.target,
        Target::App {
            app_path: dir,
            entry: script
        }
    );
}

#[test]
fn a_missing_path_is_no_app() {
    let error = parse(
        args(&["no-such-app-anywhere"]),
        Path::new("e.exe"),
        &Env::default(),
    );
    assert!(
        error
            .unwrap_err()
            .starts_with("Unable to find Electron app at ")
    );
}

/// Electron 39.8.10: `electron app.asar` runs the archive as a folder, with `main` from the
/// `package.json` inside it, and `app.getAppPath()` is the archive.
#[test]
fn an_asar_runs_as_a_folder_with_the_main_of_its_package_json() {
    let dir = scratch("asar-app");
    let asar = dir.join("app.asar");
    let files = [
        (
            "package.json",
            r#"{"name":"packed","version":"2.0.0","main":"lib/start.js"}"#,
        ),
        ("lib/start.js", "1"),
    ];
    pack_asar(&asar, &files);
    let launch = start(&[asar.to_str().expect("a path")], &exe_in(&dir));
    let Target::App { app_path, entry } = &launch.target else {
        panic!("not an app: {:?}", launch.target);
    };
    assert_eq!(app_path, &asar);
    assert_eq!(entry, &asar.join("lib").join("start.js"));
    assert_eq!(launch.manifest.name.as_deref(), Some("packed"));
    assert_eq!(launch.manifest.version.as_deref(), Some("2.0.0"));
}

/// Electron 39.8.10: `electron app.asar\sub` runs the folder inside the archive.
#[test]
fn a_folder_inside_an_asar_runs_with_its_own_package_json() {
    let dir = scratch("asar-inside");
    let asar = dir.join("app.asar");
    let files = [
        ("package.json", r#"{"main":"top.js"}"#),
        ("top.js", "1"),
        ("sub/package.json", r#"{"main":"x"}"#),
        ("sub/x.js", "1"),
    ];
    pack_asar(&asar, &files);
    let inside = asar.join("sub");
    let launch = start(&[inside.to_str().expect("a path")], &exe_in(&dir));
    let Target::App { app_path, entry } = &launch.target else {
        panic!("not an app: {:?}", launch.target);
    };
    assert_eq!(app_path, &inside);
    assert_eq!(entry, &inside.join("x.js"));
}

/// Electron 39.8.10: an archive with no `package.json`, or none with a `main`, runs its
/// `index.js`.
#[test]
fn an_asar_without_a_main_runs_its_index() {
    let dir = scratch("asar-index");
    let (bare, nameless) = (dir.join("bare.asar"), dir.join("nameless.asar"));
    pack_asar(&bare, &[("index.js", "1")]);
    pack_asar(
        &nameless,
        &[("package.json", r#"{"name":"n"}"#), ("index.js", "1")],
    );
    for asar in [bare, nameless] {
        let launch = start(&[asar.to_str().expect("a path")], &exe_in(&dir));
        let Target::App { entry, .. } = &launch.target else {
            panic!("not an app: {:?}", launch.target);
        };
        assert_eq!(entry, &asar.join("index.js"));
    }
}

/// Electron's default app: `Unable to parse <package.json>` and an exit with 1, for a folder
/// and an archive alike.
#[test]
fn a_package_json_that_does_not_parse_is_refused() {
    let dir = scratch("bad-package-json");
    let asar = dir.join("bad.asar");
    pack_asar(&asar, &[("package.json", "{bad"), ("index.js", "1")]);
    let folder = dir.join("folder");
    std::fs::create_dir_all(&folder).expect("a folder");
    std::fs::write(folder.join("package.json"), "{bad").expect("a file");
    std::fs::write(folder.join("index.js"), "1").expect("a file");
    for given in [asar, folder] {
        let error = parse(
            args(&[given.to_str().expect("a path")]),
            &exe_in(&dir),
            &Env::default(),
        )
        .expect_err("a refusal");
        let package_json = given.join("package.json");
        assert!(
            error.starts_with(&format!("Unable to parse {}", package_json.display())),
            "{error}"
        );
    }
}

/// The welcome page is a `data:` URL, which has no newline and gives `%` and `#` a meaning.
#[test]
fn the_welcome_page_carries_its_drop_script_in_a_data_url() {
    let url = welcome_page_url();
    let page = url
        .strip_prefix("data:text/html;charset=utf-8,")
        .expect("a data URL");
    assert!(!page.contains(['%', '#', '\n']), "{page}");
    assert!(page.contains("webUtils.getPathForFile(file)"));
    // A page cannot start programs: it asks the main process, over IPC.
    assert!(
        page.contains("ipcRenderer.invoke('verve:start-app'"),
        "{page}"
    );
    assert!(
        !page.contains("child_process") && !page.contains("spawn("),
        "{page}"
    );
}

/// The main process's half starts the app, with a file for its standard error and not a pipe,
/// and takes only an absolute path.
#[test]
fn the_main_process_starts_the_dropped_app_with_a_file_for_its_standard_error() {
    let (path, script) = welcome_main_script();
    assert!(path.ends_with("verve-welcome.cjs"));
    assert!(script.contains("ipcMain.handle('verve:start-app'"));
    assert!(script.contains("spawn(process.execPath, [target]"));
    assert!(script.contains("VERVE_STDERR_FILE: log"));
    assert!(script.contains("path.isAbsolute(dropped)"));
    assert!(!script.contains("'pipe'"));
}

#[test]
fn a_missing_asar_is_no_app() {
    let dir = scratch("missing-asar");
    let given = dir.join("missing.asar");
    let error = parse(
        args(&[given.to_str().expect("a path")]),
        &exe_in(&dir),
        &Env::default(),
    )
    .expect_err("a refusal");
    assert!(
        error.starts_with("Unable to find Electron app at "),
        "{error}"
    );
}

/// A file called `.asar` that is no archive is a file, as it is to Electron's `fs`: it is the
/// script.
#[test]
fn a_file_called_asar_that_is_no_archive_is_a_script() {
    let dir = scratch("fake-asar");
    let fake = dir.join("fake.asar");
    std::fs::write(&fake, "console.log(1)").expect("a file");
    let launch = start(&[fake.to_str().expect("a path")], &exe_in(&dir));
    assert!(matches!(&launch.target, Target::App { entry, .. } if entry == &fake));
}

#[test]
fn urls_and_html_files_open_in_the_default_app() {
    for given in [
        "https://example.com/",
        "HTTP://a",
        "file:///x/y.html",
        "page.html",
        "p.HTM",
    ] {
        let start = start(&[given], Path::new("e.exe"));
        assert_eq!(start.target, Target::OpenUrl(given.to_owned()), "{given}");
    }
}

#[test]
fn switches_are_kept_and_not_taken_for_the_app() {
    let dir = scratch("switches");
    let script = dir.join("m.js");
    std::fs::write(&script, "").unwrap();
    let given = script.to_string_lossy().into_owned();
    let start = start(
        &[
            "--inspect=9229",
            "--no-sandbox",
            "-r",
            "./pre.js",
            &given,
            "--lang=de",
            "x",
            "--",
            "--y",
        ],
        Path::new("e.exe"),
    );
    assert!(matches!(start.target, Target::App { .. }));
    assert_eq!(start.requires, ["./pre.js"]);
    let switches: Vec<_> = start
        .switches
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        switches,
        [("inspect", "9229"), ("no-sandbox", ""), ("lang", "de")]
    );
    assert_eq!(start.argv.last().map(String::as_str), Some("--y"));
    assert_eq!(start.argv.len(), 9);
}

#[test]
fn each_unsupported_debugging_switch_is_told_once() {
    let switch = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    let given = [
        switch("inspect", "9229"),
        switch("no-sandbox", ""),
        switch("js-flags", "--max-old-space-size=100"),
        switch("inspect", "9230"),
        switch("enable-logging", ""),
    ];
    assert_eq!(
        unsupported_switch_warnings(&given, &Fuses::from_wire(b"")),
        [
            "Verve: --inspect is not supported; see VERVE_ELECTRON_LOG and webContents.openDevTools()",
            "Verve: --js-flags is not supported; see VERVE_ELECTRON_LOG and webContents.openDevTools()",
        ]
    );
    let logging = [switch("enable-logging", "")];
    assert!(unsupported_switch_warnings(&logging, &Fuses::from_wire(b"")).is_empty());
}

/// Electron 39.8.10 with the fuse off: `--inspect=0` is ignored, with no error and no listener.
#[test]
fn the_inspector_switches_are_not_told_when_their_fuse_is_off() {
    let switch = |name: &str| (name.to_owned(), String::new());
    let given = [switch("inspect"), switch("inspect-brk"), switch("js-flags")];
    let off = Fuses::from_wire(b"10100001");
    assert_eq!(
        unsupported_switch_warnings(&given, &off),
        [
            "Verve: --js-flags is not supported; see VERVE_ELECTRON_LOG and webContents.openDevTools()"
        ]
    );
}

/// Electron 39.8.10 with `RunAsNode` off: `ELECTRON_RUN_AS_NODE=1` starts the app as usual.
#[test]
fn run_as_node_is_ignored_when_its_fuse_is_off() {
    let env = Env::default().with("ELECTRON_RUN_AS_NODE", "1");
    let off = Fuses::from_wire(b"00110001");
    let launch = parse(args(&["-v"]), Path::new("e.exe"), &env.clone().under(&off));
    assert_eq!(launch, Ok(Launch::Version));
    let on = Fuses::from_wire(b"10110001");
    let launch = parse(args(&["-v"]), Path::new("e.exe"), &env.under(&on));
    assert!(matches!(launch, Ok(Launch::RunAsNode { .. })));
}

/// Electron 39.8.10 with the fuse off: `NODE_OPTIONS` and `NODE_EXTRA_CA_CERTS` are gone from
/// `process.env`.
#[test]
fn node_options_leave_the_environment_when_their_fuse_is_off() {
    let env = Env::default()
        .with("NODE_OPTIONS", "--require x")
        .with("NODE_EXTRA_CA_CERTS", "x.pem")
        .with("PATH", "p");
    let left = env.clone().under(&Fuses::from_wire(b"10010001"));
    assert_eq!(left.get("NODE_OPTIONS"), None);
    assert_eq!(left.get("NODE_EXTRA_CA_CERTS"), None);
    assert_eq!(left.get("PATH"), Some("p"));
    let kept = env.under(&Fuses::from_wire(b"10110001"));
    assert_eq!(kept.get("NODE_OPTIONS"), Some("--require x"));
}

/// Electron 39.8.10 with `OnlyLoadAppFromAsar` on and no `app.asar`: it exits, with `electron.exe`
/// alone and with a path alike.
#[test]
fn only_load_app_from_asar_wants_an_archive_beside_the_executable() {
    let dir = scratch("only-asar");
    let on = Fuses::from_wire(b"10110101");
    let off = Fuses::from_wire(b"10110001");
    let asar = dir.join("app.asar");
    std::fs::write(&asar, b"x").expect("an archive");
    let packed = Target::Packaged { app_path: asar };
    let folder = Target::Packaged {
        app_path: dir.clone(),
    };
    assert!(only_asar(&packed, &on).is_ok());
    assert!(only_asar(&folder, &on).is_err());
    assert!(only_asar(&Target::DefaultApp, &on).is_err());
    let app = Target::App {
        app_path: dir.clone(),
        entry: dir.join("main.js"),
    };
    assert!(only_asar(&app, &on).is_err());
    assert!(only_asar(&folder, &off).is_ok());
    assert!(only_asar(&Target::DefaultApp, &off).is_ok());
}

/// An archive of `files` (a `/`-separated name and its text) at `path`: the 8-byte size pickle,
/// the header's own pickle, then the files. No digests, which the launcher does not check.
fn pack_asar(path: &Path, files: &[(&str, &str)]) {
    let mut root = serde_json::json!({ "files": {} });
    let mut body: Vec<u8> = Vec::new();
    for (name, text) in files {
        let mut folder = &mut root;
        let parts: Vec<&str> = name.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            folder = &mut folder["files"][*part];
            if folder.get("files").is_none() {
                folder["files"] = serde_json::json!({});
            }
        }
        // What `@electron/asar` writes for each file: the digest of the whole file and of its blocks.
        let digest = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(text.as_bytes())
        );
        let record = serde_json::json!({
            "size": text.len(),
            "offset": body.len().to_string(),
            "integrity": {
                "algorithm": "SHA256",
                "hash": digest,
                "blockSize": 4_194_304,
                "blocks": [digest],
            },
        });
        folder["files"][parts[parts.len() - 1]] = record;
        body.extend(text.as_bytes());
    }
    let json = root.to_string();
    let padded = json.len().div_ceil(4) * 4;
    let mut bytes = Vec::new();
    bytes.extend(4_u32.to_le_bytes());
    bytes.extend(((8 + padded) as u32).to_le_bytes());
    bytes.extend(((4 + padded) as u32).to_le_bytes());
    bytes.extend((json.len() as u32).to_le_bytes());
    bytes.extend(json.as_bytes());
    bytes.resize(16 + padded, 0);
    bytes.extend(body);
    std::fs::write(path, bytes).expect("an archive");
}

/// Tests of a packaged app laid out as the platform lays it out, with the records of the
/// integrity fuse: Windows and macOS, where Electron has them.
#[cfg(any(windows, target_os = "macos"))]
mod packaged {
    use super::*;

    /// The relative path the record of `asar` would have, as a packager writes it.
    fn record_for(file: &str, asar: &Path) -> integrity::Record {
        let hash = verve_asar::Archive::open(asar, &AsarOptions::default())
            .expect("an archive")
            .header_hash()
            .to_owned();
        integrity::Record::new(file, "SHA256", &hash)
    }

    /// A packaged app `resources/app.asar`, and the start that runs it, with the executable.
    fn packaged_start(name: &str) -> (Start, PathBuf, PathBuf) {
        let (exe, resources) = integrity::test_layout(name);
        let asar = resources.join("app.asar");
        std::fs::create_dir_all(&resources).expect("a folder");
        pack_asar(
            &asar,
            &[("package.json", r#"{"main":"m.js"}"#), ("m.js", "")],
        );
        let mut start = Start::development(resources.clone());
        start.resources_path = resources;
        start.target = Target::Packaged {
            app_path: asar.clone(),
        };
        (start, exe, asar)
    }

    /// The integrity fuse alone, and `OnlyLoadAppFromAsar` alone, and both.
    const INTEGRITY: &[u8] = b"10111001";
    const ONLY_ASAR: &[u8] = b"10110101";
    const BOTH: &[u8] = b"10111101";

    /// Electron 39.8.10 with the fuse on and no `ELECTRONASAR` resource: `FindResource failed`, a
    /// fatal error.
    #[test]
    fn an_executable_without_an_integrity_record_is_refused_under_the_integrity_fuse() {
        let (start, exe, _) = packaged_start("no-record");
        let none = integrity::header_check_with(&exe, || Err("FindResource failed.".to_owned()));
        let Err(error) = boot_checked(start, &Fuses::from_wire(BOTH), Some(none)) else {
            panic!("an app without a record was booted");
        };
        assert_eq!(error, "FATAL: FindResource failed.");
    }

    /// The switch that used to turn the check off is gone: with it on the command line, an
    /// archive whose header does not match its record is still refused.
    #[test]
    fn a_tampered_archive_is_refused_with_or_without_the_old_skip_switch() {
        for given in [false, true] {
            let (mut start, exe, _) = packaged_start(&format!("tampered-{given}"));
            if given {
                let switch = ("verve-skip-asar-integrity".to_owned(), String::new());
                start.switches.push(switch);
            }
            let record = integrity::Record::new("resources\\app.asar", "SHA256", &"0".repeat(64));
            let check = integrity::header_check_with(&exe, move || Ok(vec![record.clone()]));
            let Err(error) = boot_checked(start, &Fuses::from_wire(BOTH), Some(check)) else {
                panic!("a tampered archive was booted");
            };
            assert!(
                error.starts_with("FATAL: Integrity check failed for asar archive ("),
                "{error}"
            );
        }
    }

    /// The archive that is opened to be checked is the one the overlay then reads: the overlay
    /// holds one open, and a record that matches it lets it through.
    #[test]
    fn an_archive_with_its_record_opens_in_the_overlay_that_reads_it() {
        let (start, exe, asar) = packaged_start("matching");
        let record = record_for("resources\\app.asar", &asar);
        let overlay = AsarOverlay::new(AsarOptions {
            header_check: Some(integrity::header_check_with(&exe, move || {
                Ok(vec![record.clone()])
            })),
            ..AsarOptions::default()
        });
        let fuses = Fuses::from_wire(BOTH);
        assert_eq!(open_app_archive(&overlay, &start.target, &fuses), Ok(()));
        let text = overlay
            .read(&asar.join("package.json"))
            .expect("in the archive");
        assert_eq!(text.expect("read").as_ref(), br#"{"main":"m.js"}"#);
    }

    /// Electron 39.2.0 `init.ts` skips an `app.asar` that is no archive. Under the integrity
    /// fuse a folder there is refused, and so is it with a header check that asks nothing of
    /// it under `OnlyLoadAppFromAsar` alone.
    #[test]
    fn an_app_asar_that_is_a_folder_is_not_read_from_the_disk() {
        let (start, exe, asar) = packaged_start("folder-asar");
        std::fs::remove_file(&asar).expect("the archive goes");
        std::fs::create_dir_all(&asar).expect("a folder in its place");
        std::fs::write(asar.join("package.json"), r#"{"main":"m.js"}"#).expect("a file");
        let record = integrity::Record::new("resources\\app.asar", "SHA256", &"0".repeat(64));
        let check = integrity::header_check_with(&exe, move || Ok(vec![record.clone()]));
        let Err(error) = boot_checked(start, &Fuses::from_wire(INTEGRITY), Some(check)) else {
            panic!("a folder named app.asar was booted");
        };
        assert_eq!(error, "Unable to find a valid app");
        // Without a check the overlay still says it is no archive, and that is no app.
        let overlay = AsarOverlay::new(AsarOptions::default());
        let target = Target::Packaged { app_path: asar };
        let only = Fuses::from_wire(ONLY_ASAR);
        assert_eq!(
            open_app_archive(&overlay, &target, &only),
            Err("Unable to find a valid app".to_owned())
        );
        // With no fuse on, Electron's own default app takes it as a folder; so does Verve.
        let off = Fuses::from_wire(b"10110001");
        assert_eq!(open_app_archive(&overlay, &target, &off), Ok(()));
    }

    /// An `app.asar` that is there but cannot be opened (held with no sharing) is not read
    /// from the disk either, which is how an attacker would make the open fail.
    #[test]
    #[cfg(windows)]
    fn an_app_asar_nobody_can_open_is_refused_not_booted_from_the_disk() {
        crate::test_util::bounded(20, || {
            use std::os::windows::fs::OpenOptionsExt;
            let (start, exe, asar) = packaged_start("locked-asar");
            // The record is taken before the file is held: nobody else can open it after.
            let record = record_for("resources\\app.asar", &asar);
            let _held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&asar)
                .expect("held");
            let overlay = AsarOverlay::new(AsarOptions {
                header_check: Some(integrity::header_check_with(&exe, move || {
                    Ok(vec![record.clone()])
                })),
                ..AsarOptions::default()
            });
            let both = Fuses::from_wire(BOTH);
            let error = open_app_archive(&overlay, &start.target, &both).unwrap_err();
            assert_eq!(error, "Unable to find a valid app");
            let only = Fuses::from_wire(ONLY_ASAR);
            let plain = AsarOverlay::new(AsarOptions::default());
            assert_eq!(
                open_app_archive(&plain, &start.target, &only),
                Err("Unable to find a valid app".to_owned())
            );
        });
    }
}

/// An app folder has no header to hash.
#[test]
fn an_app_folder_is_not_opened_as_an_archive() {
    let dir = scratch("app-folder");
    let overlay = AsarOverlay::new(AsarOptions::default());
    let target = Target::Packaged { app_path: dir };
    let both = Fuses::from_wire(b"10111101");
    assert_eq!(open_app_archive(&overlay, &target, &both), Ok(()));
}

/// The resources of a macOS bundle are `Contents/Resources`, with no `MacOS/..` in them.
#[test]
#[cfg(target_os = "macos")]
fn macos_resources_have_no_parent_step_in_them() {
    let exe = Path::new("/a/X.app/Contents/MacOS/electron");
    assert_eq!(packaged_in(exe).0, Path::new("/a/X.app/Contents/Resources"));
}

#[test]
fn booting_under_only_load_app_from_asar_refuses_an_app_that_is_a_folder() {
    let dir = scratch("boot-only-asar");
    let start = Start::development(dir);
    let on = Fuses::from_wire(b"10110101");
    let Err(error) = boot_with(start, &on) else {
        panic!("a folder app was booted under OnlyLoadAppFromAsar");
    };
    assert!(error.contains("OnlyLoadAppFromAsar"), "{error}");
}

/// Electron 39.8.10: `electron -- --version` prints the version and `electron -- app.js` runs
/// the app: `--` and a lone `-` are skipped, not obeyed.
#[test]
fn a_double_dash_and_a_lone_dash_are_skipped() {
    let version = parse(
        args(&["--", "--version"]),
        Path::new("e.exe"),
        &Env::default(),
    );
    assert_eq!(version, Ok(Launch::Version));
    let dir = scratch("dashes");
    std::fs::write(dir.join("m.js"), "").unwrap();
    let given = dir.join("m.js").to_string_lossy().into_owned();
    let started = start(&["-", "--", &given], Path::new("e.exe"));
    assert!(matches!(started.target, Target::App { .. }));
}

/// Electron 39.8.10: `-r` with no module starts the default app.
#[test]
fn a_require_flag_without_a_module_is_ignored() {
    let started = start(&["-r"], Path::new("e.exe"));
    assert_eq!(started.target, Target::DefaultApp);
    assert!(started.requires.is_empty());
}

#[test]
fn an_app_beside_the_executable_takes_every_argument() {
    let dir = scratch("packaged");
    let exe = exe_in(&dir);
    std::fs::create_dir_all(resources_in(&dir).join("app")).unwrap();
    let start = start(&["--version", "file.txt", "--lang=fr"], &exe);
    assert_eq!(
        start.target,
        Target::Packaged {
            app_path: resources_in(&dir).join("app")
        }
    );
    assert_eq!(start.argv, ["--version", "file.txt", "--lang=fr"]);
    assert_eq!(
        start.switches,
        [
            ("version".to_owned(), String::new()),
            ("lang".to_owned(), "fr".to_owned())
        ]
    );
    assert_eq!(start.resources_path, resources_in(&dir));
}

#[test]
fn app_asar_is_found_before_an_app_folder() {
    let dir = scratch("asar");
    let exe = exe_in(&dir);
    std::fs::create_dir_all(resources_in(&dir).join("app")).unwrap();
    std::fs::write(resources_in(&dir).join("app.asar"), "").unwrap();
    let Target::Packaged { app_path } = start(&[], &exe).target else {
        panic!("packaged");
    };
    assert_eq!(app_path, resources_in(&dir).join("app.asar"));
}

#[test]
fn a_manifest_reads_the_fields_the_app_answers_from() {
    let manifest = Manifest::parse(
        r#"{"name":"n","productName":"P N","version":"1.2.3","main":"m.js","x":1}"#,
    );
    assert_eq!(
        manifest,
        Ok(Manifest {
            name: Some("n".into()),
            product_name: Some("P N".into()),
            version: Some("1.2.3".into()),
            main: Some("m.js".into()),
        })
    );
    assert!(Manifest::parse("{").is_err());
}

#[test]
fn the_abi_the_launcher_prints_is_the_one_process_reports() {
    assert_eq!(verve::MODULES_VERSION, "140");
    assert!(USAGE.starts_with(&format!("Electron v{}", verve::ELECTRON_VERSION)));
}

/// The file a welcome page made for the process it started, and nothing else.
#[test]
fn only_a_file_the_welcome_page_named_after_itself_takes_standard_error() {
    let temp = scratch("page-stderr");
    let named = |name: &str| {
        let path = temp.join(name);
        std::fs::write(&path, "").expect("a file");
        path
    };
    let ok = named("verve-start-4242-1700000000000.log");
    assert!(is_page_stderr_file(&ok, &temp, Some(4242)));
    // Another parent, no parent, another name, another folder, not digits.
    assert!(!is_page_stderr_file(&ok, &temp, Some(4243)));
    assert!(!is_page_stderr_file(&ok, &temp, None));
    let other = named("stderr.log");
    assert!(!is_page_stderr_file(&other, &temp, Some(4242)));
    let letters = named("verve-start-42x-1.log");
    assert!(!is_page_stderr_file(&letters, &temp, Some(42)));
    let elsewhere = scratch("page-stderr-elsewhere");
    assert!(!is_page_stderr_file(
        &elsewhere.join("verve-start-4242-1.log"),
        &temp,
        Some(4242)
    ));
    assert!(parent_pid().is_some());
}
