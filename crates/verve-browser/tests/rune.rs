//! 用真实 Rune 事件循环打开 Verve 网页。脚本等待页面线程发出的可观察结果，
//! 既检查输入是否到达 DOM，也检查输出像素是否到达窗口。

use std::path::Path;
use std::process::Command;

use rune::image::{RgbaImage, png_rgba8};

use verve_browser::address_bar::AddressStyle;
use verve_browser::shell::layout::{TOP_FRAME_HEIGHT, TitlebarStyle};
use verve_browser::workspace::WorkspaceFile;

#[path = "rune/address.rs"]
mod address;
#[path = "rune/components.rs"]
mod components;
#[path = "rune/composition.rs"]
mod composition;
#[path = "rune/downloads.rs"]
mod downloads;
#[path = "rune/find.rs"]
mod find;
#[path = "rune/sidebar.rs"]
mod sidebar;
#[path = "rune/site.rs"]
mod site;

struct Window {
    frame: RgbaImage,
    tree: serde_json::Value,
    #[cfg(windows)]
    trace: String,
}

impl Window {
    fn element(&self, key: &str) -> Option<&serde_json::Value> {
        self.tree["elements"]
            .as_array()
            .expect("Rune elements array")
            .iter()
            .find(|el| el["key"] == key)
    }

    fn rect(&self, key: &str) -> [f32; 4] {
        let node = self
            .element(key)
            .unwrap_or_else(|| panic!("missing window control {key}"));
        serde_json::from_value(node["rect"].clone()).expect("control bounds")
    }
}

fn capture(start: &str, script: &str) -> RgbaImage {
    capture_window(start, Some(script), (1200, 800)).frame
}

fn capture_window(start: &str, script: Option<&str>, size: (u32, u32)) -> Window {
    capture_session(Some(start), script, size, None)
}

fn capture_session<'a>(
    start: impl IntoIterator<Item = &'a str>,
    script: Option<&str>,
    size: (u32, u32),
    root: Option<&Path>,
) -> Window {
    capture_with_renderer(start, script, size, root, Renderer::Cpu)
}

enum Renderer {
    Cpu,
    Gpu,
}

fn capture_with_renderer<'a>(
    start: impl IntoIterator<Item = &'a str>,
    script: Option<&str>,
    size: (u32, u32),
    root: Option<&Path>,
    renderer: Renderer,
) -> Window {
    let dir = tempfile::tempdir().expect("temporary screenshot directory");
    let path = dir.path().join("window.png");
    let tree_path = dir.path().join("tree.json");
    let mut command = Command::new(env!("CARGO_BIN_EXE_verve-browser-rune"));
    match renderer {
        Renderer::Cpu => command.arg("--cpu").env("RUNE_CPU_FIRST", "only"),
        // 禁止设备初始化失败时自动退回 CpuPainter，否则两张截图可能都来自 CPU。
        Renderer::Gpu => command
            .env("RUNE_CPU_FIRST", "off")
            .env("VERVE_VIDEO_TRACE", "1"),
    };
    command
        .current_dir(dir.path())
        .args(start)
        .args(["--scale", "1"])
        .arg("--size")
        .arg(format!("{}x{}", size.0, size.1))
        .arg("--tree")
        .arg(&tree_path)
        .arg("--snap")
        .arg(&path);
    if let Some(root) = root {
        command.arg("--data-dir").arg(root);
    }
    if let Some(name) = script {
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        command.arg("--script").arg(file).args(["--at", "1.5"]);
    }
    let run = command.output().expect("start Rune browser");
    assert!(
        run.status.success(),
        "{}\n{}",
        script.unwrap_or("automatic page wait"),
        String::from_utf8_lossy(&run.stderr)
    );
    let frame = png_rgba8(&std::fs::read(path).expect("read window PNG")).expect("Rune PNG");
    assert_eq!(frame.dimensions(), size);
    let tree = serde_json::from_slice(&std::fs::read(tree_path).expect("read window tree"))
        .expect("parse Rune window tree");
    Window {
        frame,
        tree,
        #[cfg(windows)]
        trace: String::from_utf8_lossy(&run.stderr).into_owned(),
    }
}

#[test]
fn cli_version_reaches_the_callers_stdout_without_a_window() {
    let out = Command::new(env!("CARGO_BIN_EXE_verve-browser-rune"))
        .arg("--version")
        .output()
        .expect("start Rune version command");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).expect("UTF-8 version").trim(),
        concat!("Verve Browser ", env!("CARGO_PKG_VERSION"), " (Rune)")
    );
}

#[test]
fn snapshot_without_a_script_waits_for_the_first_webpage_frame() {
    let window = capture_window("--demo", None, (1200, 800));
    assert_eq!(window.rect("browser-top-frame")[3], TOP_FRAME_HEIGHT);
    assert_eq!(window.rect("sidebar-header")[3], TOP_FRAME_HEIGHT);
    assert!(window.rect("address")[1] >= TOP_FRAME_HEIGHT);
    assert!(window.rect("page-title:Verve Garden")[1] < TOP_FRAME_HEIGHT);
    let journal = window.frame.get_pixel(526, 557);
    assert!(journal[1] > journal[0] && journal[2] > journal[0]);
}

#[test]
fn automatic_capture_waits_for_deferred_page_work_even_at_virtual_time_zero() {
    let url = "data:text/html,%3Ctitle%3ELoading%3C/title%3E%3Cscript%3EsetTimeout(()=%3E%7Bdocument.title='Settled'%7D,50)%3C/script%3E";
    let window = capture_session(
        [url, "--settle-ms", "250", "--at", "0"],
        None,
        (900, 600),
        None,
    );
    assert!(window.rect("page-title:Settled")[1] < TOP_FRAME_HEIGHT);
}

#[test]
fn narrow_titlebar_keeps_drag_space_and_remaps_page_clicks_after_collapse() {
    let window = capture_window("--demo", Some("rune-titlebar.json"), (480, 600));
    let [address_x, y, address_width, height] = window.rect("address");
    let [drag_x, _, drag_width, _] = window.rect("window-drag-space");
    let [plus_x, _, plus_width, _] = window.rect("new-tab");
    assert_eq!(height, AddressStyle::HEIGHT);
    assert!(y >= 0. && y + height <= TOP_FRAME_HEIGHT);
    assert!(address_x + address_width <= drag_x);
    assert!(drag_width >= TitlebarStyle::MIN_DRAG_WIDTH);
    assert!(drag_x + drag_width <= plus_x);
    assert!(plus_x + plus_width <= 480.);
    assert!(
        window.tree["title"]
            .as_str()
            .expect("window title")
            .contains("Saved")
    );
    #[cfg(windows)]
    {
        let [min_x, ..] = window.rect("rune-caption-minimize");
        let [max_x, ..] = window.rect("rune-caption-maximize");
        let [close_x, ..] = window.rect("rune-caption-close");
        assert!(plus_x + plus_width <= min_x && min_x < max_x && max_x < close_x);
    }
}

#[test]
fn webpage_click_and_typing_reach_the_page_and_change_the_tab_title() {
    let frame = capture("--demo", "rune-input.json");
    // 取大色块内部，避开字体、阴影和抗锯齿随平台变化的边缘。
    let panel = frame.get_pixel(840, 160);
    let journal = frame.get_pixel(526, 557);
    assert!(panel[2] > panel[1] && panel[2] > panel[0]);
    assert!(journal[1] > journal[0] && journal[2] > journal[0]);
    assert_ne!(frame.get_pixel(20, 400), frame.get_pixel(700, 400));
}

#[test]
fn toolbar_navigation_and_keyboard_tab_switching_keep_the_correct_document() {
    capture("--demo", "rune-tabs.json");
}

#[test]
fn double_clicking_a_favorite_returns_to_its_saved_url() {
    let window = capture_window(
        verve_browser::url_bar::START_URL,
        Some("rune-favorite.json"),
        (1200, 800),
    );
    assert!(window.element("favorite-3").is_some());
    assert!(window.element("page-title:New Tab").is_some());
    assert!(window.element("tab-1").is_none());
}

#[test]
fn temporary_pins_keep_their_actions_without_offering_an_unusable_rename_prompt() {
    let window = capture_window("--demo", Some("rune-temporary-pin.json"), (1200, 800));
    assert!(window.element("more-1").is_some());
    assert!(window.element("command-palette").is_none());
}

#[test]
fn split_keeps_both_views_ready_and_routes_clicks_to_the_inactive_webpage() {
    let window = capture_window("--demo", Some("rune-split.json"), (1200, 800));
    let [left, _, width, _] = window.rect("viewport");
    let [divider, ..] = window.rect("divider-0");
    assert!(left < divider && (left + width - divider).abs() < 1.);
    assert!(
        window.tree["title"]
            .as_str()
            .expect("window title")
            .contains("Saved")
    );
}

#[test]
fn drag_from_the_sidebar_and_resize_a_split_then_restore_its_geometry() {
    let root = tempfile::tempdir().expect("isolated split workspace");
    let open = |start, script| capture_session(start, script, (1200, 800), Some(root.path()));
    let first = open(
        Some(verve_browser::url_bar::START_URL),
        Some("rune-drag.json"),
    );
    let restored = open(None, None);
    for window in [&first, &restored] {
        let [left, _, width, _] = window.rect("viewport-1");
        let [edge, _, gap, _] = window.rect("divider-0");
        let [right, _, remaining, _] = window.rect("viewport-2");
        assert!((left + width - edge).abs() < 1.);
        assert!((edge + gap - right).abs() < 1.);
        // 拖动前两栏等宽，分隔条右移 80 个逻辑像素。
        assert!((width - remaining - 160.).abs() < 3.);
    }
    assert_eq!(first.rect("divider-0"), restored.rect("divider-0"));
}

#[test]
fn experiments_apply_immediately_and_the_floating_sidebar_keeps_the_full_viewport() {
    let root = tempfile::tempdir().expect("isolated experiment settings");
    let window = capture_session(
        Some("--demo"),
        Some("rune-experiments.json"),
        (1200, 800),
        Some(root.path()),
    );
    let [left, _, width, _] = window.rect("viewport");
    let [_, _, sidebar, _] = window.rect("workspace-sidebar");
    assert!(left < sidebar && width > 1200. - sidebar);
    let state = WorkspaceFile::read(root.path()).expect("workspace after shutdown");
    let flags = state.workspace.experiments;
    assert!(flags.compact_favorites && flags.tab_switcher && flags.hover_sidebar);
    assert!(!state.workspace.sidebar_open);
}

#[test]
fn closing_and_reopening_keeps_the_selected_space_profile_and_folder() {
    let root = tempfile::tempdir().expect("isolated test workspace");
    let open = |start, script| capture_session(start, script, (1200, 800), Some(root.path()));
    open(Some("--demo"), Some("rune-workspace.json"));
    let state = WorkspaceFile::read(root.path()).expect("workspace after shutdown");
    let work = state.workspace.current();
    assert_eq!(work.name, "Research");
    let profile = state
        .workspace
        .profiles
        .iter()
        .find(|p| p.id == work.profile)
        .expect("selected profile");
    assert_eq!(profile.name, "Lab");
    let folder = work
        .folders
        .iter()
        .find(|f| f.name == "Reading")
        .expect("folder");
    let restored = open(None, None);
    assert!(restored.rect(&format!("folder-{}", folder.id))[2] > 0.);
    let second = WorkspaceFile::read(root.path()).expect("workspace after restore");
    assert_eq!(second.workspace.active, work.id);
    assert_eq!(second.workspace.current().profile, profile.id);
}

#[test]
fn clearing_site_data_waits_for_a_confirmation_that_starts_on_cancel() {
    let page = "verve://settings/storage";
    let texts = |script| {
        let window = capture_window(page, Some(script), (1200, 800));
        let elements = window.tree["elements"].as_array().expect("elements").iter();
        elements
            .filter_map(|el| el["text"].as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let asked = texts("rune-clear-data-ask.json");
    assert!(asked.iter().any(|t| t == "Clear") && asked.iter().any(|t| t == "Cancel"));
    // 再按一次回车是取消。重新确认并移到删除按钮后才执行。
    let cleared = texts("rune-clear-data.json");
    assert!(cleared.iter().any(|t| t.starts_with("Site data cleared")));
    assert!(!cleared.iter().any(|t| t == "Cancel"));
}

#[test]
fn little_window_returns_the_chosen_address_to_its_opener() {
    capture("--demo", "rune-little.json");
}

#[test]
fn address_completion_and_native_paste_reach_the_window() {
    let window = capture_window("--demo", Some("rune-address-input.json"), (1200, 800));
    assert!(window.element("address-completion").is_none());
    assert!(window.rect("address-paste")[2] > 0.);
}

#[test]
fn wheel_scrolls_the_webpage_instead_of_the_sidebar() {
    let frame = capture("--demo", "rune-scroll.json");
    // 页面滚过 280px 后原本 y=557 的浅绿色记录区已离开原位置。
    let pixel = frame.get_pixel(526, 557);
    assert!(pixel[0] > 245 && pixel[1] > 245 && pixel[2] > 245);
}

#[test]
#[cfg(feature = "devtools")]
fn console_runs_in_the_active_document_and_reserves_its_own_space() {
    let window = capture_window("--demo", Some("rune-console.json"), (1200, 800));
    let [_, top, _, height] = window.rect("viewport");
    let [_, panel, _, h] = window.rect("devtools-panel");
    assert!(panel >= top + height && panel + h <= 800.);
    assert!(
        window.tree["title"]
            .as_str()
            .expect("console title")
            .contains("Console ready")
    );
}

#[test]
fn dropdown_and_context_menu_share_the_active_document() {
    let html = r#"<!doctype html><title>Choices</title>
        <select style="position:absolute;left:20px;top:20px;width:160px;height:36px"
                onchange="document.title = this.value">
            <option>One</option><option disabled>Two</option><option>Three</option>
        </select>"#;
    let encoded: String = url::form_urlencoded::byte_serialize(html.as_bytes()).collect();
    capture(
        &format!("data:text/html,{}", encoded.replace('+', "%20")),
        "rune-popups.json",
    );
}
