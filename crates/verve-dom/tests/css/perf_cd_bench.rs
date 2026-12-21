//! Microbenchmarks for front C (DOM bindings & CSS cascade) optimizations.
//! Run in release:
//! `cargo test --release -p verve-dom --test perf_cd_bench -- --ignored --nocapture --test-threads=1`

#![allow(clippy::unwrap_used)]

use std::time::Instant;

use crate::common::{Page, on_page};
use verve_dom::Options;
use verve_dom::css::{Computed, Environment, Origin, Sheet, Styler, USER_AGENT_SHEET};

fn best_ms(runs: usize, mut work: impl FnMut()) -> f64 {
    (0..runs)
        .map(|_| {
            let start = Instant::now();
            work();
            start.elapsed().as_secs_f64() * 1000.
        })
        .fold(f64::INFINITY, f64::min)
}

#[test]
#[ignore = "perf microbenchmark: run in release"]
#[allow(clippy::too_many_lines)]
fn bench_c1_revert_and_sibling_cards() {
    on_page(|| {
        // 1) Global `revert` rule degradation benchmark: 1 unused `revert` rule in sheet,
        // 2,000 styled elements with ~12 declarations each.
        let mut page = Page::new(Options::default());
        let mut html = String::from("<div class='app theme'>");
        for i in 0..2000 {
            let variant = i % 10;
            html.push_str(&format!(
                "<div class='row v-{variant} active'><span class='label l-{variant}'>Item {i}</span></div>"
            ));
        }
        html.push_str("</div>");
        let html_json = serde_json::to_string(&html).unwrap();
        page.eval(&format!("document.body.innerHTML = {html_json};"));

        let mut css = String::from(
            "@layer base, app;\n\
             @layer base { button.reset { all: revert; } .unused-rev { color: revert-layer; } }\n\
             @layer app {\n\
               .app { color: #222; font-size: 14px; line-height: 1.5; --fg: #333; --bg: #fff; }\n\
               .app .row { display: flex; padding: 6px 10px; margin: 2px 0; border: 1px solid #ddd; background: var(--bg); color: var(--fg); }\n\
               .app .row.active { border-radius: 4px; gap: 8px; }\n\
               .app .row .label { font-weight: 500; letter-spacing: 0.2px; }\n",
        );
        for v in 0..10 {
            css.push_str(&format!(
                ".v-{v} {{ padding-left: {}px; border-color: rgb({}, 100, 120); }}\n\
                 .l-{v} {{ color: rgb(20, {}, 80); }}\n",
                8 + v,
                100 + v * 10,
                50 + v * 15,
            ));
        }
        css.push_str("}\n");

        let dom = page.document.dom();
        let ua = Sheet::parse(USER_AGENT_SHEET);
        let author = Sheet::parse(&css);
        let env = Environment::default();
        let styler = Styler::new(
            &[
                (Origin::UserAgent, &ua, dom.document),
                (Origin::Author, &author, dom.document),
            ],
            &env,
        );
        let revert_ms = best_ms(5, || {
            let c = Computed::cascade(&dom, &styler);
            std::hint::black_box(&c);
        });
        println!("bench_c1_revert_2000_rows (4000 elems w/ 1 unused revert): {revert_ms:.2} ms");
        drop(dom);

        // 2) Sibling Style Sharing benchmark: 2,000 identical cards under a realistic Tailwind/app sheet
        // containing unrelated sibling selectors (e.g. `.space-y-4 > :not([hidden]) ~ :not([hidden])`).
        let mut page2 = Page::new(Options::default());
        let mut cards = String::from("<div class='feed'>");
        for i in 0..2000 {
            cards.push_str(&format!(
                "<div class='card p-4 bg-card border rounded flex items-center gap-3'>\
                   <div class='icon w-6 h-6'></div>\
                   <span class='title font-medium text-primary'>Card {i}</span>\
                   <span class='meta text-muted'>meta</span>\
                 </div>"
            ));
        }
        cards.push_str("</div>");
        let cards_json = serde_json::to_string(&cards).unwrap();
        page2.eval(&format!("document.body.innerHTML = {cards_json};"));

        let mut card_css = String::from(
            ":root { --bg: #fff; --fg: #111; --muted: #666; --border: #e5e5e5; }\n\
             *, ::before, ::after { box-sizing: border-box; }\n\
             .space-y-4 > :not([hidden]) ~ :not([hidden]) { margin-top: 16px; }\n\
             .other-list > li:first-child { margin-top: 0; }\n\
             .feed { display: flex; flex-direction: column; padding: 12px; color: var(--fg); font-size: 14px; }\n\
             .feed .card { background-color: var(--bg); border: 1px solid var(--border); }\n\
             .p-4 { padding: 16px; } .bg-card { background-color: var(--bg); }\n\
             .border { border-width: 1px; border-style: solid; } .rounded { border-radius: 8px; }\n\
             .flex { display: flex; } .items-center { align-items: center; } .gap-3 { gap: 12px; }\n\
             .w-6 { width: 24px; } .h-6 { height: 24px; }\n\
             .font-medium { font-weight: 500; } .text-primary { color: var(--fg); } .text-muted { color: var(--muted); }\n",
        );
        for k in 0..300 {
            card_css.push_str(&format!(
                ".unused-anc-{k} .card {{ color: red; }}\n\
                 .unused-cls-{k} {{ padding: {k}px; }}\n"
            ));
        }
        let dom2 = page2.document.dom();
        let author2 = Sheet::parse(&card_css);
        let styler2 = Styler::new(
            &[
                (Origin::UserAgent, &ua, dom2.document),
                (Origin::Author, &author2, dom2.document),
            ],
            &env,
        );
        let cards_ms = best_ms(5, || {
            let c = Computed::cascade(&dom2, &styler2);
            std::hint::black_box(&c);
        });
        println!("bench_c1_sibling_cards (2000 cards / 8000 elems): {cards_ms:.2} ms");
    });
}

#[test]
#[ignore = "perf microbenchmark: run in release"]
fn bench_c2_dom_bindings_hot_paths() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let mut html = String::from("<div id='root'>");
        for i in 0..1000 {
            html.push_str(&format!(
                "<div id='item-{i}' class='row item-{}'><span>text {i}</span></div>",
                i % 20
            ));
        }
        html.push_str("</div>");
        let html_json = serde_json::to_string(&html).unwrap();
        page.eval(&format!("document.body.innerHTML = {html_json};"));

        let style_ms = best_ms(3, || {
            page.eval(
                "(() => {\
                   const el = document.getElementById('item-500');\
                   for (let i = 0; i < 2000; i++) {\
                     el.style.left = (i % 100) + 'px';\
                     el.style.top = ((i * 3) % 100) + 'px';\
                     el.style.opacity = String((i % 10) / 10);\
                   }\
                 })()",
            );
        });
        let class_ms = best_ms(3, || {
            page.eval(
                "(() => {\
                   const el = document.getElementById('item-500');\
                   for (let i = 0; i < 2000; i++) {\
                     el.classList.add('active');\
                     el.classList.contains('active');\
                     el.classList.remove('active');\
                   }\
                 })()",
            );
        });
        let by_id_ms = best_ms(3, || {
            page.eval(
                "(() => {\
                   let hit = 0;\
                   for (let i = 0; i < 5000; i++) {\
                     if (document.getElementById('item-' + (i % 1000))) hit++;\
                   }\
                   return String(hit);\
                 })()",
            );
        });
        let qs_ms = best_ms(3, || {
            page.eval(
                "(() => {\
                   let hit = 0;\
                   for (let i = 0; i < 500; i++) {\
                     if (document.querySelector('#item-' + (i % 1000))) hit++;\
                     if (document.querySelector('.item-' + (i % 20))) hit++;\
                     if (document.querySelector('span')) hit++;\
                   }\
                   return String(hit);\
                 })()",
            );
        });
        println!(
            "bench_c2_dom_bindings: el.style 6000 ops {style_ms:.2} ms | classList 6000 ops {class_ms:.2} ms | getElementById 5000 ops {by_id_ms:.2} ms | querySelector 1500 ops {qs_ms:.2} ms"
        );
    });
}
