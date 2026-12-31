//! Storage, Cache, and Files tab renderers inside the Rune DevTools console drawer.

use rune::{Color, El, col, el, row};
use verve_browser::shell::{
    browsing_data::Data as ClearData,
    console::{FilesSection, StorageSection},
    console_inspect::{
        CookieRow, DiskFileRow, ExtCacheRow, ExtFileRow, ExtStorageRow, FilePreview,
        HTTP_DISK_CACHE_CAP, HTTP_MEMORY_CACHE_CAP, KvRow, PageResourceRow, format_bytes,
    },
};

use super::super::view::label;
use super::view::{
    AMBER, BAR_COLOR, BG, BLUE, BORDER, FG, GREEN, LINE, MUTED, ROSE, SUBBAR, SUBBAR_COLOR, chip,
};
use super::{Browser, Console};

const ROW_H: f32 = 22.;
const CARD_BG: u32 = 0x1b2029;

fn badge(text: &str, bg: u32, fg: u32) -> El {
    row()
        .center_y()
        .px(5.)
        .h(16.)
        .radius(3.)
        .fill(Color::srgb(bg))
        .child(label(text, 9.5, 600., fg))
}

fn action_btn(key: &str, title: &str, bg: u32, fg: u32) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(title.to_owned())
        .center_y()
        .h(20.)
        .px(7.)
        .radius(4.)
        .shrink()
        .fill(Color::srgb(bg))
        .hover(Color::srgb(0x334155))
        .preserve_focus_on_press(true)
        .child(label(title, 10.5, 600., fg))
}

fn empty_hint(msg: &str) -> El {
    row()
        .key("devtools-empty-hint")
        .w_full()
        .px(10.)
        .pt(12.)
        .child(label(msg, 12., 400., MUTED))
}

fn apply_scroll(scroll: &mut usize, wheel: &mut f32, dy: f32, max_scroll: usize) {
    *wheel += dy;
    let delta = (*wheel / ROW_H).trunc() as isize;
    *wheel %= ROW_H;
    // Wheel up/down moves viewport window smoothly over the row table.
    *scroll = scroll.saturating_add_signed(-delta).min(max_scroll);
}

// ---------------------------------------------------------------------------
// Storage Tab
// ---------------------------------------------------------------------------

pub(super) fn storage_panel(c: &Console, height: f32, width: f32) -> El {
    let list_h = (height - SUBBAR - 22.).max(0.);
    col()
        .key("devtools-storage-panel")
        .w_full()
        .h(height)
        .child(storage_toolbar(c, width))
        .child(storage_table_header(c.state.storage_section))
        .child(storage_rows(c, list_h))
}

fn storage_toolbar(c: &Console, width: f32) -> El {
    let st = &c.storage;
    let mut bar = row()
        .w_full()
        .h(SUBBAR)
        .px(8.)
        .center_y()
        .gap(4.)
        .fill(Color::srgb(SUBBAR_COLOR));
    for sec in StorageSection::ALL {
        let count = match sec {
            StorageSection::Cookies => st.cookies.len(),
            StorageSection::LocalStorage => st.local_storage.len(),
            StorageSection::SessionStorage => st.session_storage.len(),
            StorageSection::IndexedDb => st.indexed_db.len(),
            StorageSection::Extensions => st.extensions.len(),
        };
        let title = format!("{} ({count})", sec.label());
        bar = bar.child(
            chip(
                &format!("devtools-storage-{}", sec.label()),
                &title,
                c.state.storage_section == sec,
            )
            .on_press(move |b: &mut Browser| b.select_storage_section(sec)),
        );
    }
    bar = bar.child(el().grow(1.));
    if width >= 720. && !st.origin.is_empty() {
        bar = bar.child(label(&st.origin, 10.5, 400., MUTED).max_w(210.));
    }
    bar.child(
        action_btn("devtools-btn-clear-site", "Clear Site Data", 0x3b1d24, ROSE)
            .on_press(|b: &mut Browser| b.clear_console_data(ClearData::Site)),
    )
}

fn storage_table_header(section: StorageSection) -> El {
    let (c1, c2, c3) = match section {
        StorageSection::Cookies => ("Name", "Value", "Domain · Flags"),
        StorageSection::LocalStorage | StorageSection::SessionStorage => ("Key", "Value", "Size"),
        StorageSection::IndexedDb => ("Database", "Origin", "Version"),
        StorageSection::Extensions => ("Extension", "Areas (local / sync / session)", "Size"),
    };
    row()
        .w_full()
        .h(22.)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(0x161a21))
        .child(label(c1, 10.5, 600., MUTED).w(190.))
        .child(label(c2, 10.5, 600., MUTED).min_w(0.).grow(1.))
        .child(label(c3, 10.5, 600., MUTED).w(210.))
}

fn storage_rows(c: &Console, height: f32) -> El {
    let visible = (height / ROW_H).floor().max(1.) as usize;
    let total = match c.state.storage_section {
        StorageSection::Cookies => c.storage.cookies.len(),
        StorageSection::LocalStorage => c.storage.local_storage.len(),
        StorageSection::SessionStorage => c.storage.session_storage.len(),
        StorageSection::IndexedDb => c.storage.indexed_db.len(),
        StorageSection::Extensions => c.storage.extensions.len(),
    };
    let max_scroll = total.saturating_sub(visible);
    let offset = c.storage_scroll.min(max_scroll);

    let mut list = col()
        .key("devtools-storage-list")
        .w_full()
        .h(height)
        .clip_y()
        .on_wheel(move |s: &mut Browser, e, tx| {
            if !e.cancelled {
                let c = &mut s.console;
                apply_scroll(&mut c.storage_scroll, &mut c.tab_wheel, e.dy, max_scroll);
                tx.instant();
            }
            true
        });

    if total == 0 {
        let msg = match c.state.storage_section {
            StorageSection::Cookies => "No cookies stored in the active profile.",
            StorageSection::LocalStorage => "No localStorage keys on the active page.",
            StorageSection::SessionStorage => "No sessionStorage keys on the active page.",
            StorageSection::IndexedDb => "No IndexedDB databases reported for the active origin.",
            StorageSection::Extensions => "No Chrome extensions installed.",
        };
        return list.child(empty_hint(msg));
    }

    match c.state.storage_section {
        StorageSection::Cookies => {
            for (i, row_data) in c
                .storage
                .cookies
                .iter()
                .skip(offset)
                .take(visible)
                .enumerate()
            {
                list = list.child(cookie_row(offset + i, row_data));
            }
        }
        StorageSection::LocalStorage => {
            for (i, kv) in c
                .storage
                .local_storage
                .iter()
                .skip(offset)
                .take(visible)
                .enumerate()
            {
                list = list.child(kv_row(offset + i, kv, false));
            }
        }
        StorageSection::SessionStorage => {
            for (i, kv) in c
                .storage
                .session_storage
                .iter()
                .skip(offset)
                .take(visible)
                .enumerate()
            {
                list = list.child(kv_row(offset + i, kv, true));
            }
        }
        StorageSection::IndexedDb => {
            for (i, db) in c
                .storage
                .indexed_db
                .iter()
                .skip(offset)
                .take(visible)
                .enumerate()
            {
                list = list.child(
                    row()
                        .key(format!("devtools-idb-row-{}", offset + i))
                        .w_full()
                        .h(ROW_H)
                        .px(10.)
                        .center_y()
                        .gap(8.)
                        .child(label(&db.name, 11.5, 500., FG).w(190.))
                        .child(label(&db.origin, 11., 400., MUTED).min_w(0.).grow(1.))
                        .child(label(format!("v{}", db.version), 11., 500., BLUE).w(210.)),
                );
            }
        }
        StorageSection::Extensions => {
            for (i, ext) in c
                .storage
                .extensions
                .iter()
                .skip(offset)
                .take(visible)
                .enumerate()
            {
                list = list.child(ext_storage_row(offset + i, ext));
            }
        }
    }
    list
}

fn cookie_row(idx: usize, item: &CookieRow) -> El {
    let mut flags = Vec::new();
    if item.secure {
        flags.push("Secure");
    }
    if item.http_only {
        flags.push("HttpOnly");
    }
    if !item.same_site.is_empty() && item.same_site != "unspecified" {
        flags.push(item.same_site.as_str());
    }
    let meta = if flags.is_empty() {
        format!("{}{}", item.domain, item.path)
    } else {
        format!("{}{} · {}", item.domain, item.path, flags.join(" "))
    };
    let del_url = item.url.clone();
    let del_name = item.name.clone();
    let row_bg = if idx.is_multiple_of(2) { BG } else { 0x171b22 };
    row()
        .key(format!("devtools-cookie-row-{idx}"))
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(
            row()
                .w(190.)
                .center_y()
                .gap(5.)
                .child(
                    el().size(6., 6.)
                        .radius(3.)
                        .fill(Color::srgb(if item.matches_active {
                            GREEN
                        } else {
                            BORDER
                        })),
                )
                .child(label(&item.name, 11.5, 500., FG).min_w(0.).grow(1.)),
        )
        .child(label(&item.value, 11., 400., BLUE).min_w(0.).grow(1.))
        .child(label(meta, 10.5, 400., MUTED).w(176.))
        .child(
            action_btn(&format!("devtools-del-cookie-{idx}"), "×", BAR_COLOR, MUTED).on_press(
                move |b: &mut Browser| b.remove_console_cookie(del_url.clone(), del_name.clone()),
            ),
        )
}

fn kv_row(idx: usize, item: &KvRow, is_session: bool) -> El {
    let del_key = item.key.clone();
    let row_bg = if idx.is_multiple_of(2) { BG } else { 0x171b22 };
    row()
        .key(format!(
            "devtools-kv-row-{}-{idx}",
            if is_session { "s" } else { "l" }
        ))
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(label(&item.key, 11.5, 500., FG).w(190.))
        .child(label(&item.value, 11., 400., BLUE).min_w(0.).grow(1.))
        .child(label(format_bytes(item.bytes as u64), 10.5, 400., MUTED).w(176.))
        .child(
            action_btn(&format!("devtools-del-kv-{idx}"), "×", BAR_COLOR, MUTED).on_press(
                move |b: &mut Browser| b.remove_console_storage_key(is_session, del_key.clone()),
            ),
        )
}

fn ext_storage_row(idx: usize, item: &ExtStorageRow) -> El {
    let ext_id = item.id.clone();
    let areas = format!(
        "local: {} · sync: {} · session: {}",
        item.local_keys, item.sync_keys, item.session_keys
    );
    let row_bg = if idx.is_multiple_of(2) { BG } else { 0x171b22 };
    row()
        .key(format!("devtools-ext-storage-row-{idx}"))
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(label(&item.name, 11.5, 500., FG).w(190.))
        .child(label(areas, 11., 400., MUTED).min_w(0.).grow(1.))
        .child(label(format_bytes(item.bytes), 11., 500., GREEN).w(150.))
        .child(
            action_btn(&format!("devtools-clear-ext-{idx}"), "Clear", 0x262d3a, FG)
                .on_press(move |b: &mut Browser| b.clear_extension_storage(ext_id.clone())),
        )
}

// ---------------------------------------------------------------------------
// Cache Tab
// ---------------------------------------------------------------------------

pub(super) fn cache_panel(c: &Console, height: f32, width: f32) -> El {
    let cards_h = 56.;
    let list_h = (height - SUBBAR - cards_h).max(0.);
    col()
        .key("devtools-cache-panel")
        .w_full()
        .h(height)
        .child(cache_toolbar(c))
        .child(cache_cards(c, width))
        .child(cache_list(c, list_h))
}

fn cache_toolbar(c: &Console) -> El {
    let busy = c.action_pending.is_some();
    let mut bar = row()
        .w_full()
        .h(SUBBAR)
        .px(8.)
        .center_y()
        .gap(6.)
        .fill(Color::srgb(SUBBAR_COLOR))
        .child(label("Runtime Caches & Extension Memory", 11., 600., FG))
        .child(el().grow(1.));
    if busy {
        bar = bar.child(label("Working...", 10.5, 500., AMBER));
    }
    bar.child(
        action_btn("devtools-btn-compact-ext", "Compact Ext GC", 0x1b2a3d, BLUE)
            .on_press(Browser::compact_console_extensions),
    )
    .child(
        action_btn("devtools-btn-suspend-ext", "Suspend Idle", 0x242b36, FG)
            .on_press(Browser::suspend_console_extensions),
    )
    .child(
        action_btn(
            "devtools-btn-clear-cache",
            "Clear Web Cache",
            0x3b1d24,
            ROSE,
        )
        .on_press(|b: &mut Browser| b.clear_console_data(ClearData::Cache)),
    )
}

fn metric_card(title: &str, primary: String, sub: String, accent: u32) -> El {
    col()
        .grow(1.)
        .min_w(0.)
        .h(46.)
        .px(9.)
        .py(5.)
        .radius(6.)
        .border(1., Color::srgb(BORDER))
        .fill(Color::srgb(CARD_BG))
        .child(label(title, 10., 500., MUTED))
        .child(label(primary, 12.5, 600., accent))
        .child(label(sub, 9.5, 400., MUTED))
}

fn cache_cards(c: &Console, width: f32) -> El {
    let ca = &c.cache;
    let proc_str = ca
        .process_private_mb
        .map_or_else(|| "N/A".to_owned(), |mb| format!("{mb:.1} MB"));
    let ext_total: u64 = ca.extensions.iter().map(|e| e.total_bytes).sum();
    let active_ext = ca.extensions.iter().filter(|e| !e.suspended).count();
    let http_sub = format!(
        "{} files · {} RAM cap",
        ca.http_disk_files,
        format_bytes(HTTP_MEMORY_CACHE_CAP)
    );
    let mut grid = row()
        .w_full()
        .h(56.)
        .px(8.)
        .py(5.)
        .gap(6.)
        .child(metric_card(
            "Process Private RAM",
            proc_str,
            "Host browser process".to_owned(),
            BLUE,
        ))
        .child(metric_card(
            "HTTP Disk Cache",
            format!(
                "{} / {}",
                format_bytes(ca.http_disk_bytes),
                format_bytes(HTTP_DISK_CACHE_CAP)
            ),
            http_sub,
            GREEN,
        ))
        .child(metric_card(
            "JS Code Cache",
            format_bytes(ca.code_cache_bytes),
            format!("{} compiled packs", ca.code_cache_files),
            AMBER,
        ));
    if width >= 580. {
        grid = grid.child(metric_card(
            "Extensions Memory",
            format_bytes(ext_total),
            format!("{active_ext}/{} workers active", ca.extensions.len()),
            if ext_total > 0 { GREEN } else { MUTED },
        ));
    }
    grid
}

fn cache_list(c: &Console, height: f32) -> El {
    let ca = &c.cache;
    let ext_len = ca.extensions.len();
    let total = ext_len + ca.top_files.len();
    let visible = (height / ROW_H).floor().max(1.) as usize;
    let max_scroll = total.saturating_sub(visible);
    let offset = c.cache_scroll.min(max_scroll);

    let mut list = col()
        .key("devtools-cache-list")
        .w_full()
        .h(height)
        .clip_y()
        .on_wheel(move |s: &mut Browser, e, tx| {
            if !e.cancelled {
                let c = &mut s.console;
                apply_scroll(&mut c.cache_scroll, &mut c.tab_wheel, e.dy, max_scroll);
                tx.instant();
            }
            true
        });

    if total == 0 {
        return list.child(empty_hint(
            "No cached disk entries or active extensions yet. Browse a page or load an extension.",
        ));
    }

    for idx in offset..(offset + visible).min(total) {
        if idx < ext_len {
            list = list.child(ext_cache_row(idx, &ca.extensions[idx]));
        } else {
            let file_idx = idx - ext_len;
            list = list.child(disk_cache_row(idx, &ca.top_files[file_idx]));
        }
    }
    list
}

fn ext_cache_row(idx: usize, ext: &ExtCacheRow) -> El {
    let ratio = if ext.limit_bytes > 0 {
        (ext.total_bytes as f32 / ext.limit_bytes as f32).clamp(0., 1.)
    } else {
        0.
    };
    let bar_color = if ratio >= 0.85 {
        ROSE
    } else if ratio >= 0.65 {
        AMBER
    } else {
        GREEN
    };
    let status = if ext.suspended {
        badge("IDLE", 0x242b36, MUTED)
    } else {
        badge("EXT", 0x183329, GREEN)
    };
    let detail = format!(
        "worker {} · dnr {} · storage {}",
        format_bytes(ext.worker_rss_bytes),
        format_bytes(ext.dnr_bytes),
        format_bytes(ext.storage_bytes)
    );
    let usage = format!(
        "{} / {}",
        format_bytes(ext.total_bytes),
        format_bytes(ext.limit_bytes)
    );
    let row_bg = if idx.is_multiple_of(2) { BG } else { 0x171b22 };
    row()
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(status)
        .child(label(format!("{} v{}", ext.name, ext.version), 11.5, 500., FG).w(170.))
        .child(
            row()
                .w(76.)
                .h(6.)
                .radius(3.)
                .fill(Color::srgb(BORDER))
                .child(
                    el().h_full()
                        .grow(ratio.max(0.02))
                        .fill(Color::srgb(bar_color)),
                )
                .child(el().h_full().grow((1. - ratio).max(0.))),
        )
        .child(label(usage, 11., 600., bar_color).w(118.))
        .child(label(detail, 10.5, 400., MUTED).min_w(0.).grow(1.))
}

fn disk_cache_row(idx: usize, file: &DiskFileRow) -> El {
    let (bg, fg) = if file.category == "HTTP" {
        (0x1b2a3d, BLUE)
    } else {
        (0x3b2d18, AMBER)
    };
    let row_bg = if idx.is_multiple_of(2) { BG } else { 0x171b22 };
    row()
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(badge(file.category, bg, fg))
        .child(label(&file.name, 11., 400., FG).min_w(0.).grow(1.))
        .child(label(format_bytes(file.bytes), 11., 500., MUTED).w(80.))
}

// ---------------------------------------------------------------------------
// Files Tab
// ---------------------------------------------------------------------------

pub(super) fn files_panel(c: &Console, height: f32, width: f32) -> El {
    let body_h = (height - SUBBAR).max(0.);
    col()
        .key("devtools-files-panel")
        .w_full()
        .h(height)
        .child(files_toolbar(c, width))
        .child(files_body(c, body_h, width))
}

fn files_toolbar(c: &Console, width: f32) -> El {
    let fi = &c.files;
    let mut bar = row()
        .w_full()
        .h(SUBBAR)
        .px(8.)
        .center_y()
        .gap(4.)
        .fill(Color::srgb(SUBBAR_COLOR));
    for sec in FilesSection::ALL {
        let count = match sec {
            FilesSection::PageResources => fi.page_resources.len(),
            FilesSection::ExtensionFiles => fi.extension_files.len(),
            FilesSection::BrowserPaths => fi.browser_paths.len(),
        };
        let title = format!("{} ({count})", sec.label());
        bar = bar.child(
            chip(
                &format!("devtools-files-{}", sec.label()),
                &title,
                c.state.files_section == sec,
            )
            .on_press(move |b: &mut Browser| b.select_files_section(sec)),
        );
    }
    bar = bar.child(el().grow(1.));
    if width >= 540. && fi.html_bytes > 0 {
        bar = bar.child(label(
            format!("DOM HTML {}", format_bytes(fi.html_bytes as u64)),
            10.5,
            500.,
            MUTED,
        ));
    }
    bar
}

fn files_body(c: &Console, height: f32, width: f32) -> El {
    let show_preview = c.state.files_section == FilesSection::ExtensionFiles
        && c.files.preview.is_some()
        && width >= 640.;
    if show_preview && let Some(preview) = &c.files.preview {
        return row()
            .w_full()
            .h(height)
            .child(files_list(c, height, width * 0.48))
            .child(el().w(1.).h_full().fill(Color::srgb(BORDER)))
            .child(file_preview_pane(c, preview, height));
    }
    files_list(c, height, width)
}

fn files_list(c: &Console, height: f32, width: f32) -> El {
    let visible = (height / ROW_H).floor().max(1.) as usize;
    let total = match c.state.files_section {
        FilesSection::PageResources => c.files.page_resources.len(),
        FilesSection::ExtensionFiles => c.files.extension_files.len(),
        FilesSection::BrowserPaths => c.files.browser_paths.len(),
    };
    let max_scroll = total.saturating_sub(visible);
    let offset = c.files_scroll.min(max_scroll);

    let mut list = col()
        .key("devtools-files-list")
        .w(width)
        .h(height)
        .clip_y()
        .on_wheel(move |s: &mut Browser, e, tx| {
            if !e.cancelled {
                let c = &mut s.console;
                apply_scroll(&mut c.files_scroll, &mut c.tab_wheel, e.dy, max_scroll);
                tx.instant();
            }
            true
        });

    if total == 0 {
        let msg = match c.state.files_section {
            FilesSection::PageResources => "No resources inspected on the current page.",
            FilesSection::ExtensionFiles => {
                "No Chrome extension files loaded. Load an extension to inspect its VFS package."
            }
            FilesSection::BrowserPaths => "No workspace directories configured.",
        };
        return list.child(empty_hint(msg));
    }

    match c.state.files_section {
        FilesSection::PageResources => {
            for (i, res) in c
                .files
                .page_resources
                .iter()
                .skip(offset)
                .take(visible)
                .enumerate()
            {
                list = list.child(page_resource_row(offset + i, res));
            }
        }
        FilesSection::ExtensionFiles => {
            for (i, file) in c
                .files
                .extension_files
                .iter()
                .skip(offset)
                .take(visible)
                .enumerate()
            {
                list = list.child(ext_file_row(offset + i, file));
            }
        }
        FilesSection::BrowserPaths => {
            for (i, p) in c
                .files
                .browser_paths
                .iter()
                .skip(offset)
                .take(visible)
                .enumerate()
            {
                let row_bg = if (offset + i) % 2 == 0 { BG } else { 0x171b22 };
                let stat = if p.exists {
                    format!("{} files · {}", p.files, format_bytes(p.bytes))
                } else {
                    "not created".to_owned()
                };
                list = list.child(
                    row()
                        .w_full()
                        .h(ROW_H)
                        .px(10.)
                        .center_y()
                        .gap(8.)
                        .fill(Color::srgb(row_bg))
                        .child(badge(p.label, 0x242b36, BLUE))
                        .child(label(&p.path, 11., 400., FG).min_w(0.).grow(1.))
                        .child(label(stat, 10.5, 400., MUTED).w(150.)),
                );
            }
        }
    }
    list
}

fn page_resource_row(idx: usize, res: &PageResourceRow) -> El {
    let (bg, fg) = match res.kind.as_str() {
        "DOC" => (0x1b2a3d, BLUE),
        "CSS" | "STYLE" => (0x241d3b, 0xc4b5fd),
        "EXT" => (0x183329, GREEN),
        "JS" => (0x3b2d18, AMBER),
        "IMG" => (0x1b3330, 0x5eead4),
        _ => (0x242b36, MUTED),
    };
    let size = if res.bytes > 0 {
        format_bytes(res.bytes as u64)
    } else {
        "—".to_owned()
    };
    let row_bg = if idx.is_multiple_of(2) { BG } else { 0x171b22 };
    row()
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(badge(&res.kind, bg, fg))
        .child(label(&res.name, 11.5, 400., FG).min_w(0.).grow(1.))
        .child(label(&res.detail, 10.5, 400., MUTED).max_w(180.))
        .child(label(size, 10.5, 500., MUTED).w(66.))
}

fn ext_file_row(idx: usize, file: &ExtFileRow) -> El {
    let ext_id = file.extension_id.clone();
    let rel_path = file.rel_path.clone();
    let row_bg = if idx.is_multiple_of(2) { BG } else { 0x171b22 };
    row()
        .key(format!("devtools-ext-file-{idx}"))
        .role("button")
        .label(file.rel_path.clone())
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .hover(Color::srgb(0x252d3b))
        .preserve_focus_on_press(true)
        .on_press(move |b: &mut Browser| {
            b.preview_console_extension_file(ext_id.clone(), rel_path.clone());
        })
        .child(badge(&file.extension_name, 0x183329, GREEN))
        .child(label(&file.rel_path, 11.5, 400., FG).min_w(0.).grow(1.))
        .child(label(format_bytes(file.bytes), 10.5, 400., MUTED).w(68.))
}

fn file_preview_pane(c: &Console, preview: &FilePreview, height: f32) -> El {
    let content_h = (height - 24.).max(0.);
    let visible = (content_h / LINE).floor().max(1.) as usize;
    let max_scroll = preview.lines.len().saturating_sub(visible);
    let offset = c.preview_scroll.min(max_scroll);

    let header = row()
        .w_full()
        .h(24.)
        .px(8.)
        .center_y()
        .gap(6.)
        .fill(Color::srgb(0x1a1f28))
        .child(label(&preview.title, 11., 600., BLUE).min_w(0.).grow(1.))
        .child(label(format_bytes(preview.bytes), 10., 400., MUTED))
        .child(
            action_btn("devtools-preview-close", "×", BAR_COLOR, MUTED)
                .on_press(Browser::close_console_file_preview),
        );

    let mut body = col()
        .key("devtools-file-preview")
        .w_full()
        .h(content_h)
        .px(8.)
        .py(3.)
        .clip_y()
        .on_wheel(move |s: &mut Browser, e, tx| {
            if !e.cancelled {
                let c = &mut s.console;
                apply_scroll(&mut c.preview_scroll, &mut c.tab_wheel, e.dy, max_scroll);
                tx.instant();
            }
            true
        });

    for (i, line_text) in preview.lines.iter().skip(offset).take(visible).enumerate() {
        body = body.child(
            row()
                .w_full()
                .h(LINE)
                .center_y()
                .gap(8.)
                .child(label(format!("{:>3}", offset + i + 1), 10., 400., MUTED).w(24.))
                .child(label(line_text, 11., 400., FG).min_w(0.).grow(1.)),
        );
    }
    col().grow(1.).min_w(0.).h(height).child(header).child(body)
}
