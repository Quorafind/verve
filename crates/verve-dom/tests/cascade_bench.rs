//! What the cascade costs per element on a page shaped like Obsidian's, with Obsidian's own
//! stylesheet. Not a test of anything: it times and prints. The CSS is not committed, so it is
//! read from the path in `VERVE_BENCH_CSS`, and the benchmark skips without it.
//!
//! ```text
//! VERVE_BENCH_CSS=<path to app.css> cargo test --release -p verve-dom --test cascade_bench -- --ignored --nocapture
//! ```

mod common;

use std::time::{Duration, Instant};

use common::{Page, on_page};
use verve_dom::Options;
use verve_dom::css::profile::{self, PHASES};
use verve_dom::css::{Computed, Environment, Origin, Sheet, Styler, USER_AGENT_SHEET};

/// A workspace like Obsidian's: a file tree on the left (folders of items), a Markdown source
/// view of `lines` lines on the right, and the chrome around them.
fn workspace(folders: usize, items: usize, lines: usize) -> String {
    let mut html = String::new();
    html.push_str(
        "<div class='app-container'><div class='horizontal-main-container'><div class='workspace is-left-sidedock-open'>",
    );
    html.push_str("<div class='workspace-split mod-vertical mod-left-split'><div class='workspace-leaf'><div class='workspace-leaf-content' data-type='file-explorer'><div class='view-content'><div class='nav-files-container node-insert-event'>");
    for folder in 0..folders {
        html.push_str(&format!(
            "<div class='tree-item nav-folder'><div class='tree-item-self nav-folder-title is-clickable mod-collapsible' data-path='f{folder}'><div class='tree-item-icon collapse-icon'></div><div class='tree-item-inner nav-folder-title-content'>Folder {folder}</div></div><div class='tree-item-children nav-folder-children'>"
        ));
        for item in 0..items {
            html.push_str(&format!(
                "<div class='tree-item nav-file'><div class='tree-item-self nav-file-title tappable is-clickable' data-path='f{folder}/n{item}'><div class='tree-item-inner nav-file-title-content'>Note {item}</div></div></div>"
            ));
        }
        html.push_str("</div></div>");
    }
    html.push_str("</div></div></div></div></div>");
    html.push_str("<div class='workspace-split mod-vertical mod-root'><div class='workspace-tabs mod-top mod-top-left-space mod-top-right-space'><div class='workspace-tab-header-container'><div class='workspace-tab-header tappable is-active'><div class='workspace-tab-header-inner'><div class='workspace-tab-header-inner-title'>Note</div></div></div></div><div class='workspace-tab-container'><div class='workspace-leaf mod-active'><div class='workspace-leaf-content' data-type='markdown'><div class='view-header'><div class='view-header-title-container'><div class='view-header-title'>Note</div></div></div><div class='view-content'><div class='markdown-source-view cm-s-obsidian mod-cm6 is-live-preview'><div class='cm-editor cm-focused'><div class='cm-scroller'><div class='cm-sizer'><div class='cm-contentContainer'><div class='cm-content' contenteditable='true'>");
    for line in 0..lines {
        html.push_str(&format!(
            "<div class='cm-line'><span class='cm-header cm-header-1'>Line {line}</span></div>"
        ));
    }
    html.push_str("</div></div></div></div></div></div></div></div></div></div></div></div>");
    html.push_str("</div></div></div>");
    html
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.
}

/// Runs `work` with the phase totals on, and prints what it took and where it went.
fn timed(label: &str, work: impl FnOnce()) {
    profile::enable(true);
    profile::take();
    profile::take_counts();
    let start = Instant::now();
    work();
    let total = start.elapsed();
    profile::enable(false);
    let (phases, elements) = profile::take();
    let counts = profile::take_counts();
    let counted: Duration = phases.iter().sum();
    let per = if elements > 0 {
        ms(total) * 1000. / elements as f64
    } else {
        0.
    };
    println!(
        "{label:<44} {:>9.2} ms   {elements:>5} elements styled   {per:>8.1} us per element",
        ms(total)
    );
    if elements > 0 {
        let mut line = String::from("    phases (ms):");
        for (phase, spent) in PHASES.iter().zip(phases) {
            line.push_str(&format!(" {phase:?} {:.2}", ms(spent)));
        }
        let rest = total.saturating_sub(counted);
        line.push_str(&format!(" | the rest {:.2}", ms(rest)));
        for (counter, count) in profile::COUNTERS.iter().zip(counts) {
            line.push_str(&format!(" | {counter:?} {count}"));
        }
        println!("{line}");
    }
}

#[test]
#[ignore = "needs VERVE_BENCH_CSS, a path to Obsidian's app.css"]
fn cascade_on_an_obsidian_shaped_page() {
    let Ok(path) = std::env::var("VERVE_BENCH_CSS") else {
        eprintln!("cascade_bench: VERVE_BENCH_CSS is not set (Obsidian's app.css); skipping");
        return;
    };
    let css_text = std::fs::read_to_string(&path).expect("VERVE_BENCH_CSS is readable");
    on_page(move || run(&css_text));
}

/// The pieces of a cascade, on their own: parsing, the styler, and a whole cascade.
fn pieces(page: &Page, css_text: &str) {
    let started = Instant::now();
    let sheet = Sheet::parse(css_text);
    println!(
        "{:<44} {:>9.2} ms",
        "parse the sheet",
        ms(started.elapsed())
    );
    let user_agent = Sheet::parse(USER_AGENT_SHEET);
    let environment = Environment::default();
    let document = page.document.document_node();
    let started = Instant::now();
    let styler = Styler::new(
        &[
            (Origin::UserAgent, &user_agent, document),
            (Origin::Author, &sheet, document),
        ],
        &environment,
    );
    println!(
        "{:<44} {:>9.2} ms",
        "build the styler from the sheet",
        ms(started.elapsed())
    );
    println!("{}", styler.report());
    for round in 1..=3 {
        timed(
            &format!("full cascade (Computed::cascade) #{round}"),
            || {
                let dom = page.document.dom();
                let computed = Computed::cascade(&dom, &styler);
                std::hint::black_box(&computed);
            },
        );
    }
}

fn run(css_text: &str) {
    println!("\ncascade_bench: stylesheet {} bytes", css_text.len());
    let mut page = Page::new(Options::default());
    let html = serde_json::to_string(&workspace(20, 15, 500)).expect("a string");
    page.eval(&format!(
        "document.body.className = 'theme-light mod-windows is-frameless'; document.body.innerHTML = {html};"
    ));
    let count = page
        .document
        .dom()
        .query_all(page.document.document_node(), "*")
        .len();
    println!("elements in the document: {count}");

    pieces(&page, css_text);

    // The document's own path: a sheet put in, the first restyle, then one change at a time.
    page.document.set_stylesheet("obsidian", css_text);
    timed("first restyle in the document", || {
        page.document.restyle_for_bench()
    });
    for round in 1..=3 {
        page.eval(&format!(
            "document.querySelectorAll('.nav-file-title')[{}].classList.toggle('is-active')",
            round * 7
        ));
        timed(&format!("restyle: one element's class #{round}"), || {
            page.document.restyle_for_bench()
        });
    }
    for round in 1..=3 {
        page.eval(
            "document.body.classList.toggle('theme-dark'); document.body.classList.toggle('theme-light')",
        );
        timed(&format!("restyle: class toggled on body #{round}"), || {
            page.document.restyle_for_bench()
        });
    }
    for round in 1..=3 {
        page.eval(
            "(() => {
               const content = document.querySelector('.cm-content');
               for (let i = 0; i < 50; i++) {
                 const line = document.createElement('div'); line.className = 'cm-line';
                 line.textContent = 'added ' + i; content.appendChild(line);
               }
             })()",
        );
        timed(&format!("restyle: 50 cm-line added #{round}"), || {
            page.document.restyle_for_bench()
        });
    }
}
