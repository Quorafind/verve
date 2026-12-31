//! 查找会话：计数、滚动、随页面更新，以及和页面选区的衔接。

use verve::Runtime;
use verve_dom::Document;
use verve_page::{Find, FindReport, FindRequest, FindStep, PageLayout};

use super::layout::{eval_text, on_page, setup};

const PAGE: &str = r#"<!doctype html><style>body { margin: 0; } div { height: 1000px; }</style>
    <p id="one">First story: the <b>sto</b>ry begins.</p><div></div>
    <p id="two">Second Story</p><div></div><p id="last">Last story</p>"#;

struct Page {
    runtime: Runtime,
    document: Document,
    layout: PageLayout,
    find: Find,
}

impl Page {
    fn new() -> Self {
        let (runtime, document, layout) = setup(PAGE);
        Self {
            runtime,
            document,
            layout,
            find: Find::default(),
        }
    }

    fn request(&mut self, request: &FindRequest) -> (u32, u32) {
        let FindReport { active, total } =
            self.find
                .search(&mut self.runtime, &self.document, &mut self.layout, request);
        (active, total)
    }

    fn step(&mut self, query: &str, step: FindStep) -> (u32, u32) {
        self.request(&FindRequest {
            query: query.into(),
            match_case: false,
            step,
        })
    }

    fn finish(&mut self, select: bool) {
        self.find
            .finish(&mut self.runtime, &self.document, &mut self.layout, select);
    }

    fn eval(&mut self, script: &str) -> String {
        eval_text(&mut self.runtime, script)
    }
}

#[test]
fn stepping_wraps_around_and_brings_each_match_into_view() {
    on_page(|| {
        let mut page = Page::new();
        assert_eq!(page.step("story", FindStep::Update), (1, 4));
        assert_eq!(page.eval("String(scrollY)"), "0");
        assert_eq!(page.step("story", FindStep::Next), (2, 4));
        assert_eq!(page.step("story", FindStep::Next), (3, 4));
        let in_view = "(r => String(r.top >= 0 && r.bottom <= innerHeight))(document.getElementById('two').getBoundingClientRect())";
        assert_eq!(page.eval(in_view), "true");
        // 继续输入时停在原处，不跳回开头。
        assert_eq!(page.step("stor", FindStep::Update), (3, 4));
        assert_eq!(page.step("story", FindStep::Update), (3, 4));
        assert_eq!(page.step("story", FindStep::Next), (4, 4));
        assert_eq!(page.step("story", FindStep::Next), (1, 4));
        assert_eq!(page.step("story", FindStep::Previous), (4, 4));
        let exact = FindRequest {
            query: "Story".into(),
            match_case: true,
            step: FindStep::Update,
        };
        assert_eq!(page.request(&exact), (1, 1));
        assert_eq!(page.step("absent", FindStep::Next), (0, 0));
        assert_eq!(page.step("", FindStep::Update), (0, 0));
        assert!(!page.find.is_active());
    });
}

#[test]
fn closing_selects_the_match_and_searching_again_resumes_from_it() {
    on_page(|| {
        let mut page = Page::new();
        page.step("story", FindStep::Update);
        page.step("story", FindStep::Next);
        page.finish(true);
        assert_eq!(page.eval("String(getSelection())"), "story");
        assert_eq!(page.step("story", FindStep::Update), (2, 4));
        page.finish(true);
        assert_eq!(page.step("story", FindStep::Next), (3, 4));
        page.finish(true);
        assert_eq!(page.step("story", FindStep::Previous), (2, 4));
        page.finish(false);
        page.eval("getSelection().removeAllRanges(); scrollTo(0, 0); ''");
        assert_eq!(page.step("story", FindStep::Next), (1, 4));
    });
}

#[test]
fn page_changes_refresh_the_count_without_scrolling() {
    on_page(|| {
        let mut page = Page::new();
        page.step("story", FindStep::Update);
        page.step("story", FindStep::Next);
        assert_eq!(page.find.due(&page.layout), None);
        page.eval("document.getElementById('one').firstChild.data = 'First: the '; document.body.offsetWidth; ''");
        let wait = page.find.due(&page.layout).expect("content changed");
        assert!(
            page.find
                .refresh(&page.document, &mut page.layout)
                .is_none(),
            "refreshes are throttled"
        );
        std::thread::sleep(wait);
        let report = page.find.refresh(&page.document, &mut page.layout);
        assert_eq!(
            report,
            Some(FindReport {
                active: 1,
                total: 3
            })
        );
        assert_eq!(page.eval("String(scrollY)"), "0");
        assert_eq!(page.find.due(&page.layout), None);
    });
}
