use std::hint::black_box;
use std::time::Instant;

use super::*;
use ResourceType::*;

fn url(raw: &str) -> Url {
    Url::parse(raw).expect("valid test URL")
}

fn site(raw: &str) -> PageSite {
    PageSite::from_url(&url(raw))
}

fn rules(text: &str) -> Settings {
    Settings {
        ads: false,
        trackers: false,
        plugins: vec![Plugin::parse("Test pack", text).expect("valid rules")],
        ..Settings::default()
    }
}

#[test]
fn builtin_toggles_do_not_filter_navigation_or_same_site_requests() {
    let s = site("https://reader.example/");
    let ads = url("https://a.doubleclick.net./script.js");
    let track = url("https://www.google-analytics.com/collect");
    let p = Protection::default();
    assert!(p.blocks_hint(&s, &ads));
    assert!(!p.blocks(&s, &track, MainFrame));
    assert!(!p.blocks(&site("https://other.google-analytics.com/"), &track, Xhr));
    assert!(!p.blocks(&s, &url("https://notdoubleclick.net/"), Script));
    assert!(!p.blocks(
        &s,
        &url("https://reader.example/?url=doubleclick.net"),
        Image
    ));
    assert_eq!(p.counts().total(), 0);
    assert!(p.blocks(&s, &ads, Image));
    assert!(p.blocks(&s, &track, Ping));

    let mut settings = Settings {
        trackers: false,
        ..Settings::default()
    };
    p.apply(&settings).expect("disable trackers");
    assert!(!p.blocks(&s, &track, Xhr));
    assert!(p.blocks(&s, &ads, SubFrame));
    settings.ads = false;
    p.apply(&settings).expect("disable all");
    assert!(!p.enabled());
    assert!(!p.blocks(&s, &ads, Script));
    assert_eq!(
        p.counts(),
        Counts {
            ads: 2,
            trackers: 1,
            plugins: 0
        }
    );
}

#[test]
fn plugin_exception_is_scoped_and_pause_is_exact_for_all_categories() {
    let site_url = "https://www.My.Example.:8443/index";
    let s = site(site_url);
    let mut settings = rules("||ads.example.org^\n@@||ok.ads.example.org^\n@@||doubleclick.net^");
    settings.ads = true;
    let p = Protection::default();
    p.apply(&settings).expect("compile");
    let target = url("https://ok.ads.example.org/");
    assert!(p.blocks(&s, &url("https://doubleclick.net"), Image));
    assert!(p.blocks(&s, &url("https://cdn.ads.example.org"), Other));
    assert!(!p.blocks(&s, &target, Stylesheet));
    settings
        .plugins
        .push(Plugin::parse("Second", "ads.example.org").expect("second pack"));
    p.apply(&settings)
        .expect("allow cannot override second pack");
    assert!(p.blocks(&s, &target, Script));
    let host = Settings::site(site_url).expect("host");
    assert_eq!(host, "www.my.example");
    settings.paused.insert(host);
    p.apply(&settings).expect("pause");
    assert!(!p.blocks(&s, &target, Script));
    assert!(!p.blocks(&s, &url("https://doubleclick.net"), Image));
    assert!(p.blocks(&site("https://my.example/"), &target, Script));
    assert_eq!(Settings::site("verve://start"), None);
    assert_eq!(Settings::site("data:,hello"), None);
}

#[test]
fn path_and_type_masks_handle_partial_prefixes_overlapping_rules_and_websockets() {
    let settings = rules(
        r#"{
        "version": 1, "name": "Path rules",
        "rules": [
            {"domain":"MEDIA.test", "path_prefix":"/stats/track", "types":["script", "image"]},
            {"domain":"media.test", "path_prefix":"/stats/trace", "types":["xhr"]},
            {"domain":"media.test", "path_prefix":"/stats", "third_party":true, "types":["subframe"]},
            {"domain":"media.test", "path_prefix":"/stats/track/safe", "allow":true, "types":["script"]},
            {"domain":"media.test", "path_prefix":"/sock", "types":["webSocket"]}
        ]
    }"#,
    );
    let p = Protection::default();
    p.apply(&settings).expect("compile");
    let external = site("https://example.com/");
    let local = site("https://app.media.test/");
    let target = url("https://media.test/stats/track/safe?url=/stats/track");
    assert!(!p.blocks(&external, &target, Script));
    assert!(p.blocks(&external, &target, SubFrame));
    assert!(p.blocks(&external, &target, Image));
    assert!(!p.blocks(&local, &target, SubFrame));
    assert!(p.blocks(&local, &target, Image));
    assert!(!p.blocks(&external, &target, Xhr));
    assert!(p.blocks(&external, &url("https://media.test/stats/trace"), Xhr));
    assert!(p.blocks(&external, &url("wss://media.test/socket"), WebSocket));
    assert!(!p.blocks(
        &external,
        &url("https://media.test/?q=/stats/track"),
        Script
    ));
    assert!(!p.blocks(&external, &url("https://media.test/stats/trac"), Script));
    assert_eq!(p.counts().plugins, 5);
}

#[test]
fn hosts_and_abp_parse_without_silently_ignoring_unsupported_syntax() {
    let p = Protection::default();
    let mut settings = rules(
        "\u{feff}# hosts\n! notes\n0.0.0.0 ads.example.com abc.test # comment\n::1 logs.test\n||analytics.example.com^",
    );
    p.apply(&settings).expect("apply");
    assert_eq!(settings.plugins[0].len(), 4);
    for raw in [
        "https://ads.example.com/",
        "https://abc.test/",
        "https://img.logs.test/",
        "https://analytics.example.com",
    ] {
        assert!(p.blocks(&PageSite::default(), &url(raw), Script));
    }
    for bad in [
        "",
        "example.org##.ad",
        "a.example\n##.sponsor",
        "||test.org^$script",
        "*",
        "net",
        "[Adblock Plus 2.0]",
        "bad..test",
        "-bad.test",
        "127.0.0.1",
        "http://ads.test/",
        "1.2.3.999",
        r#"{"version":1,"name":"JS","rules":[{"domain":"a.test","script":"42"}]}"#,
        r#"{"version":1,"name":"Path","rules":[{"domain":"a.test","path_prefix":"/ad/*"}]}"#,
        r#"{"version":1,"name":"Unknown","rules":[{"domain":"a.test","types":["mainFrame"]}]}"#,
        r#"{"version":2,"name":"New","rules":[{"domain":"a.test"}]}"#,
    ] {
        assert!(
            Plugin::parse("test", bad).is_err(),
            "unexpectedly accepted {bad}"
        );
    }
    settings.plugins[0].enabled = false;
    p.apply(&settings).expect("disable");
    assert!(!p.enabled());
    settings.plugins.clear();
    p.apply(&settings).expect("remove");
    assert!(!p.blocks(&PageSite::default(), &url("https://img.logs.test/"), Script));
}

#[test]
fn documented_example_blocks_only_the_expected_request_types() {
    let example = include_str!("../../../../docs/browser-protection-example.json");
    let p = Protection::default();
    p.apply(&rules(example)).expect("sample");
    let s = site("https://other.example/");
    let a = url("https://www.facebook.com/tr/?id=sample");
    assert!(p.blocks(&s, &a, Image));
    assert!(!p.blocks(&s, &a, Script));
    let b = url("https://analytics.example.org/public/status");
    assert!(p.blocks(&s, &b, Script));
    assert!(!p.blocks(&s, &b, Image));
}

#[test]
fn compressed_prefix_tree_matches_a_direct_scan_in_both_insertion_orders() {
    let mut entries = [
        ("/news/content", true),
        ("/news", false),
        ("/weather/today", false),
        ("/news/cover", true),
        ("/weather/", false),
        ("/news/cover/item", false),
        ("/public", true),
    ];
    for _ in 0..2 {
        let rules_json: Vec<_> = entries
            .iter()
            .map(|(path, allow)| {
                serde_json::json!({
                    "domain":"example.org","path_prefix":path,"allow":allow
                })
            })
            .collect();
        let manifest = serde_json::json!({"version":1,"name":"test","rules":rules_json});
        let p = Protection::default();
        p.apply(&rules(&manifest.to_string())).expect("compile");
        for path in [
            "/",
            "/news",
            "/news/today",
            "/news/content/feed",
            "/news/cover/item",
            "/news/coverage",
            "/weather",
            "/weather/today",
            "/weather/tomorrow",
            "/public",
            "/private",
        ] {
            let any = |allow| {
                entries
                    .iter()
                    .any(|(prefix, permitted)| *permitted == allow && path.starts_with(*prefix))
            };
            let target = url(&format!("https://www.example.org{path}"));
            assert_eq!(
                p.blocks(&PageSite::default(), &target, Other),
                any(false) && !any(true),
                "{path}"
            );
        }
        entries.reverse();
    }
}

#[test]
fn invalid_updates_do_not_replace_a_working_index_or_affect_another_profile() {
    let p = Protection::default();
    let twin = p.clone();
    let q = Protection::default();
    let mut settings = rules("||one.test^");
    p.apply(&settings).expect("install");
    settings
        .plugins
        .push(Plugin::parse("TEST PACK", "two.test").expect("plugin"));
    assert!(p.apply(&settings).is_err());
    let s = PageSite::default();
    assert!(twin.blocks(&s, &url("https://one.test/"), Script));
    assert!(!p.blocks(&s, &url("https://two.test/"), Script));
    assert!(!q.blocks(&s, &url("https://one.test/"), Script));
    assert_eq!(p.counts().total(), 1);
    assert_eq!(q.counts().total(), 0);
}

#[test]
fn third_party_uses_registrable_domains_and_label_boundaries() {
    let s = site("https://www.example.co.uk/");
    assert!(s.third_party("notexample.co.uk"));
    assert!(s.third_party("a.example.co.uk.example.com"));
    assert!(!s.third_party("example.co.uk"));
    assert!(!s.third_party("cdn.example.co.uk"));
    assert!(site("https://a.github.io").third_party("b.github.io"));
    assert!(!site("https://127.0.0.1:8090").third_party("127.0.0.1"));
}

#[test]
fn saved_settings_are_independent_of_the_import_source_and_corrupt_data_is_rejected() {
    let d = tempfile::tempdir().expect("test directory");
    let path = d.path().join("pack.txt");
    let mut settings = Settings::load(d.path()).expect("defaults");
    assert_eq!(settings, Settings::default());
    std::fs::write(&path, "||test.example^").expect("pack");
    let mut plugin = Plugin::load(&path).expect("import");
    plugin.enabled = false;
    settings.plugins.push(plugin);
    settings.save(d.path()).expect("save");
    std::fs::write(&path, "other.example").expect("change source");
    let loaded = Settings::load(d.path()).expect("reload settings");
    assert_eq!(loaded, settings);
    settings.plugins[0].enabled = true;
    settings.save(d.path()).expect("enable and replace");
    assert_eq!(Settings::load(d.path()).expect("reload settings"), settings);
    let stored = d.path().join("protection.json");
    std::fs::write(&stored, b"{").expect("bad state");
    assert!(Settings::load(d.path()).is_err());
    assert_eq!(std::fs::read(&stored).expect("preserved"), b"{");
}

#[test]
fn load_settings_installs_valid_rules_preserves_on_error_and_resets_if_missing() {
    let dir = tempfile::tempdir().expect("profile");
    let p = Protection::default();
    let page = site("https://reader.example/");
    let custom = url("https://custom.example/script.js");
    let ad = url("https://ad.doubleclick.net/");
    let settings = rules("custom.example");
    settings.save(dir.path()).expect("save");
    assert_eq!(p.load_settings(dir.path()).expect("load"), settings);
    assert!(p.blocks_hint(&page, &custom));
    assert!(!p.blocks_hint(&page, &ad));

    let mut invalid = settings.clone();
    invalid.plugins.push(settings.plugins[0].clone());
    std::fs::write(
        dir.path().join("protection.json"),
        serde_json::to_vec(&invalid).expect("serialize duplicate names"),
    )
    .expect("write invalid rules");
    assert!(p.load_settings(dir.path()).is_err());
    assert!(p.blocks_hint(&page, &custom));

    let empty = tempfile::tempdir().expect("empty profile");
    assert_eq!(
        p.load_settings(empty.path()).expect("defaults"),
        Settings::default()
    );
    assert!(!p.blocks_hint(&page, &custom));
    assert!(p.blocks_hint(&page, &ad));
}

#[test]
fn settings_swaps_are_consistent_during_parallel_requests() {
    let p = Protection::default();
    let first = rules("one.example\ntwo.example");
    let second = rules("two.example\nthree.example");
    p.apply(&first).expect("compile");
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let site = site("https://news.example/");
                let target = url("https://cdn.two.example/");
                for _ in 0..1000 {
                    assert!(p.blocks(&site, &target, Xhr));
                }
            });
        }
        for _ in 0..32 {
            p.apply(&second).expect("swap");
            p.apply(&first).expect("swap back");
        }
    });
    assert_eq!(p.counts().plugins, 4000);
}

#[test]
fn max_plugin_count_does_not_collide_with_builtin_bits() {
    let mut settings = Settings::default();
    for i in 0..30 {
        settings
            .plugins
            .push(Plugin::parse(&format!("pack {i}"), &format!("ads{i}.example")).expect("plugin"));
    }
    let p = Protection::default();
    p.apply(&settings).expect("install 30");
    assert!(p.blocks(
        &site("https://reader.example/"),
        &url("https://ads29.example/"),
        Other
    ));
    assert_eq!(p.counts().plugins, 1);
    settings
        .plugins
        .push(Plugin::parse("overflow", "other.example").expect("plugin"));
    assert!(p.apply(&settings).is_err());
}

#[test]
#[ignore = "release microbenchmark; run separately with --ignored --nocapture"]
fn profile_filter_hot_path() {
    let p = Protection::default();
    let page = site("https://reader.example/");
    let check = |name: &str, raw: &str, expected: bool| {
        let target = url(raw);
        assert_eq!(p.blocks(&page, &target, Script), expected);
        let mut samples = [0_u128; 11];
        let n = if cfg!(debug_assertions) {
            5_000
        } else {
            100_000
        };
        for sample in &mut samples {
            let t = Instant::now();
            for _ in 0..n {
                black_box(p.blocks(black_box(&page), black_box(&target), black_box(Script)));
            }
            *sample = t.elapsed().as_nanos();
        }
        samples.sort_unstable();
        println!(
            "{name:24} median {:7.1} ns/request  p90 {:7.1} ns/request  (11 x {n})",
            samples[5] as f64 / n as f64,
            samples[9] as f64 / n as f64
        );
    };
    p.apply(&Settings {
        ads: false,
        trackers: false,
        ..Settings::default()
    })
    .expect("off");
    check("off", "https://cdn.example.org/app.js", false);
    p.apply(&Settings::default()).expect("built-in");
    check("built-in pass", "https://cdn.example.org/app.js", false);
    check("built-in ad", "https://ad.doubleclick.net/app.js", true);
    check(
        "built-in tracker",
        "https://www.google-analytics.com/g/collect",
        true,
    );
    let big = compile_large_pack(&p);
    check("60k pass", "https://cdn.example.org/app.js", false);
    check(
        "60k domain block",
        "https://cdn.ads49999.example.org/app.js",
        true,
    );
    check(
        "60k path block",
        "https://shared.example.org/metric/9999/active",
        true,
    );
    check(
        "60k path pass",
        "https://shared.example.org/metric/9999x/active",
        false,
    );
    benchmark_profile_load(&big);
}

fn compile_large_pack(p: &Protection) -> Settings {
    use std::fmt::Write as _;
    let mut list = String::new();
    for i in 0..50_000 {
        writeln!(list, "||ads{i}.example.org^").expect("format domain rule");
    }
    let mut paths = String::from(r#"{"version":1,"name":"paths","rules":["#);
    for i in 0..10_000 {
        if i != 0 {
            paths.push(',');
        }
        write!(
            paths,
            r#"{{"domain":"shared.example.org","path_prefix":"/metric/{i}/"}}"#
        )
        .expect("path rule");
    }
    paths.push_str("]}");
    let start = Instant::now();
    let mut big = rules(&list);
    big.plugins
        .push(Plugin::parse("paths", &paths).expect("paths"));
    let parsed = start.elapsed();
    let start = Instant::now();
    p.apply(&big).expect("compile");
    println!(
        "60,000 rules: parse {parsed:?}, compile {:?}",
        start.elapsed()
    );
    big
}

fn benchmark_profile_load(settings: &Settings) {
    let dir = tempfile::tempdir().expect("profile");
    settings.save(dir.path()).expect("save benchmark profile");
    // 刚写入的文件可能留在系统缓存中。交替测量两条路径，排除保存、析构及结果校验。
    let mut samples = [Vec::with_capacity(11), Vec::with_capacity(11)];
    for i in 0..11 {
        for j in [i % 2, 1 - i % 2] {
            let p = Protection::default();
            let start = Instant::now();
            let loaded = if j == 0 {
                let loaded = Settings::load(dir.path()).expect("read settings");
                p.apply(&loaded).expect("apply");
                loaded
            } else {
                p.load_settings(dir.path()).expect("load and install")
            };
            samples[j].push(start.elapsed());
            assert_eq!(&loaded, settings);
        }
    }
    for (name, mut times) in ["load + apply", "load_settings"].into_iter().zip(samples) {
        times.sort_unstable();
        println!(
            "60k {name} (warm file): median {:?}, p90 {:?}",
            times[5], times[9]
        );
    }
}
