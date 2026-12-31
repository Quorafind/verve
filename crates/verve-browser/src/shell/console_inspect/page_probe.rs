//! Read-only active-page inspection probe (`PAGE_INSPECT_SCRIPT`) and typed snapshot models
//! for DOM Elements (tree + CSS Box Model + Computed Styles), Network Waterfall timing, and
//! inline resource previews.

use serde::Deserialize;

use super::{FilePreview, KvRow, MAX_PREVIEW_LINES, truncate_text};

/// Read-only JavaScript probe evaluated on the active tab to collect storage, DOM tree,
/// computed styles, CSS box model geometry, network waterfall timings, and loaded assets.
pub const PAGE_INSPECT_SCRIPT: &str = r#"(() => {
    const cap = (s, n) => {
        const str = String(s ?? '');
        return str.length > n ? str.slice(0, n) + '…' : str;
    };
    const px = (v) => {
        const n = parseFloat(v);
        return Number.isFinite(n) ? Math.round(n * 10) / 10 : 0;
    };
    const readArea = (area) => {
        const out = [];
        try {
            if (!area) return out;
            const len = Math.min(area.length || 0, 120);
            for (let i = 0; i < len; i++) {
                const k = area.key(i);
                if (k == null) continue;
                const v = area.getItem(k) ?? '';
                out.push({ key: cap(k, 160), value: cap(v, 512), bytes: k.length + v.length });
            }
        } catch (_) {}
        return out;
    };
    const shortUrl = (raw) => {
        try {
            const u = new URL(raw, location.href);
            const tail = u.pathname.split('/').filter(Boolean).pop();
            return cap(tail ? tail + u.search : u.pathname + u.search || u.host, 84);
        } catch (_) {
            return cap(raw, 84);
        }
    };
    const kindFromInit = (init, url) => {
        const low = String(init || '').toLowerCase();
        const u = String(url || '').toLowerCase();
        if (low === 'navigation') return 'DOC';
        if (low === 'link' || low === 'css' || u.includes('.css')) return 'CSS';
        if (low === 'script' || u.includes('.js') || u.includes('.mjs')) return 'JS';
        if (low === 'fetch' || low === 'xmlhttprequest') return 'FETCH';
        if (low === 'img' || low === 'image' || /\.(png|jpe?g|gif|webp|svg|ico)(\?|$)/.test(u)) return 'IMG';
        return 'OTHER';
    };

    const resources = [];
    const pushRes = (kind, name, detail, bytes, previewText) => {
        if (resources.length < 180) {
            resources.push({
                kind,
                name: cap(name, 220),
                detail: cap(detail, 140),
                bytes: bytes || 0,
                previewText: previewText ? cap(previewText, 6000) : null,
            });
        }
    };
    let htmlLen = 0;
    try {
        const html = document.documentElement ? document.documentElement.outerHTML : '';
        htmlLen = html.length;
        pushRes('DOC', location.href || document.URL || '', document.title || 'Document', htmlLen, html);
        document.querySelectorAll('link[href]').forEach((el) => {
            const rel = (el.getAttribute('rel') || 'link').toLowerCase();
            const kind = rel.includes('stylesheet') ? 'CSS' : 'LINK';
            pushRes(kind, el.getAttribute('href') || '', rel, 0, null);
        });
        document.querySelectorAll('style').forEach((el, idx) => {
            const cls = el.className ? '.' + String(el.className).trim().replace(/\s+/g, '.') : '';
            const txt = el.textContent || '';
            const kind = cls.includes('darkreader') ? 'EXT' : 'STYLE';
            pushRes(kind, `<style#${idx + 1}${cls}>`, cls || 'inline stylesheet', txt.length, txt);
        });
        document.querySelectorAll('script[src]').forEach((el) => {
            pushRes('JS', el.getAttribute('src') || '', el.type || 'text/javascript', 0, null);
        });
        document.querySelectorAll('script:not([src])').forEach((el, idx) => {
            const txt = (el.textContent || '').trim();
            if (txt.length > 0) {
                pushRes('JS', `<script#${idx + 1}>`, 'inline script', txt.length, txt);
            }
        });
        document.querySelectorAll('img[src]').forEach((el) => {
            const src = el.getAttribute('src') || '';
            const dims = el.naturalWidth ? `${el.naturalWidth}x${el.naturalHeight}` : 'img';
            pushRes('IMG', src.startsWith('data:') ? 'data:image/...' : src, dims, src.length, null);
        });
    } catch (_) {}

    const styleProps = [
        'display', 'position', 'color', 'background-color',
        'font-family', 'font-size', 'font-weight', 'line-height',
        'border-radius', 'opacity', 'z-index', 'overflow', 'margin', 'padding',
    ];
    const selectorFor = (el) => {
        try {
            if (el.id) return '#' + el.id;
            const parts = [];
            let cur = el;
            for (let step = 0; cur && cur.nodeType === 1 && step < 4; step++) {
                let seg = cur.tagName.toLowerCase();
                if (cur.id) {
                    parts.unshift('#' + cur.id);
                    break;
                }
                const cls = typeof cur.className === 'string'
                    ? cur.className.trim().split(/\s+/).filter(Boolean).slice(0, 2)
                    : [];
                if (cls.length) seg += '.' + cls.join('.');
                else if (cur.parentElement) {
                    const sibs = Array.from(cur.parentElement.children).filter((s) => s.tagName === cur.tagName);
                    if (sibs.length > 1) seg += `:nth-of-type(${sibs.indexOf(cur) + 1})`;
                }
                parts.unshift(seg);
                if (seg === 'body' || seg === 'html') break;
                cur = cur.parentElement;
            }
            return cap(parts.join(' > '), 140);
        } catch (_) {
            return (el.tagName || 'element').toLowerCase();
        }
    };

    const domNodes = [];
    try {
        const walk = (el, depth) => {
            if (!el || el.nodeType !== 1 || domNodes.length >= 160 || depth > 10) return;
            const tag = el.tagName.toLowerCase();
            const id = el.id ? cap(el.id, 60) : '';
            const classes = typeof el.className === 'string'
                ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 4).map((c) => cap(c, 40))
                : [];
            const attrPairs = [];
            if (el.attributes) {
                for (let i = 0; i < el.attributes.length && attrPairs.length < 3; i++) {
                    const a = el.attributes[i];
                    if (a.name === 'id' || a.name === 'class') continue;
                    attrPairs.push(`${a.name}="${cap(a.value, 36)}"`);
                }
            }
            let directText = '';
            if (tag !== 'style' && tag !== 'script') {
                for (let c = el.firstChild; c; c = c.nextSibling) {
                    if (c.nodeType === 3) {
                        const t = (c.textContent || '').replace(/\s+/g, ' ').trim();
                        if (t) { directText = cap(t, 72); break; }
                    }
                }
            }
            let boxModel = { width: 0, height: 0, margin: [0, 0, 0, 0], border: [0, 0, 0, 0], padding: [0, 0, 0, 0] };
            const styles = [];
            try {
                const r = el.getBoundingClientRect ? el.getBoundingClientRect() : null;
                const cs = typeof getComputedStyle === 'function' ? getComputedStyle(el) : null;
                if (r) {
                    boxModel.width = Math.round(r.width * 10) / 10;
                    boxModel.height = Math.round(r.height * 10) / 10;
                }
                if (cs) {
                    boxModel.margin = [px(cs.marginTop), px(cs.marginRight), px(cs.marginBottom), px(cs.marginLeft)];
                    boxModel.border = [px(cs.borderTopWidth), px(cs.borderRightWidth), px(cs.borderBottomWidth), px(cs.borderLeftWidth)];
                    boxModel.padding = [px(cs.paddingTop), px(cs.paddingRight), px(cs.paddingBottom), px(cs.paddingLeft)];
                    for (const p of styleProps) {
                        const v = cs.getPropertyValue ? cs.getPropertyValue(p) : cs[p];
                        if (v && v !== '' && v !== 'none' && v !== 'normal' && v !== 'auto' && v !== '0px') {
                            styles.push({ name: p, value: cap(v, 96) });
                        }
                    }
                }
            } catch (_) {}
            domNodes.push({
                index: domNodes.length,
                depth,
                tag,
                id,
                classes,
                attrs: cap(attrPairs.join(' '), 110),
                text: directText,
                childCount: el.children ? el.children.length : 0,
                selector: selectorFor(el),
                boxModel,
                styles,
            });
            if (el.children) {
                for (let i = 0; i < el.children.length && domNodes.length < 160; i++) {
                    walk(el.children[i], depth + 1);
                }
            }
        };
        if (document.documentElement) walk(document.documentElement, 0);
    } catch (_) {}

    const network = [];
    try {
        const docUrl = location.href || document.URL || '';
        const perfEntries = (typeof performance !== 'undefined' && typeof performance.getEntriesByType === 'function')
            ? performance.getEntriesByType('resource') || []
            : [];
        const docDur = perfEntries.length > 0
            ? Math.max(1, Math.round((perfEntries[0].startTime || 1) * 10) / 10)
            : Math.round(((typeof performance !== 'undefined' && performance.now) ? Math.min(performance.now(), 40) : 2) * 10) / 10;
        if (docUrl) {
            network.push({
                kind: 'DOC',
                name: cap(docUrl, 240),
                shortName: shortUrl(docUrl),
                initiator: 'document',
                status: 200,
                startMs: 0,
                durationMs: docDur,
                transferBytes: htmlLen + 300,
                decodedBytes: htmlLen,
            });
        }
        for (let i = 0; i < perfEntries.length && network.length < 160; i++) {
            const e = perfEntries[i];
            if (!e || !e.name) continue;
            network.push({
                kind: kindFromInit(e.initiatorType, e.name),
                name: cap(e.name, 240),
                shortName: shortUrl(e.name),
                initiator: cap(e.initiatorType || 'other', 24),
                status: Number(e.responseStatus) || 200,
                startMs: Math.max(0, Math.round((Number(e.startTime) || 0) * 10) / 10),
                durationMs: Math.max(0.1, Math.round((Number(e.duration) || 0) * 10) / 10),
                transferBytes: Number(e.transferSize) || 0,
                decodedBytes: Number(e.decodedBodySize) || 0,
            });
        }
    } catch (_) {}

    return JSON.stringify({
        origin: (() => { try { return location.origin || ''; } catch (_) { return ''; } })(),
        url: (() => { try { return location.href || ''; } catch (_) { return ''; } })(),
        title: (() => { try { return document.title || ''; } catch (_) { return ''; } })(),
        htmlBytes: htmlLen,
        localStorage: readArea(typeof localStorage !== 'undefined' ? localStorage : null),
        sessionStorage: readArea(typeof sessionStorage !== 'undefined' ? sessionStorage : null),
        resources,
        domNodes,
        network,
    });
})()"#;

/// One resource discovered in the active page DOM.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageResourceRow {
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub bytes: usize,
    #[serde(default)]
    pub preview_text: Option<String>,
}

/// CSS Box Model dimensions reported for one DOM element.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct BoxModel {
    #[serde(default)]
    pub width: f32,
    #[serde(default)]
    pub height: f32,
    #[serde(default)]
    pub margin: [f32; 4],
    #[serde(default)]
    pub border: [f32; 4],
    #[serde(default)]
    pub padding: [f32; 4],
}

/// One computed CSS property/value pair for the selected DOM element.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ComputedStyleRow {
    pub name: String,
    pub value: String,
}

/// One flattened element row in the live DOM tree inspector.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomNodeRow {
    pub index: usize,
    pub depth: usize,
    pub tag: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub classes: Vec<String>,
    #[serde(default)]
    pub attrs: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub child_count: usize,
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub box_model: BoxModel,
    #[serde(default)]
    pub styles: Vec<ComputedStyleRow>,
}

/// One network request timing row for the DevTools Network waterfall.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkRow {
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub short_name: String,
    #[serde(default)]
    pub initiator: String,
    #[serde(default)]
    pub status: u16,
    #[serde(default)]
    pub start_ms: f64,
    #[serde(default)]
    pub duration_ms: f64,
    #[serde(default)]
    pub transfer_bytes: u64,
    #[serde(default)]
    pub decoded_bytes: u64,
}

/// Parsed payload returned by [`PAGE_INSPECT_SCRIPT`].
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageInspectPayload {
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub html_bytes: usize,
    #[serde(default)]
    pub local_storage: Vec<KvRow>,
    #[serde(default)]
    pub session_storage: Vec<KvRow>,
    #[serde(default)]
    pub resources: Vec<PageResourceRow>,
    #[serde(default)]
    pub dom_nodes: Vec<DomNodeRow>,
    #[serde(default)]
    pub network: Vec<NetworkRow>,
}

/// Parses the string value returned by `eval_console(PAGE_INSPECT_SCRIPT)`.
pub fn parse_page_inspect(raw: &str) -> Option<PageInspectPayload> {
    let trimmed = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<PageInspectPayload>(trimmed) {
        return Some(parsed);
    }
    // `eval_console` may format string results wrapped in quotes or escaped JSON.
    let unquoted: String = serde_json::from_str(trimmed).ok()?;
    serde_json::from_str(&unquoted).ok()
}

/// Builds an inline [`FilePreview`] from captured DOM `<style>` / `<script>` / HTML source.
pub fn preview_inline_text(title: String, text: &str, total_bytes: u64) -> FilePreview {
    let mut lines: Vec<String> = text
        .lines()
        .take(MAX_PREVIEW_LINES)
        .map(|l| truncate_text(l, 220))
        .collect();
    let truncated = text.lines().count() > MAX_PREVIEW_LINES || total_bytes as usize > text.len();
    if lines.is_empty() {
        lines.push("(empty source)".to_owned());
    }
    FilePreview {
        title,
        bytes: total_bytes,
        lines,
        truncated,
    }
}

/// Parses CSS `rgb(...)`, `rgba(...)`, or `#rrggbb` / `#rgb` values into packed `0xRRGGBB`
/// so computed style rows can render live color swatches.
pub fn parse_css_rgb(raw: &str) -> Option<u32> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 {
            return u32::from_str_radix(hex, 16).ok();
        }
        if hex.len() == 3 {
            let mut out = 0u32;
            for ch in hex.chars() {
                let d = ch.to_digit(16)?;
                out = (out << 8) | (d << 4) | d;
            }
            return Some(out);
        }
        return None;
    }
    let inner = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if parts.len() < 3 {
        return None;
    }
    if parts.len() >= 4 {
        let alpha: f32 = parts[3].parse().ok()?;
        if alpha <= 0.01 {
            return None;
        }
    }
    let r = parts[0].parse::<f32>().ok()?.round().clamp(0., 255.) as u32;
    let g = parts[1].parse::<f32>().ok()?.round().clamp(0., 255.) as u32;
    let b = parts[2].parse::<f32>().ok()?.round().clamp(0., 255.) as u32;
    Some((r << 16) | (g << 8) | b)
}

/// Formats a millisecond timing value compactly (`0.4 ms`, `18 ms`, `1.24 s`).
pub fn format_duration_ms(ms: f64) -> String {
    if !ms.is_finite() || ms < 0.0 {
        return "0 ms".to_owned();
    }
    if ms >= 1000.0 {
        format!("{:.2} s", ms / 1000.0)
    } else if ms >= 10.0 {
        format!("{:.0} ms", ms)
    } else {
        format!("{:.1} ms", ms)
    }
}

/// Builds a JS snippet that scrolls the element matching `selector` into view and briefly
/// pulses a subtle DevTools highlight outline.
pub fn scroll_into_view_script(selector: &str) -> String {
    let encoded = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        "(() => {{ try {{ const el = document.querySelector({encoded}); if (!el) return 'not found'; if (el.scrollIntoView) el.scrollIntoView({{ block: 'center' }}); const prev = el.style.outline; el.style.outline = '2px solid #60a5fa'; setTimeout(() => {{ el.style.outline = prev; }}, 900); return el.tagName.toLowerCase(); }} catch (e) {{ return String(e); }} }})()"
    )
}
