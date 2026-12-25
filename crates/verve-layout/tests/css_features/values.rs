use std::sync::{Arc, Mutex};

use verve_layout::{
    FontKey, FontMetrics, FontRequest, HeadlessMeasurer, LayoutEngine, ShapedRun, TextMeasurer,
};

use super::{on_page, page};

#[test]
fn calc_size_in_flex_basis_resolves_auto_content_percent_and_column() {
    on_page(|| {
        let page = page(
            r#"<style>
                body { margin: 0; font-size: 20px; line-height: 20px; }
                .row { display: flex; width: 400px; }
                .col { display: flex; flex-direction: column; width: 200px; height: 300px; }
                .item { flex-grow: 0; flex-shrink: 0; height: 20px; }
                /* `auto` resolves to item's definite width (100px) -> 140px. */
                #auto_w { width: 100px; flex-basis: calc-size(auto, size + 40px); }
                /* `content` ignores explicit width (100px) and uses content ("XXXX" = 40px) -> 60px. */
                #content_w { width: 100px; flex-basis: calc-size(content, size + 20px); }
                /* Percentage basis resolves against 400px flex container -> 200 + 10 = 210px. */
                #pct_w { flex-basis: calc-size(50%, size + 10px); }
                /* Column flex: `auto` resolves to explicit height (50px) -> 100px. */
                #col_auto { width: 80px; height: 50px; flex-basis: calc-size(auto, size * 2); }
                /* Column flex: `content` ignores explicit height (100px) and uses 1-line 20px -> 35px. */
                #col_content { width: 80px; height: 100px; flex-basis: calc-size(content, size + 15px); }
               </style>
               <div class="row">
                 <div id="auto_w" class="item"></div>
                 <div id="content_w" class="item">XXXX</div>
               </div>
               <div class="row">
                 <div id="pct_w" class="item"></div>
               </div>
               <div class="col">
                 <div id="col_auto" class="item"></div>
                 <div id="col_content" class="item">XX</div>
               </div>"#,
        );
        let auto_w = page.rect("auto_w");
        let content_w = page.rect("content_w");
        let pct_w = page.rect("pct_w");
        let col_auto = page.rect("col_auto");
        let col_content = page.rect("col_content");

        assert!(
            (auto_w[2] - 140.).abs() <= 0.5,
            "flex-basis calc-size(auto) must use definite width: {auto_w:?}"
        );
        assert!(
            (content_w[2] - 60.).abs() <= 0.5,
            "flex-basis calc-size(content) must ignore explicit width and measure content: {content_w:?}"
        );
        assert!(
            (pct_w[2] - 210.).abs() <= 0.5,
            "flex-basis calc-size(50%) mismatch: {pct_w:?}"
        );
        assert!(
            (col_auto[3] - 100.).abs() <= 0.5,
            "column flex-basis calc-size(auto) must use definite height: {col_auto:?}"
        );
        assert!(
            (col_content[3] - 35.).abs() <= 0.5,
            "column flex-basis calc-size(content) must ignore explicit height: {col_content:?}"
        );
    });
}

struct LangRecordingMeasurer {
    seen: Arc<Mutex<Vec<[u8; 4]>>>,
}

impl TextMeasurer for LangRecordingMeasurer {
    fn resolve(&self, families: &[String], request: FontRequest) -> FontKey {
        if let Ok(mut seen) = self.seen.lock() {
            seen.push(request.lang);
        }
        HeadlessMeasurer.resolve(families, request)
    }

    fn metrics(&self, font: FontKey, size: f32) -> FontMetrics {
        HeadlessMeasurer.metrics(font, size)
    }

    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        HeadlessMeasurer.shape(text, font, size)
    }

    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer> {
        self
    }
}

#[test]
fn resolved_element_lang_reaches_font_request_for_locl_shaping() {
    on_page(|| {
        let mut runtime = verve::Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            verve_dom::Options {
                viewport: (600., 400.),
                ..verve_dom::Options::default()
            },
        )
        .expect("install");
        let html = r#"<div lang="ja"><span>日本語</span></div>
                      <div lang="zh-Hans">简体中文</div>
                      <div lang="zh-Hant">繁體中文</div>
                      <div style="font-language-override: 'SRB'">Српски</div>"#;
        let json = serde_json::to_string(html).expect("json");
        runtime
            .eval(&format!("document.body.innerHTML = {json};"))
            .expect("eval");
        let update = document.update();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut engine = LayoutEngine::new(Arc::new(LangRecordingMeasurer {
            seen: Arc::clone(&seen),
        }));
        engine.update(&update.snapshot, &update.changes);
        let tags = seen.lock().expect("lock");
        assert!(tags.contains(&*b"JAN "), "missing JAN tag: {tags:?}");
        assert!(tags.contains(&*b"ZHS "), "missing ZHS tag: {tags:?}");
        assert!(tags.contains(&*b"ZHT "), "missing ZHT tag: {tags:?}");
        assert!(
            tags.contains(&*b"SRB "),
            "missing SRB override tag: {tags:?}"
        );
    });
}
