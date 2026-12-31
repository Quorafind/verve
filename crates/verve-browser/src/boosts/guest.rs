//! 在标签的页面线程提交 Boost，主窗口从不等待脚本执行。

use super::{Job, Reply, TabSession, WebPageGuest};
use crate::boosts::{Submission, origin};

const SHEET: &str = "verve-boost";

impl TabSession {
    /// 仅修改已提交文档。任务排在当前隔离实例上，导航后不会移交给新文档。
    pub(crate) fn submit_boost(
        &self,
        site: String,
        css: String,
        script: Option<String>,
    ) -> Submission {
        let (tx, result) = async_channel::bounded(1);
        let mut job = 0;
        if let Some(renderer) = self.renderer.as_ref().filter(|_| self.committed) {
            job = renderer.request(Job::Boost { site, css, script }, move |reply| {
                if let Reply::Boost(result) = reply {
                    let _ = tx.try_send(result);
                }
            });
        }
        Submission { job, result }
    }
}

impl WebPageGuest {
    #[cfg(all(test, feature = "gpui"))]
    pub(crate) fn load_boost_fixture(&mut self) {
        self.document.load_html(
            &mut self.runtime,
            "https://boost.test/read",
            "<!doctype html><style>body { margin: 0 } #ad { display:block; width:180px; height:80px }</style>\
             <aside id=ad>Hide me</aside><script>window.clicks=0;document.onclick=()=>window.clicks++</script>",
        );
        self.collect_load_events();
        self.publish.needs_publish = true;
    }

    pub(in crate::page_guest) fn apply_boost(
        &mut self,
        site: &str,
        css: &str,
        script: Option<&str>,
    ) -> Result<(), String> {
        if self.lifecycle.frozen
            || self.document.awaiting_commit()
            || origin(&self.document.url()).as_deref() != Some(site)
        {
            return Err("The page changed before the Boost could apply.".to_owned());
        }
        // 用户样式表的 !important 优先级高于页面内联样式，不经过页面可改写的 DOM API。
        if css.is_empty() {
            verve_dom::remove_stylesheet(self.runtime.context(), SHEET);
        } else {
            verve_dom::insert_stylesheet(self.runtime.context(), SHEET, css, true);
        }
        self.publish.needs_publish = true;
        if let Some(source) = script {
            self.note_activity();
            self.flush_viewport();
            self.runtime.eval(source).map_err(|err| err.to_string())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use verve_layout::HeadlessMeasurer;

    use super::*;
    use crate::cookies::BrowserCookies;
    use crate::page_guest::PageConfig;

    fn guest() -> WebPageGuest {
        WebPageGuest::new(PageConfig {
            viewport: (640., 480.),
            scale: 1.,
            dark: false,
            visible: true,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: BrowserCookies::new(),
            remote_fonts: false,
            frame_waker: None,
            live_videos: None,
        })
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn renderer_pick_rechecks_origin_and_current_hit() {
        use verve::isolate::Guest;

        let mut guest = guest();
        guest.document.load_html(
            &mut guest.runtime,
            "https://example.test/read",
            "<!doctype html><style>body{margin:0} aside{display:block;width:180px;height:80px}</style><aside id=ad>Ad</aside>",
        );
        guest.tick();
        guest.publish(1, true).expect("first frame");
        let node = {
            let dom = guest.document.dom();
            dom.query(dom.document, "#ad").expect("visible aside")
        };
        let pick = |site: &str, point| Job::PickBoost {
            site: site.to_owned(),
            node,
            point,
        };
        let site = "https://example.test";
        assert!(matches!(
            pick(site, [50., 50.]).apply(&mut guest),
            Reply::PickBoost(Some(_))
        ));
        assert!(matches!(
            pick("https://other.test", [50., 50.]).apply(&mut guest),
            Reply::PickBoost(None)
        ));
        assert!(matches!(
            pick(site, [300., 50.]).apply(&mut guest),
            Reply::PickBoost(None)
        ));
    }

    #[test]
    fn picker_respects_page_bounds_and_only_hides_a_body_descendant() {
        use crate::boosts::pick_at;
        use verve_dom::Rect;
        use verve_layout::LayoutEngine;

        let mut guest = guest();
        guest.document.load_html(
            &mut guest.runtime,
            "https://example.test/read",
            "<!doctype html><style>body{margin:0} aside{display:block;width:180px;height:80px}</style><aside id=ad>Hide me</aside>",
        );
        let update = guest.document.update();
        let snapshot = &update.snapshot;
        let mut layout = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        layout.update(snapshot, &update.changes);
        let list = layout.ensure_display_list();
        let viewport = Rect::new(0., 0., 640., 480.);
        let pick = |point| pick_at(snapshot, &list, &|_| None, viewport, point);
        let (node, bounds) = pick([50., 50.]).expect("visible aside");
        assert_eq!(snapshot.dom.query(snapshot.dom.document, "#ad"), Some(node));
        assert!(bounds.contains(50., 50.));
        assert!(pick([200., 50.]).is_none());
        assert!(pick([-1., 50.]).is_none());
    }

    #[test]
    fn boosts_apply_and_reset_native_user_css_on_the_committed_origin_only() {
        let mut guest = guest();
        guest.document.load_html(
            &mut guest.runtime,
            "https://example.test/read",
            "<!doctype html><aside style='display:block!important'>ad</aside>",
        );
        let site = "https://example.test";
        let css = "aside { display: none !important }";
        let script = Some("window.boostRuns = (window.boostRuns || 0) + 1");
        let display = "getComputedStyle(document.querySelector('aside')).display";
        assert!(
            guest
                .apply_boost("http://example.test", css, script)
                .is_err()
        );
        assert_eq!(guest.eval_string(display).as_deref(), Ok("block"));
        guest.apply_boost(site, css, script).expect("site matched");
        assert_eq!(guest.eval_string(display).as_deref(), Ok("none"));
        guest.apply_boost(site, "", None).expect("reset");
        assert_eq!(guest.eval_string(display).as_deref(), Ok("block"));
        assert_eq!(guest.eval_string("window.boostRuns").as_deref(), Ok("1"));
    }
}
