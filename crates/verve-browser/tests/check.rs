//! 启动真实的无头浏览器，确保页面脚本、帧驱动和诊断输出使用同一次导航。

use std::process::Command;

#[cfg(feature = "rune")]
#[test]
fn standard_window_exposes_performance_and_refreshes_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#"[
        {"t":0.05,"type":"move","key":"page-ready","wait_s":10},
        {"t":0.1,"type":"key","name":"F12"},
        {"t":0.25,"type":"move","key":"devtools-panel","wait_s":5},
        {"t":0.36,"type":"click","key":"devtools-tab-Performance","hold":0.04,"wait_s":5},
        {"t":0.6,"type":"move","key":"devtools-performance-panel","wait_s":5},
        {"t":0.9,"type":"click","key":"devtools-performance-refresh","hold":0.04,"wait_s":5}
    ]"#;
    std::fs::write(dir.path().join("perf.json"), script).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_verve-browser"))
        .current_dir(dir.path())
        .args([
            "--demo",
            "--in-memory",
            "--cpu",
            "--scale",
            "1",
            "--size",
            "1500x900",
            "--script",
            "perf.json",
            "--at",
            "1.5",
            "--tree",
            "tree.json",
            "--snap",
            "window.png",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("tree.json")).unwrap()).unwrap();
    for key in [
        "devtools-performance-panel",
        "devtools-performance-refresh",
        "devtools-performance-copy",
    ] {
        assert!(
            tree["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|el| el["key"] == key),
            "{key}"
        );
    }
}

#[test]
fn feedback_report_has_no_address_title_or_document_text() {
    let out = Command::new(env!("CARGO_BIN_EXE_verve-browser"))
        .args([
            "--check",
            "data:text/html,<title>secret-title</title><p>private-data</p>",
            "--feedback",
            "--repeat-once",
            "--settle-ms",
            "100",
            "--timeout",
            "6",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{text} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(text.matches("Verve Browser feedback v1").count(), 2);
    assert_eq!(text.matches("completed_slow_phases").count(), 2);
    for private in [
        "data:text",
        "secret-title",
        "private-data",
        "title=",
        "url=",
    ] {
        assert!(!text.contains(private), "{text}");
    }
}

#[test]
fn delayed_content_uses_the_requested_viewport_and_does_not_overwrite_a_trace() {
    let dir = tempfile::tempdir().expect("temporary check directory");
    let page = r#"<!doctype html><meta charset=utf-8>
        <h1 style="opacity:0;font-size:42px">Heading</h1>
        <script>
          const reduced = matchMedia('(prefers-reduced-motion: reduce)').matches;
          onload = () => requestAnimationFrame(() => requestAnimationFrame(() => {
            if (reduced && innerWidth === 643 && innerHeight === 800)
              document.querySelector('h1').style.opacity = '1';
          }));
        </script>"#;
    let encoded: String = url::form_urlencoded::byte_serialize(page.as_bytes()).collect();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_verve-browser"));
    cmd.current_dir(dir.path())
        .arg("--check")
        .arg(format!("data:text/html,{}", encoded.replace('+', "%20")))
        .args([
            "--timings",
            "--repeat-once",
            "--reduce-motion",
            "--viewport",
            "643x800",
            "--timeout",
            "6",
            "--settle-ms",
            "600",
            "--screenshot",
            "view.png",
            "--layout-trace",
            "events.json",
        ]);
    let first = cmd.output().expect("run headless browser");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let png = std::fs::read(dir.path().join("view.png")).expect("read screenshot");
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(&png[16..20], &643u32.to_be_bytes());
    assert_eq!(&png[20..24], &800u32.to_be_bytes());
    let path = dir.path().join("events.json");
    let trace = std::fs::read(&path).expect("read trace");
    let events: Vec<serde_json::Value> = serde_json::from_slice(&trace).expect("complete trace");
    let markers: Vec<_> = events
        .iter()
        .filter(|e| e["cat"] == "browser")
        .filter_map(|e| e["name"].as_str())
        .filter(|s| {
            matches!(
                *s,
                "navigation" | "load" | "large_text.half" | "observation.end"
            )
        })
        .collect();
    let pass = ["navigation", "load", "large_text.half", "observation.end"];
    assert_eq!(markers, pass.repeat(2));

    let second = cmd.output().expect("check existing output");
    assert!(!second.status.success());
    assert_eq!(std::fs::read(&path).expect("original trace"), trace);
}

/// 每次改完三个位置就同步读取几何、命中与滚动范围，不等下一帧再查询。
#[test]
fn synchronous_geometry_reads_after_sibling_moves_do_not_reflow() {
    let dir = tempfile::tempdir().expect("temporary check directory");
    let page = include_bytes!("fixtures/position-check.html");
    let encoded: String = url::form_urlencoded::byte_serialize(page).collect();
    let output = Command::new(env!("CARGO_BIN_EXE_verve-browser"))
        .current_dir(dir.path())
        .arg("--check")
        .arg(format!("data:text/html,{}", encoded.replace('+', "%20")))
        .args([
            "--viewport",
            "960x660",
            "--timings",
            "--timeout",
            "10",
            "--settle-ms",
            "650",
            "--layout-trace",
            "moves.json",
        ])
        .output()
        .expect("run headless browser");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(
        report.contains(r#"title="MoveCheck-passed-24""#),
        "{report}"
    );

    let trace = std::fs::read(dir.path().join("moves.json")).expect("movement trace");
    let events: Vec<serde_json::Value> = serde_json::from_slice(&trace).expect("complete trace");
    let moves: Vec<_> = events
        .iter()
        .filter(|event| event["name"] == "renderer.update" && event["args"]["restyled"] == 3)
        .collect();
    assert_eq!(moves.len(), 24);
    for event in moves {
        assert_eq!(event["args"]["relayout_nodes"], 0, "{event}");
        assert_eq!(event["args"]["full"], 0, "{event}");
    }
}
