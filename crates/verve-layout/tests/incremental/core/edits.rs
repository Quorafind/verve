//! Deterministic edit scripts for incremental layout comparisons.

/// A small seeded generator: xorshift64*.
pub(super) struct Seeded(pub(super) u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub(super) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A selection over an element's contents, a caret in it, or none.
fn selection_script(v: u64) -> String {
    format!(
        "const s = getSelection(); s.removeAllRanges(); if ({v} % 3) {{ const r = document.createRange(); r.selectNodeContents(e); if ({v} % 3 == 2) r.collapse(true); s.addRange(r); }}"
    )
}

/// The script that picks the `n`th element of `#app`, or of the shapes that are children of the
/// body (blocks that are chunks of their own, the ones an edit in place can paint alone), as `e`.
fn pick_script(n: u64) -> String {
    format!(
        "const E = [...document.querySelectorAll('#app div, #app span, #app p, #app td')]; \
         for (const top of document.body.children) if (top.tagName === 'DIV' && top.id !== 'app') E.push(top, ...top.querySelectorAll('div, span, p, td')); \
         const e = E[{n} % E.length];"
    )
}

/// A change of looks that takes an outline or a group of opacity away (or puts it on), in the same
/// update as a change of the text of the block.
fn toggled_with_text(v: u64, class: &str) -> String {
    format!(
        "e.classList.toggle('{class}'); const t = [...e.childNodes].find((n) => n.nodeType === 3); if (t) t.nodeValue = 'text {v}'.repeat({} + 1);",
        v % 3
    )
}

/// The shorthands a `:hover` rule says: they add longhands the style did not have.
fn shorthand_edit(v: u64) -> String {
    let background = match v % 4 {
        0 => format!("rgb({v}, 90, 40)"),
        1 => "linear-gradient(red, blue)".to_owned(),
        2 => format!("rgb({v}, 20, 20) no-repeat"),
        _ => String::new(),
    };
    let line = if v.is_multiple_of(3) {
        ""
    } else {
        "2px solid #36c"
    };
    match v % 2 {
        0 => format!("e.style.background = '{background}';"),
        _ if v % 4 == 1 => format!("e.style.borderColor = '{line}';"),
        _ => format!("e.style.outline = '{line}';"),
    }
}

/// One edit of the page, as a script: it picks the `n`th element of `#app` and changes it.
pub(super) fn edit(rng: &mut Seeded) -> String {
    let n = rng.below(1000);
    let v = rng.below(200);
    let pick = pick_script(n);
    let body = match rng.below(31) {
        0 => format!("e.style.backgroundColor = 'rgb({v}, {}, 90)';", 255 - v),
        1 => format!(
            "e.style.boxShadow = '{}';",
            if v.is_multiple_of(2) {
                ""
            } else {
                "0 0 6px rgba(0,0,0,.4)"
            }
        ),
        2 => format!(
            "e.style.opacity = '{}';",
            if v.is_multiple_of(3) { "1" } else { "0.5" }
        ),
        3 => format!(
            "e.style.outline = '{}';",
            if v.is_multiple_of(2) {
                ""
            } else {
                "2px solid red"
            }
        ),
        4 => format!("e.style.cursor = '{}';", ["pointer", "default"][(v % 2) as usize]),
        5 => format!("e.style.width = '{}px';", 40 + v),
        6 => format!(
            "e.style.display = '{}';",
            if v.is_multiple_of(4) { "none" } else { "" }
        ),
        7 => format!(
            "if (e.classList.contains('leaf')) e.textContent = 'text {v}'.repeat({} + 1);",
            v % 5
        ),
        8 => "const keep = ['app', 'scroller', 'cv', 'sprite'].map((id) => document.getElementById(id)); if (!keep.some((k) => !k || e.contains(k))) e.remove();".to_owned(),
        9 => format!(
            "const c = document.createElement('div'); c.className = 'card'; c.textContent = 'new {v}'; e.appendChild(c);"
        ),
        10 => format!("e.style.setProperty('--x', '{v}');"),
        11 => "e.classList.toggle('hot');".to_owned(),
        12 => format!(
            "const k = document.getElementById(['scroller', 'plain', 'stuck'][{} % 3]); if (k) {{ k.scrollTop = {v}; k.scrollLeft = {}; }}",
            n,
            v / 2
        ),
        13 => "e.classList.toggle('wide');".to_owned(),
        14 => format!("e.style.borderColor = 'rgb(0, {v}, 0)';"),
        // A drawing on a canvas, a change to what a `<use>` copies from a hidden sprite, and a
        // sprite that is put in or taken out.
        15 => format!(
            "const c = document.getElementById('cv'); if (c) {{ const g = c.getContext('2d'); g.fillStyle = 'rgb({v}, 0, 0)'; g.fillRect(0, 0, 10, 10); }}"
        ),
        16 => format!(
            "const p = document.getElementById('icp'); if (p) p.setAttribute('fill', 'rgb(0, {v}, 0)');"
        ),
        17 => "const s = document.getElementById('sprite'); if (s) s.innerHTML = s.innerHTML ? '' : '<svg><symbol id=\"ic\" viewBox=\"0 0 10 10\"><path id=\"icp\" d=\"M0 0h10v10z\" fill=\"blue\"/></symbol></svg>';"
            .to_owned(),
        // Text and structure, as a framework writes them: a text node's data, a child inserted
        // before another, one moved to the front of its parent, the colour or the font of
        // something inline, a span put into a block and taken out again.
        19 => format!(
            "const t = [...e.childNodes].find((n) => n.nodeType === 3); if (t) t.nodeValue = 'value {v}'.repeat({} + 1);",
            v % 4
        ),
        20 => format!(
            "const s = document.createElement('span'); s.className = 'leaf'; s.textContent = 'in {v}'; e.insertBefore(s, e.firstChild);"
        ),
        21 => "const keep = ['app', 'scroller', 'cv', 'sprite'].map((id) => document.getElementById(id)); const p = e.parentNode; if (p && p !== document.body && !keep.some((k) => !k || e.contains(k))) p.insertBefore(e, p.firstChild);".to_owned(),
        22 => format!("e.style.color = 'rgb({v}, 40, {})';", 255 - v),
        23 => format!("e.style.fontSize = '{}px';", 10 + v % 10),
        24 => "const w = [...e.children].find((c) => c.tagName === 'SPAN'); if (w) w.remove();".to_owned(),
        25 => format!("e.appendChild(document.createTextNode(' tail {v}'));"),
        26 => selection_script(v),
        27 | 28 => shorthand_edit(v),
        29 => toggled_with_text(v, "err"),
        30 => toggled_with_text(v, "dim"),
        _ => format!("e.style.borderRadius = '{}px';", v % 12),
    };
    format!("{{ {pick} {body} }}")
}
