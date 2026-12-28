//! erve::npm lockfile, cache, re-run, and pack integration tests.

use super::*;

// ---------------------------------------------------------------------------------------------
// Lockfile, cache and re-runs.

fn three_package_registry() -> Registry {
    let registry = Registry::start();
    registry.publish("top", "1.0.0", json!({ "dependencies": { "mid": "^1" } }));
    registry.publish(
        "mid",
        "1.0.0",
        json!({ "dependencies": { "@s/leaf": "^1" } }),
    );
    registry.publish("@s/leaf", "1.0.0", json!({}));
    registry
}

#[test]
fn a_lockfile_installs_exactly_without_metadata_and_offline_from_the_cache() {
    let cache = TempDir::new("cache");
    let registry = three_package_registry();
    let dir = project(json!({ "dependencies": { "top": "^1" } }));
    let mut options = registry.options();
    options.cache_dir = Some(cache.path().to_owned());
    let first = install(dir.path(), &options).unwrap();
    assert!(!first.from_lockfile);
    assert_eq!(
        first.lockfile.as_deref(),
        Some(dir.path().join("package-lock.json").as_path())
    );

    // A newer version published since does not move a locked install.
    registry.publish(
        "mid",
        "1.5.0",
        json!({ "dependencies": { "@s/leaf": "^1" } }),
    );
    std::fs::remove_dir_all(dir.path().join("node_modules")).unwrap();
    registry.clear_log();
    let mut no_cache = registry.options();
    no_cache.cache_dir = None;
    let report = install(dir.path(), &no_cache).unwrap();
    assert!(report.from_lockfile);
    assert_eq!(
        report.lockfile, None,
        "an unchanged lockfile is not rewritten"
    );
    assert_eq!(
        version_at(dir.path(), "node_modules/mid").as_deref(),
        Some("1.0.0")
    );
    let requests = registry.requests();
    assert!(
        requests.iter().all(|p| p.ends_with(".tgz")),
        "only tarballs: {requests:?}"
    );

    // With the registry gone, offline, everything comes from the lockfile and the cache.
    drop(registry);
    std::fs::remove_dir_all(dir.path().join("node_modules")).unwrap();
    let mut offline = options.clone();
    offline.offline = true;
    let report = install(dir.path(), &offline).unwrap();
    assert!(report.from_lockfile);
    assert_eq!(report.installed.len(), 3);
    assert_eq!(report.downloaded_bytes, 0);
    assert_eq!(
        layout(dir.path()),
        [
            "node_modules/@s/leaf",
            "node_modules/mid",
            "node_modules/top"
        ]
    );

    // Offline with an empty cache says what is missing.
    std::fs::remove_dir_all(dir.path().join("node_modules")).unwrap();
    let empty = TempDir::new("empty-cache");
    offline.cache_dir = Some(empty.path().to_owned());
    let error = install(dir.path(), &offline).unwrap_err();
    assert!(matches!(error, InstallError::Offline { .. }), "{error:?}");
    assert!(error.to_string().contains("not in the cache"), "{error}");
}

#[test]
fn a_lockfile_that_no_longer_matches_is_resolved_again_keeping_its_versions() {
    let registry = three_package_registry();
    registry.publish("extra", "1.0.0", json!({}));
    let dir = project(json!({ "dependencies": { "top": "^1" } }));
    install(dir.path(), &registry.options()).unwrap();
    registry.publish(
        "mid",
        "1.5.0",
        json!({ "dependencies": { "@s/leaf": "^1" } }),
    );
    write_manifest(
        dir.path(),
        &json!({ "dependencies": { "top": "^1", "extra": "^1" } }),
    );
    let report = install(dir.path(), &registry.options()).unwrap();
    assert!(!report.from_lockfile);
    assert_eq!(
        version_at(dir.path(), "node_modules/mid").as_deref(),
        Some("1.0.0"),
        "the locked version is kept"
    );
    assert_eq!(
        version_at(dir.path(), "node_modules/extra").as_deref(),
        Some("1.0.0")
    );
    let installed: Vec<&str> = report
        .installed
        .iter()
        .map(|p| p.location.as_str())
        .collect();
    assert_eq!(installed, ["node_modules/extra"], "the rest stays in place");
    assert_eq!(
        lockfile(dir.path())["packages"][""]["dependencies"]["extra"],
        "^1"
    );
}

#[test]
fn a_second_run_changes_nothing_and_a_removed_dependency_is_pruned() {
    let registry = three_package_registry();
    registry.publish("other", "1.0.0", json!({}));
    let dir = project(json!({ "dependencies": { "top": "^1", "other": "^1" } }));
    let first = install(dir.path(), &registry.options()).unwrap();
    assert_eq!(first.installed.len(), 4);
    let lock_before = std::fs::read_to_string(dir.path().join("package-lock.json")).unwrap();

    registry.clear_log();
    let second = install(dir.path(), &registry.options()).unwrap();
    assert!(second.installed.is_empty(), "{:?}", second.installed);
    assert_eq!(second.unchanged.len(), 4);
    assert!(registry.requests().is_empty(), "{:?}", registry.requests());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("package-lock.json")).unwrap(),
        lock_before
    );

    // A package deleted by hand is put back; the others are left alone.
    std::fs::remove_dir_all(dir.path().join("node_modules/mid")).unwrap();
    let third = install(dir.path(), &registry.options()).unwrap();
    let put_back: Vec<&str> = third
        .installed
        .iter()
        .map(|p| p.location.as_str())
        .collect();
    assert_eq!(put_back, ["node_modules/mid"]);

    write_manifest(dir.path(), &json!({ "dependencies": { "top": "^1" } }));
    let fourth = install(dir.path(), &registry.options()).unwrap();
    assert_eq!(fourth.removed, ["node_modules/other"]);
    assert!(!dir.path().join("node_modules/other").exists());
    assert!(
        lockfile(dir.path())["packages"]
            .get("node_modules/other")
            .is_none()
    );
}

// ---------------------------------------------------------------------------------------------
// Errors, retries, tokens.

#[test]
fn errors_name_the_package_and_the_reason() {
    let registry = Registry::start();
    registry.publish("dep", "1.0.0", json!({ "dependencies": { "ghost": "^1" } }));
    registry.publish("old", "1.0.0", json!({}));
    let options = registry.options();

    let dir = project(json!({ "dependencies": { "dep": "^1" } }));
    let error = install(dir.path(), &options).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "ghost is not in the registry (404 from {}ghost) (required by node_modules/dep)",
            registry.base
        )
    );

    let dir = project(json!({ "dependencies": { "old": "^2" } }));
    let error = install(dir.path(), &options).unwrap_err();
    assert_eq!(
        error.to_string(),
        "old@^2: no version matches (published: 1.0.0) (required by the project)"
    );

    let dir = project(json!({ "dependencies": { "fromgit": "github:someone/repo" } }));
    let error = install(dir.path(), &options).unwrap_err();
    let text = error.to_string();
    assert!(
        text.starts_with("fromgit@github:someone/repo cannot be installed:"),
        "{text}"
    );
    assert!(text.contains("git dependency"), "{text}");

    let dir = project(json!({ "dependencies": { "local": "file:../local" } }));
    let error = install(dir.path(), &options).unwrap_err();
    assert!(error.to_string().contains("local path"), "{error}");

    let dir = TempDir::new("no-manifest");
    let error = install(dir.path(), &options).unwrap_err();
    assert!(matches!(error, InstallError::Project { .. }), "{error:?}");
}

#[test]
fn server_errors_are_retried_and_tokens_go_to_their_registry_only() {
    let registry = Registry::start();
    registry.publish("flaky", "1.0.0", json!({}));
    registry.publish("@private/pkg", "1.0.0", json!({}));
    {
        let mut state = registry.state.lock().unwrap();
        state.fail_once.insert("/flaky".into());
        state.fail_once.insert("/flaky/-/flaky-1.0.0.tgz".into());
        state.guarded = Some(("/@private".into(), "s3cret".into()));
    }
    let private = registry.url();
    let mut options = registry.options();
    // The default registry is elsewhere; only the scope's registry gets the token.
    options.registry = Url::parse("http://127.0.0.1:9/").unwrap();
    options
        .scoped_registries
        .insert("@private".into(), private.clone());
    options.tokens.insert(private, "s3cret".into());
    let dir = project(json!({ "dependencies": { "@private/pkg": "^1" } }));
    install(dir.path(), &options).unwrap();
    assert_eq!(
        registry
            .header_of("/@private%2fpkg", "authorization")
            .as_deref(),
        Some("Bearer s3cret")
    );

    let dir = project(json!({ "dependencies": { "flaky": "^1" } }));
    let report = install(dir.path(), &registry.options()).unwrap();
    assert_eq!(report.installed.len(), 1);
    let requests = registry.requests();
    assert_eq!(
        requests.iter().filter(|p| *p == "/flaky").count(),
        2,
        "{requests:?}"
    );
    assert!(
        registry.header_of("/flaky", "authorization").is_none(),
        "no token outside its registry"
    );

    // Without retries, the 503 is the error.
    registry
        .state
        .lock()
        .unwrap()
        .fail_once
        .insert("/flaky".into());
    let mut once = registry.options();
    once.retries = 0;
    once.use_lockfile = false;
    let dir = project(json!({ "dependencies": { "flaky": "^1" } }));
    let error = install(dir.path(), &once).unwrap_err();
    assert!(error.to_string().contains("HTTP 503"), "{error}");
}

#[test]
fn a_tarball_url_dependency_is_fetched_and_locked() {
    let registry = Registry::start();
    registry.publish(
        "viaurl",
        "3.2.1",
        json!({ "dependencies": { "dep": "^1" } }),
    );
    registry.publish("dep", "1.0.0", json!({}));
    let url = format!("{}viaurl/-/viaurl-3.2.1.tgz", registry.base);
    let dir = project(json!({ "dependencies": { "renamed": url } }));
    install(dir.path(), &registry.options()).unwrap();
    assert_eq!(
        version_at(dir.path(), "node_modules/renamed").as_deref(),
        Some("3.2.1")
    );
    assert_eq!(
        version_at(dir.path(), "node_modules/dep").as_deref(),
        Some("1.0.0")
    );
    let lock = lockfile(dir.path());
    assert_eq!(lock["packages"]["node_modules/renamed"]["resolved"], url);
    assert_eq!(lock["packages"]["node_modules/renamed"]["name"], "viaurl");
    let tarball_requests = registry
        .requests()
        .iter()
        .filter(|p| p.ends_with("viaurl-3.2.1.tgz"))
        .count();
    assert_eq!(
        tarball_requests, 1,
        "fetched once, for resolving and unpacking"
    );
}

#[test]
fn dev_dependencies_are_left_out_unless_asked_for() {
    let registry = Registry::start();
    registry.publish("prod", "1.0.0", json!({}));
    registry.publish("devonly", "1.0.0", json!({}));
    let dir = project(
        json!({ "dependencies": { "prod": "^1" }, "devDependencies": { "devonly": "^1" } }),
    );
    install(dir.path(), &registry.options()).unwrap();
    assert_eq!(layout(dir.path()), ["node_modules/prod"]);
    let mut with_dev = registry.options();
    with_dev.include_dev = true;
    install(dir.path(), &with_dev).unwrap();
    assert_eq!(
        layout(dir.path()),
        ["node_modules/devonly", "node_modules/prod"]
    );
    assert_eq!(
        lockfile(dir.path())["packages"]["node_modules/devonly"]["dev"],
        true
    );
}

// ---------------------------------------------------------------------------------------------
// Verve's own resolver finds what was installed.

#[test]
fn verve_loads_the_installed_graph_through_esm_and_require() {
    let registry = Registry::start();
    registry.publish_files(
        "esm-only",
        "1.0.0",
        json!({ "type": "module", "exports": { ".": { "import": "./lib/index.js" } } }),
        vec![
            (
                "lib/index.js".into(),
                b"import { x } from './util.js';\nexport default 'esm:' + x;\n".to_vec(),
            ),
            ("lib/util.js".into(), b"export const x = 1;\n".to_vec()),
        ],
    );
    registry.publish_files(
        "dual",
        "2.0.0",
        json!({ "exports": { ".": { "import": "./index.mjs", "require": "./index.cjs" }, "./package.json": "./package.json" } }),
        vec![
            ("index.mjs".into(), b"export default 'dual-import';\n".to_vec()),
            ("index.cjs".into(), b"module.exports = 'dual-require';\n".to_vec()),
        ],
    );
    registry.publish_files(
        "dual",
        "1.0.0",
        json!({ "main": "main.js" }),
        vec![("main.js".into(), b"module.exports = 'dual-v1';\n".to_vec())],
    );
    registry.tag("dual", "latest", "2.0.0");
    registry.publish_files(
        "cjs-pkg",
        "1.0.0",
        json!({ "main": "lib/main.js", "dependencies": { "cjs-helper": "^1", "dual": "^1" } }),
        vec![(
            "lib/main.js".into(),
            b"const helper = require('cjs-helper');\nexports.kind = 'cjs+' + helper();\nexports.named = 'named';\nexports.dual = require('dual');\n".to_vec(),
        )],
    );
    registry.publish_files(
        "cjs-helper",
        "1.0.0",
        json!({}),
        vec![(
            "index.js".into(),
            b"module.exports = () => 'helper';\n".to_vec(),
        )],
    );
    let dir =
        project(json!({ "dependencies": { "esm-only": "^1", "dual": "^2", "cjs-pkg": "^1" } }));
    install(dir.path(), &registry.options()).unwrap();
    assert!(
        dir.path()
            .join("node_modules/cjs-pkg/node_modules/dual")
            .is_dir()
    );

    let mut runtime = verve::Runtime::new();
    let main = dir.path().join("main.mjs");
    let source = "import esm from 'esm-only';\nimport dual from 'dual';\nimport cjs, { named } from 'cjs-pkg';\n\
                  globalThis.result = { esm, dual, kind: cjs.kind, named, nested: cjs.dual };\n";
    std::fs::write(&main, source).unwrap();
    let promise = runtime.load_esm(&main, source).unwrap();
    assert!(
        matches!(promise.state(), PromiseState::Fulfilled(_)),
        "{:?}",
        promise.state()
    );
    let result = verve::print(&runtime.eval("JSON.stringify(globalThis.result)").unwrap());
    let result: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(
        result,
        json!({ "esm": "esm:1", "dual": "dual-import", "kind": "cjs+helper", "named": "named", "nested": "dual-v1" })
    );

    let main_cjs = dir.path().join("main.cjs");
    std::fs::write(
        &main_cjs,
        "globalThis.required = require('dual') + '|' + require('cjs-pkg').dual;\n",
    )
    .unwrap();
    runtime.require(main_cjs.to_str().unwrap()).unwrap();
    let required = verve::print(&runtime.eval("globalThis.required").unwrap());
    assert_eq!(required, "dual-require|dual-v1");
}

// ---------------------------------------------------------------------------------------------
// The real registry, by hand: `cargo test --test npm -- --ignored --nocapture`.

#[test]
#[ignore = "reaches registry.npmjs.org"]
fn installs_ms_from_the_real_registry() {
    let cache = TempDir::new("real-cache");
    let dir = project(json!({ "dependencies": { "ms": "^2.1.0" } }));
    let options = InstallOptions {
        cache_dir: Some(cache.path().to_owned()),
        ..InstallOptions::default()
    };
    let started = std::time::Instant::now();
    let report = install(dir.path(), &options).unwrap();
    eprintln!("ms: {report:#?} in {:?}", started.elapsed());
    assert!(
        version_at(dir.path(), "node_modules/ms")
            .unwrap()
            .starts_with("2.1.")
    );
    let mut runtime = verve::Runtime::new();
    let main = dir.path().join("main.cjs");
    std::fs::write(&main, "globalThis.days = require('ms')('2 days');\n").unwrap();
    runtime.require(main.to_str().unwrap()).unwrap();
    assert_eq!(
        verve::print(&runtime.eval("globalThis.days").unwrap()),
        "172800000"
    );
}

/// The bare specifiers Rebon's composition provides itself (`provided-modules.json`).
const REBON_PROVIDED: &[&str] = &[
    "cordis",
    "cosmokit",
    "schemastery",
    "@deepseek-ai/cordis",
    "@deepseek-ai/cosmokit",
    "@deepseek-ai/schemastery",
    "@deepseek-ai/cordis-plugin-timer",
    "@deepseek-ai/cordis-plugin-logger-console",
    "@deepseek-ai/dsh-llm-deepseek",
    "@deepseek-ai/dsh-timeout",
    "@deepseek-ai/dsh-llm",
    "@deepseek-ai/dsh-credentials",
    "@deepseek-ai/dsh-settings",
    "@deepseek-ai/dsh-launch-environment",
    "@deepseek-ai/dsh-anonymous-user-id",
    "eventsource-parser",
    "@deepseek-ai/dsh-tools",
    "@deepseek-ai/dsh-tool-todo",
    "zod",
    "@deepseek-ai/dsh-web",
    "@deepseek-ai/dsh-web-search-exa",
    "@deepseek-ai/dsh-tool-web",
    "@deepseek-ai/dsh-scope",
    "@deepseek-ai/dsh-session",
    "@deepseek-ai/dsh-agent",
    "@deepseek-ai/dsh-system-prompt",
    "@deepseek-ai/dsh-agent-loop",
    "@deepseek-ai/dsh-environment",
    "@deepseek-ai/dsh-user-id",
    "rebon",
];

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            if entry.file_name() != "node_modules" {
                copy_tree(&entry.path(), &target);
            }
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Rebon's DSH adapter's shape: the package itself, slimmed to its dependencies and the peers
/// Rebon does not provide, installed in its own folder.
fn install_dsh_as_rebon(package: &str) {
    let cache = TempDir::new("dsh-cache");
    let options = InstallOptions {
        cache_dir: Some(cache.path().to_owned()),
        ..InstallOptions::default()
    };
    let fetch = project(json!({ "dependencies": { package: "latest" } }));
    let report = install(fetch.path(), &options).unwrap();
    eprintln!("fetched {package}: {} packages", report.installed.len());

    let plugin = TempDir::new("dsh-plugin");
    copy_tree(
        &fetch.path().join("node_modules").join(package),
        plugin.path(),
    );
    let original: Value =
        serde_json::from_str(&std::fs::read_to_string(plugin.path().join("package.json")).unwrap())
            .unwrap();
    let mut dependencies = original["dependencies"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (name, range) in original["peerDependencies"]
        .as_object()
        .cloned()
        .unwrap_or_default()
    {
        if !REBON_PROVIDED.contains(&name.as_str()) {
            dependencies.insert(name, range);
        }
    }
    let mut slim = serde_json::Map::new();
    for key in [
        "name",
        "version",
        "type",
        "main",
        "exports",
        "module",
        "description",
        "license",
    ] {
        if let Some(value) = original.get(key) {
            slim.insert(key.to_owned(), value.clone());
        }
    }
    slim.insert("dependencies".into(), Value::Object(dependencies.clone()));
    std::fs::write(
        plugin.path().join("package.json"),
        serde_json::to_vec_pretty(&slim).unwrap(),
    )
    .unwrap();
    eprintln!("slim dependencies of {package}: {dependencies:?}");

    let options = InstallOptions {
        write_lockfile: false,
        ..options
    };
    let started = std::time::Instant::now();
    let report = install(plugin.path(), &options).unwrap();
    eprintln!(
        "installed {} packages ({} skipped, {} tarball bytes, {} unpacked) in {:?}",
        report.installed.len(),
        report.skipped.len(),
        report.tarball_bytes,
        report.unpacked_bytes,
        started.elapsed()
    );
    for package in &report.installed {
        eprintln!(
            "  {} {}@{}",
            package.location, package.name, package.version
        );
    }
    for skipped in &report.skipped {
        eprintln!(
            "  skipped {}@{}: {}",
            skipped.name, skipped.wanted, skipped.reason
        );
    }
    for name in dependencies.keys() {
        assert!(
            plugin
                .path()
                .join("node_modules")
                .join(name)
                .join("package.json")
                .is_file(),
            "{name}"
        );
    }
}

#[test]
#[ignore = "reaches registry.npmjs.org"]
fn installs_a_dsh_package_shaped_as_rebon_slims_it() {
    install_dsh_as_rebon("@deepseek-ai/dsh-tool-todo");
}

#[test]
#[ignore = "reaches registry.npmjs.org"]
fn installs_a_dsh_package_with_its_own_dependencies() {
    install_dsh_as_rebon("@deepseek-ai/dsh-web-search-perplexity");
}

#[test]
fn pack_fetches_one_checked_tarball_as_npm_pack_does() {
    let registry = Registry::start();
    registry.publish("plain", "1.0.0", json!({}));
    registry.publish("plain", "1.4.0", json!({}));
    registry.publish("plain", "2.0.0-beta.1", json!({}));
    registry.tag("plain", "next", "2.0.0-beta.1");
    registry.publish("@scope/thing", "3.1.0", json!({}));
    let options = registry.options();
    let dest = TempDir::new("pack");

    // A bare name is its `latest`; a range its highest match; a tag what it points at.
    let latest = pack("plain", &options, dest.path()).unwrap();
    assert_eq!(latest.version, "1.4.0");
    assert!(
        latest.tarball.ends_with("plain-1.4.0.tgz"),
        "{:?}",
        latest.tarball
    );
    assert!(latest.integrity.starts_with("sha512-"));
    assert_eq!(
        pack("plain@~1.0", &options, dest.path()).unwrap().version,
        "1.0.0"
    );
    assert_eq!(
        pack("plain@next", &options, dest.path()).unwrap().version,
        "2.0.0-beta.1"
    );
    // A scope's `@` is part of the name, and npm's file name drops it.
    let scoped = pack("@scope/thing", &options, dest.path()).unwrap();
    assert_eq!(scoped.name, "@scope/thing");
    assert!(scoped.tarball.ends_with("scope-thing-3.1.0.tgz"));

    // The file is the tarball itself, never unpacked.
    let bytes = std::fs::read(&latest.tarball).unwrap();
    assert_eq!(&bytes[..2], &[0x1f, 0x8b]);

    // A tarball URL is fetched as it is, its name read from its own package.json.
    let url = format!("{}plain/-/plain-1.0.0.tgz", registry.base);
    let by_url = pack(&url, &options, dest.path()).unwrap();
    assert_eq!(
        (by_url.name.as_str(), by_url.version.as_str()),
        ("plain", "1.0.0")
    );
}

#[test]
fn pack_refuses_a_tarball_the_registry_did_not_vouch_for() {
    let registry = Registry::start();
    let bytes = tarball(&[(
        "package.json".to_owned(),
        br#"{"name":"forged","version":"1.0.0"}"#.to_vec(),
    )]);
    registry.publish_tarball(
        "forged",
        "1.0.0",
        json!({}),
        bytes,
        Some(sri(b"something else")),
    );
    let dest = TempDir::new("pack-forged");
    let error = pack("forged", &registry.options(), dest.path()).unwrap_err();
    assert!(matches!(error, InstallError::Integrity { .. }), "{error:?}");
    assert!(
        std::fs::read_dir(dest.path()).map_or(true, |mut entries| entries.next().is_none()),
        "nothing is written for a tarball that fails its check"
    );

    let error = pack("ghost", &registry.options(), dest.path()).unwrap_err();
    assert!(matches!(error, InstallError::NotFound { .. }), "{error:?}");
    let error = pack("forged@^9", &registry.options(), dest.path()).unwrap_err();
    assert!(
        matches!(error, InstallError::NoMatchingVersion { .. }),
        "{error:?}"
    );
}
