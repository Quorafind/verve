//! DevTools **Storage**, **Cache**, and **Files** tab views with modern dark-studio polish,
//! monospace alignment, value detail strip, KPI progress cards, and syntax-tinted source preview.

use rune::{Color, Cursor, El, col, el, row};
use verve_browser::shell::{
    browsing_data::Data as ClearData,
    console::{FilesSection, StorageSection},
    console_inspect::{
        CookieRow, DiskFileRow, ExtCacheRow, ExtFileRow, ExtStorageRow, FilePreview,
        HTTP_DISK_CACHE_CAP, HTTP_MEMORY_CACHE_CAP, KvRow, PageResourceRow, format_bytes,
    },
    icons::ChromeIcon as Icon,
};

use super::super::icons::icon;
use super::super::view::label;
use super::view::{
    AMBER, BG, BG_ALT, BLUE, BORDER, BORDER_SUBTLE, CARD_BG, CYAN, DIM, FG, GREEN, HOVER_BG, MUTED,
    PURPLE, ROSE, SELECT_BG, SUBBAR, SUBBAR_COLOR, chip, divider, mono,
};
use super::{Browser, Console};

pub(super) const ROW_H: f32 = 24.;

pub(super) fn badge(text: &str, bg: u32, fg: u32) -> El {
    row()
        .h(17.)
        .px(5.)
        .center_y()
        .radius(4.)
        .shrink()
        .fill(Color::srgb(bg))
        .child(mono(text, 9.5, 600., fg))
}

pub(super) fn action_btn(key: &str, title: &str, bg: u32, fg: u32) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(title.to_owned())
        .h(22.)
        .px(8.)
        .center_y()
        .radius(5.)
        .shrink()
        .cursor(Cursor::Pointer)
        .border(1., Color::srgb(BORDER))
        .fill(Color::srgb(bg))
        .hover(Color::srgb(HOVER_BG))
        .preserve_focus_on_press(true)
        .child(label(title, 10.5, 600., fg))
}

pub(super) fn empty_hint(msg: &str) -> El {
    row()
        .key("devtools-empty-hint")
        .w_full()
        .px(12.)
        .pt(14.)
        .center_y()
        .gap(7.)
        .child(icon(Icon::Search, 12.5, Color::srgb(DIM)))
        .child(mono(msg, 11.5, 400., MUTED))
}

pub(super) fn apply_scroll(scroll: &mut usize, wheel: &mut f32, dy: f32, max_scroll: usize) {
    *wheel += dy;
    let delta = (*wheel / ROW_H).trunc() as isize;
    *wheel %= ROW_H;
    *scroll = scroll.saturating_add_signed(-delta).min(max_scroll);
}

// ---------------------------------------------------------------------------
// Storage Tab
// ---------------------------------------------------------------------------

pub(super) fn storage_panel(c: &Console, height: f32, width: f32) -> El {
    let detail_h = if c.selected_storage.is_some() {
        46.
    } else {
        0.
    };
    let list_h = (height - SUBBAR - 1. - 22. - detail_h).max(0.);
    let mut panel = col()
        .key("devtools-storage-panel")
        .w_full()
        .h(height)
        .child(storage_toolbar(c, width))
        .child(divider())
        .child(storage_table_header(c.state.storage_section, width))
        .child(storage_rows(c, list_h, width));
    if let Some((title, value)) = &c.selected_storage {
        panel = panel
            .child(divider())
            .child(storage_detail_bar(title, value, detail_h - 1.));
    }
    panel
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
        let name = if width < 560. {
            match sec {
                StorageSection::Cookies => "Cookies",
                StorageSection::LocalStorage => "local",
                StorageSection::SessionStorage => "session",
                StorageSection::IndexedDb => "IDB",
                StorageSection::Extensions => "Ext",
            }
        } else {
            sec.label()
        };
        let title = if width < 440. {
            name.to_owned()
        } else {
            format!("{name} ({count})")
        };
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
    if width >= 740. && !st.origin.is_empty() {
        bar = bar.child(mono(&st.origin, 10., 400., DIM).max_w(210.));
    }
    bar.child(
        action_btn(
            "devtools-btn-clear-site",
            if width < 520. {
                "Clear"
            } else {
                "Clear Site Data"
            },
            0x3b1d24,
            ROSE,
        )
        .on_press(|b: &mut Browser| b.clear_console_data(ClearData::Site)),
    )
}

fn storage_cols(width: f32) -> (f32, f32) {
    if width < 520. {
        (112., 88.)
    } else {
        (196., 176.)
    }
}

fn storage_table_header(section: StorageSection, width: f32) -> El {
    let (c1, c2, c3) = match section {
        StorageSection::Cookies => ("Name", "Value", "Domain · Flags"),
        StorageSection::LocalStorage | StorageSection::SessionStorage => ("Key", "Value", "Size"),
        StorageSection::IndexedDb => ("Database", "Origin", "Version"),
        StorageSection::Extensions => ("Extension", "Areas (keys)", "Estimated Size"),
    };
    let (w1, w3) = storage_cols(width);
    row()
        .w_full()
        .h(22.)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(0x131822))
        .child(label(c1, 10., 600., DIM).w(w1))
        .child(label(c2, 10., 600., DIM).min_w(0.).grow(1.))
        .child(label(c3, 10., 600., DIM).w(w3 + 34.))
}

fn storage_rows(c: &Console, height: f32, width: f32) -> El {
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

    let list = col()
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

    list.children(storage_section_children(c, offset, visible, width))
}

fn storage_section_children(c: &Console, offset: usize, visible: usize, width: f32) -> Vec<El> {
    let sel = c.selected_storage.as_ref().map(|(k, _)| k.as_str());
    let (w1, w3) = storage_cols(width);
    let slice = |len: usize| offset.min(len)..(offset + visible).min(len);
    match c.state.storage_section {
        StorageSection::Cookies => c.storage.cookies[slice(c.storage.cookies.len())]
            .iter()
            .enumerate()
            .map(|(i, item)| cookie_row(offset + i, item, sel == Some(item.name.as_str()), w1, w3))
            .collect(),
        StorageSection::LocalStorage => c.storage.local_storage
            [slice(c.storage.local_storage.len())]
        .iter()
        .enumerate()
        .map(|(i, kv)| kv_row(offset + i, kv, false, sel == Some(kv.key.as_str()), w1, w3))
        .collect(),
        StorageSection::SessionStorage => c.storage.session_storage
            [slice(c.storage.session_storage.len())]
        .iter()
        .enumerate()
        .map(|(i, kv)| kv_row(offset + i, kv, true, sel == Some(kv.key.as_str()), w1, w3))
        .collect(),
        StorageSection::IndexedDb => c.storage.indexed_db[slice(c.storage.indexed_db.len())]
            .iter()
            .enumerate()
            .map(|(i, db)| idb_row(offset + i, &db.name, &db.origin, db.version, w1, w3))
            .collect(),
        StorageSection::Extensions => c.storage.extensions[slice(c.storage.extensions.len())]
            .iter()
            .enumerate()
            .map(|(i, ext)| ext_storage_row(offset + i, ext, w1, w3))
            .collect(),
    }
}

fn idb_row(idx: usize, name: &str, origin: &str, version: u64, w1: f32, w3: f32) -> El {
    row()
        .key(format!("devtools-idb-row-{idx}"))
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .child(mono(name, 11.5, 500., FG).w(w1))
        .child(mono(origin, 11., 400., MUTED).min_w(0.).grow(1.))
        .child(mono(format!("v{version}"), 11., 500., BLUE).w(w3 + 34.))
}

fn cookie_row(idx: usize, item: &CookieRow, selected: bool, w1: f32, w3: f32) -> El {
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
    let sel_name = item.name.clone();
    let sel_val = item.value.clone();
    let row_bg = if selected {
        SELECT_BG
    } else if idx.is_multiple_of(2) {
        BG
    } else {
        BG_ALT
    };
    row()
        .key(format!("devtools-cookie-row-{idx}"))
        .role("button")
        .label(item.name.clone())
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .cursor(Cursor::Pointer)
        .fill(Color::srgb(row_bg))
        .hover(Color::srgb(if selected { SELECT_BG } else { HOVER_BG }))
        .preserve_focus_on_press(true)
        .on_press(move |b: &mut Browser| {
            b.select_console_storage_detail(sel_name.clone(), sel_val.clone())
        })
        .child(
            row()
                .w(w1)
                .center_y()
                .gap(6.)
                .child(
                    el().size(6., 6.)
                        .radius(3.)
                        .fill(Color::srgb(if item.matches_active {
                            GREEN
                        } else {
                            BORDER
                        })),
                )
                .child(mono(&item.name, 11.5, 500., FG).min_w(0.).grow(1.)),
        )
        .child(mono(&item.value, 11., 400., CYAN).min_w(0.).grow(1.))
        .child(mono(meta, 10.5, 400., MUTED).w(w3))
        .child(
            action_btn(&format!("devtools-del-cookie-{idx}"), "×", 0x1a202c, MUTED).on_press(
                move |b: &mut Browser| b.remove_console_cookie(del_url.clone(), del_name.clone()),
            ),
        )
}

fn kv_row(idx: usize, item: &KvRow, is_session: bool, selected: bool, w1: f32, w3: f32) -> El {
    let del_key = item.key.clone();
    let sel_key = item.key.clone();
    let sel_val = item.value.clone();
    let row_bg = if selected {
        SELECT_BG
    } else if idx.is_multiple_of(2) {
        BG
    } else {
        BG_ALT
    };
    row()
        .key(format!(
            "devtools-kv-row-{}-{idx}",
            if is_session { "s" } else { "l" }
        ))
        .role("button")
        .label(item.key.clone())
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .cursor(Cursor::Pointer)
        .fill(Color::srgb(row_bg))
        .hover(Color::srgb(if selected { SELECT_BG } else { HOVER_BG }))
        .preserve_focus_on_press(true)
        .on_press(move |b: &mut Browser| {
            b.select_console_storage_detail(sel_key.clone(), sel_val.clone())
        })
        .child(mono(&item.key, 11.5, 500., FG).w(w1))
        .child(mono(&item.value, 11., 400., CYAN).min_w(0.).grow(1.))
        .child(mono(format_bytes(item.bytes as u64), 10.5, 400., MUTED).w(w3))
        .child(
            action_btn(&format!("devtools-del-kv-{idx}"), "×", 0x1a202c, MUTED).on_press(
                move |b: &mut Browser| b.remove_console_storage_key(is_session, del_key.clone()),
            ),
        )
}

fn ext_storage_row(idx: usize, item: &ExtStorageRow, w1: f32, w3: f32) -> El {
    let ext_id = item.id.clone();
    let areas = format!(
        "local: {} · sync: {} · session: {}",
        item.local_keys, item.sync_keys, item.session_keys
    );
    let row_bg = if idx.is_multiple_of(2) { BG } else { BG_ALT };
    row()
        .key(format!("devtools-ext-storage-row-{idx}"))
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(label(&item.name, 11.5, 500., FG).w(w1))
        .child(mono(areas, 11., 400., MUTED).min_w(0.).grow(1.))
        .child(mono(format_bytes(item.bytes), 11., 500., GREEN).w(w3.min(150.)))
        .child(
            action_btn(&format!("devtools-clear-ext-{idx}"), "Clear", 0x1e2533, FG)
                .on_press(move |b: &mut Browser| b.clear_extension_storage(ext_id.clone())),
        )
}

fn storage_detail_bar(title: &str, value: &str, height: f32) -> El {
    let copy_val = value.to_owned();
    row()
        .key("devtools-storage-detail")
        .w_full()
        .h(height)
        .px(10.)
        .center_y()
        .gap(10.)
        .fill(Color::srgb(CARD_BG))
        .child(badge(title, 0x1b2b44, BLUE))
        .child(mono(value, 11., 400., FG).min_w(0.).grow(1.))
        .child(
            action_btn("devtools-storage-copy-val", "Copy Value", 0x1e2533, FG).on_press(
                move |b: &mut Browser| b.copy_console_text(copy_val.clone(), "storage value"),
            ),
        )
        .child(
            action_btn("devtools-storage-close-val", "×", 0x1a202c, MUTED)
                .on_press(Browser::clear_console_storage_detail),
        )
}

// ---------------------------------------------------------------------------
// Cache Tab
// ---------------------------------------------------------------------------

pub(super) fn cache_panel(c: &Console, height: f32, width: f32) -> El {
    let cards_h = 68.;
    let list_h = (height - SUBBAR - 1. - cards_h).max(0.);
    col()
        .key("devtools-cache-panel")
        .w_full()
        .h(height)
        .child(cache_toolbar(c))
        .child(divider())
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
        .child(icon(Icon::Clock, 11.5, Color::srgb(BLUE)))
        .child(label("Runtime Caches & Extension Memory", 11., 600., FG))
        .child(el().grow(1.));
    if busy {
        bar = bar.child(mono("Working…", 10.5, 500., AMBER));
    }
    bar.child(
        action_btn("devtools-btn-compact-ext", "Compact Ext GC", 0x1b2b44, BLUE)
            .on_press(Browser::compact_console_extensions),
    )
    .child(
        action_btn("devtools-btn-suspend-ext", "Suspend Idle", 0x1e2533, FG)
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

fn metric_card(title: &str, primary: String, sub: String, accent: u32, ratio: Option<f32>) -> El {
    let mut card = col()
        .grow(1.)
        .min_w(0.)
        .h(56.)
        .radius(7.)
        .clip_rounded(7.)
        .border(1., Color::srgb(BORDER))
        .fill(Color::srgb(CARD_BG))
        .child(el().w_full().h(2.).fill(Color::srgb(accent)))
        .child(
            col()
                .grow(1.)
                .px(10.)
                .py(5.)
                .gap(1.)
                .child(label(title, 10., 500., MUTED))
                .child(mono(primary, 13., 600., accent))
                .child(mono(sub, 9.5, 400., DIM)),
        );
    if let Some(r) = ratio {
        let filled = r.clamp(0.02, 1.0);
        card = card.child(
            row()
                .w_full()
                .h(3.)
                .fill(Color::srgb(BORDER_SUBTLE))
                .child(el().h_full().grow(filled).fill(Color::srgb(accent)))
                .child(el().h_full().grow((1. - filled).max(0.))),
        );
    }
    card
}

fn cache_cards(c: &Console, width: f32) -> El {
    let ca = &c.cache;
    let proc_str = ca
        .process_private_mb
        .map_or_else(|| "N/A".to_owned(), |mb| format!("{mb:.1} MB"));
    let ext_total: u64 = ca.extensions.iter().map(|e| e.total_bytes).sum();
    let ext_cap: u64 = ca.extensions.iter().map(|e| e.limit_bytes).sum();
    let active_ext = ca.extensions.iter().filter(|e| !e.suspended).count();
    let http_ratio = (ca.http_disk_bytes as f32 / HTTP_DISK_CACHE_CAP as f32).clamp(0., 1.);
    let ext_ratio = if ext_cap > 0 {
        Some((ext_total as f32 / ext_cap as f32).clamp(0., 1.))
    } else {
        None
    };
    let http_sub = format!(
        "{} files · {} RAM cap",
        ca.http_disk_files,
        format_bytes(HTTP_MEMORY_CACHE_CAP)
    );
    let mut grid = row()
        .w_full()
        .h(68.)
        .px(8.)
        .py(6.)
        .gap(7.)
        .child(metric_card(
            "Process Private RAM",
            proc_str,
            "Host browser process".to_owned(),
            BLUE,
            None,
        ))
        .child(metric_card(
            "HTTP Disk Cache",
            format!(
                "{} / {}",
                format_bytes(ca.http_disk_bytes),
                format_bytes(HTTP_DISK_CACHE_CAP)
            ),
            http_sub,
            CYAN,
            Some(http_ratio),
        ))
        .child(metric_card(
            "JS Code Cache",
            format_bytes(ca.code_cache_bytes),
            format!("{} compiled packs", ca.code_cache_files),
            AMBER,
            None,
        ));
    if width >= 580. {
        grid = grid.child(metric_card(
            "Extensions Memory",
            format_bytes(ext_total),
            format!("{active_ext}/{} workers active", ca.extensions.len()),
            if ext_total > 0 { GREEN } else { MUTED },
            ext_ratio,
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
    let pct = (ratio * 100.0).round() as u32;
    let bar_color = if ratio >= 0.85 {
        ROSE
    } else if ratio >= 0.65 {
        AMBER
    } else {
        GREEN
    };
    let status = if ext.suspended {
        badge("IDLE", 0x202736, MUTED)
    } else {
        badge("EXT", 0x163326, GREEN)
    };
    let detail = format!(
        "worker {} · dnr {} · storage {}",
        format_bytes(ext.worker_rss_bytes),
        format_bytes(ext.dnr_bytes),
        format_bytes(ext.storage_bytes)
    );
    let usage = format!(
        "{} / {} ({pct}%)",
        format_bytes(ext.total_bytes),
        format_bytes(ext.limit_bytes)
    );
    let ext_id = ext.id.clone();
    let row_bg = if idx.is_multiple_of(2) { BG } else { BG_ALT };
    row()
        .key(format!("devtools-ext-cache-row-{idx}"))
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(status)
        .child(label(format!("{} v{}", ext.name, ext.version), 11.5, 500., FG).w(156.))
        .child(
            row()
                .w(82.)
                .h(7.)
                .radius(4.)
                .clip_rounded(4.)
                .fill(Color::srgb(BORDER))
                .child(
                    el().h_full()
                        .grow(ratio.max(0.02))
                        .fill(Color::srgb(bar_color)),
                )
                .child(el().h_full().grow((1. - ratio).max(0.))),
        )
        .child(mono(usage, 10.5, 600., bar_color).w(168.))
        .child(mono(detail, 10.5, 400., MUTED).min_w(0.).grow(1.))
        .child(
            action_btn(&format!("devtools-gc-ext-{idx}"), "GC", 0x1b2b44, BLUE)
                .on_press(move |b: &mut Browser| b.compact_single_extension(ext_id.clone())),
        )
}

fn disk_cache_row(idx: usize, file: &DiskFileRow) -> El {
    let (bg, fg) = if file.category == "HTTP" {
        (0x1b2b44, BLUE)
    } else {
        (0x3b2d18, AMBER)
    };
    let row_bg = if idx.is_multiple_of(2) { BG } else { BG_ALT };
    row()
        .key(format!("devtools-disk-cache-row-{idx}"))
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(badge(file.category, bg, fg))
        .child(mono(&file.name, 11., 400., FG).min_w(0.).grow(1.))
        .child(mono(format_bytes(file.bytes), 10.5, 500., MUTED).w(80.))
}

// ---------------------------------------------------------------------------
// Files Tab
// ---------------------------------------------------------------------------

pub(super) fn files_panel(c: &Console, height: f32, width: f32) -> El {
    let body_h = (height - SUBBAR - 1.).max(0.);
    col()
        .key("devtools-files-panel")
        .w_full()
        .h(height)
        .child(files_toolbar(c, width))
        .child(divider())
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
        bar = bar.child(mono(
            format!("DOM HTML {}", format_bytes(fi.html_bytes as u64)),
            10.5,
            500.,
            MUTED,
        ));
    }
    bar
}

fn files_body(c: &Console, height: f32, width: f32) -> El {
    let supports_preview = matches!(
        c.state.files_section,
        FilesSection::PageResources | FilesSection::ExtensionFiles
    );
    if supports_preview && let Some(preview) = &c.files.preview {
        if width >= 640. {
            return row()
                .w_full()
                .h(height)
                .child(files_list(c, height, width * 0.46))
                .child(el().w(1.).h_full().fill(Color::srgb(BORDER)))
                .child(file_preview_pane(c, preview, height));
        }
        if height >= 360. {
            let list_h = (height * 0.46).floor();
            let prev_h = (height - list_h - 1.).max(0.);
            return col()
                .w_full()
                .h(height)
                .child(files_list(c, list_h, width))
                .child(divider())
                .child(file_preview_pane(c, preview, prev_h));
        }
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

    let list = col()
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

    list.children(files_section_children(c, offset, visible))
}

fn files_section_children(c: &Console, offset: usize, visible: usize) -> Vec<El> {
    match c.state.files_section {
        FilesSection::PageResources => c
            .files
            .page_resources
            .iter()
            .skip(offset)
            .take(visible)
            .enumerate()
            .map(|(i, res)| page_resource_row(offset + i, res))
            .collect(),
        FilesSection::ExtensionFiles => c
            .files
            .extension_files
            .iter()
            .skip(offset)
            .take(visible)
            .enumerate()
            .map(|(i, file)| ext_file_row(offset + i, file))
            .collect(),
        FilesSection::BrowserPaths => c
            .files
            .browser_paths
            .iter()
            .skip(offset)
            .take(visible)
            .enumerate()
            .map(|(i, p)| browser_path_row(offset + i, p))
            .collect(),
    }
}

fn browser_path_row(idx: usize, p: &verve_browser::shell::console_inspect::BrowserPathRow) -> El {
    let row_bg = if idx.is_multiple_of(2) { BG } else { BG_ALT };
    let stat = if p.exists {
        format!("{} files · {}", p.files, format_bytes(p.bytes))
    } else {
        "not created".to_owned()
    };
    row()
        .key(format!("devtools-path-row-{idx}"))
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(badge(p.label, 0x1b2b44, BLUE))
        .child(mono(&p.path, 11., 400., FG).min_w(0.).grow(1.))
        .child(mono(stat, 10.5, 400., MUTED).w(150.))
}

fn page_resource_row(idx: usize, res: &PageResourceRow) -> El {
    let (bg, fg) = match res.kind.as_str() {
        "DOC" => (0x1b2b44, BLUE),
        "CSS" | "STYLE" => (0x281e42, PURPLE),
        "EXT" => (0x163326, GREEN),
        "JS" => (0x3b2d18, AMBER),
        "IMG" => (0x16332e, CYAN),
        _ => (0x202736, MUTED),
    };
    let size = if res.bytes > 0 {
        format_bytes(res.bytes as u64)
    } else {
        "—".to_owned()
    };
    let has_preview = res.preview_text.is_some();
    let row_bg = if idx.is_multiple_of(2) { BG } else { BG_ALT };
    let mut r = row()
        .key(format!("devtools-page-res-{idx}"))
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(row_bg))
        .child(badge(&res.kind, bg, fg))
        .child(mono(&res.name, 11.5, 400., FG).min_w(0.).grow(1.))
        .child(mono(&res.detail, 10.5, 400., MUTED).max_w(160.))
        .child(mono(size, 10.5, 500., MUTED).w(66.));
    if has_preview {
        r = r
            .role("button")
            .label(res.name.clone())
            .cursor(Cursor::Pointer)
            .hover(Color::srgb(HOVER_BG))
            .preserve_focus_on_press(true)
            .on_press(move |b: &mut Browser| b.preview_console_page_resource(idx));
    }
    r
}

fn ext_file_row(idx: usize, file: &ExtFileRow) -> El {
    let ext_id = file.extension_id.clone();
    let rel_path = file.rel_path.clone();
    let row_bg = if idx.is_multiple_of(2) { BG } else { BG_ALT };
    row()
        .key(format!("devtools-ext-file-{idx}"))
        .role("button")
        .label(file.rel_path.clone())
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .cursor(Cursor::Pointer)
        .fill(Color::srgb(row_bg))
        .hover(Color::srgb(HOVER_BG))
        .preserve_focus_on_press(true)
        .on_press(move |b: &mut Browser| {
            b.preview_console_extension_file(ext_id.clone(), rel_path.clone());
        })
        .child(badge(&file.extension_name, 0x163326, GREEN))
        .child(mono(&file.rel_path, 11.5, 400., FG).min_w(0.).grow(1.))
        .child(mono(format_bytes(file.bytes), 10.5, 500., MUTED).w(68.))
}

fn syntax_line_color(line: &str) -> u32 {
    let t = line.trim_start();
    if t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') || t.starts_with("<!--") {
        DIM
    } else if t.starts_with('"') && t.contains("\":") {
        CYAN
    } else if t.starts_with('<') {
        BLUE
    } else if t.starts_with('.') || t.starts_with('#') || t.starts_with('@') {
        PURPLE
    } else if t.ends_with('{') || t.ends_with('}') || t == "{" || t == "}" || t == "}," {
        AMBER
    } else {
        FG
    }
}

fn preview_code_line(idx: usize, line: &str, line_h: f32) -> El {
    let fg = syntax_line_color(line);
    row()
        .key(format!("devtools-code-line-{idx}"))
        .w_full()
        .h(line_h)
        .center_y()
        .child(
            row()
                .w(38.)
                .h_full()
                .pr(8.)
                .center_y()
                .fill(Color::srgb(0x10141d))
                .child(el().grow(1.))
                .child(mono(format!("{}", idx + 1), 10., 400., DIM)),
        )
        .child(el().w(1.).h_full().fill(Color::srgb(BORDER_SUBTLE)))
        .child(
            row()
                .min_w(0.)
                .grow(1.)
                .pl(10.)
                .pr(8.)
                .center_y()
                .child(mono(line, 11., 400., fg).min_w(0.).grow(1.)),
        )
}

fn file_preview_pane(c: &Console, preview: &FilePreview, height: f32) -> El {
    let hdr_h = 26.;
    let body_h = (height - hdr_h - 1.).max(0.);
    let line_h = 18.5;
    let visible = (body_h / line_h).floor().max(1.) as usize;
    let total = preview.lines.len() + usize::from(preview.truncated);
    let max_scroll = total.saturating_sub(visible);
    let offset = c.preview_scroll.min(max_scroll);

    let full_text = preview.lines.join("\n");
    let header = row()
        .w_full()
        .h(hdr_h)
        .px(10.)
        .center_y()
        .gap(6.)
        .fill(Color::srgb(0x131822))
        .child(icon(Icon::Folder, 11., Color::srgb(BLUE)))
        .child(mono(&preview.title, 11., 600., BLUE).min_w(0.).grow(1.))
        .child(mono(format_bytes(preview.bytes), 10., 500., MUTED))
        .child(
            action_btn("devtools-copy-preview", "Copy", 0x1e2533, FG).on_press(
                move |b: &mut Browser| b.copy_console_text(full_text.clone(), "file preview"),
            ),
        )
        .child(
            action_btn("devtools-close-preview", "×", 0x1a202c, MUTED)
                .on_press(Browser::close_console_file_preview),
        );

    let mut code = col()
        .key("devtools-file-preview")
        .w_full()
        .h(body_h)
        .clip_y()
        .fill(Color::srgb(0x0b0e14))
        .on_wheel(move |s: &mut Browser, e, tx| {
            if !e.cancelled {
                let c = &mut s.console;
                apply_scroll(&mut c.preview_scroll, &mut c.tab_wheel, e.dy, max_scroll);
                tx.instant();
            }
            true
        });

    for idx in offset..(offset + visible).min(total) {
        if let Some(line) = preview.lines.get(idx) {
            code = code.child(preview_code_line(idx, line, line_h));
        } else {
            code = code.child(
                row()
                    .key("devtools-code-trunc")
                    .w_full()
                    .h(line_h)
                    .pl(48.)
                    .center_y()
                    .child(mono("… preview truncated …", 10.5, 400., AMBER)),
            );
        }
    }

    col()
        .min_w(0.)
        .grow(1.)
        .h(height)
        .child(header)
        .child(divider())
        .child(code)
}
