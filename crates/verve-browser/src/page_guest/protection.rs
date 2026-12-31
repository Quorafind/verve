//! Profile 的过滤索引由各标签共享，顶层站点只在导航时绑定。

use std::sync::Arc;

use url::Url;
use verve::browser_net::{RequestFilter, ResourceType};
use verve_extensions::{DnrDecision, DnrEngine};

use crate::protection::{PageSite, Protection};

struct PageFilter {
    site: PageSite,
    initiator: Option<Url>,
    protection: Protection,
    dnr: DnrEngine,
}

pub(super) fn install(
    runtime: &mut verve::Runtime,
    protection: Protection,
    dnr: DnrEngine,
) {
    runtime.set_request_filter(Some(Arc::new(PageFilter {
        site: PageSite::default(),
        initiator: None,
        protection,
        dnr,
    })));
}

impl RequestFilter for PageFilter {
    fn for_document(&self, url: &Url) -> Arc<dyn RequestFilter> {
        Arc::new(Self {
            site: PageSite::from_url(url),
            initiator: Some(url.clone()),
            protection: self.protection.clone(),
            dnr: self.dnr.clone(),
        })
    }

    fn blocks(&self, url: &Url, kind: ResourceType) -> bool {
        if let Some(decision) = self.dnr.evaluate(url, self.initiator.as_ref(), kind, -1) {
            match decision {
                DnrDecision::Block { .. } => return true,
                DnrDecision::Allow => return false,
                DnrDecision::Redirect { .. } | DnrDecision::ModifyHeaders { .. } => {}
            }
        }
        self.protection.blocks(&self.site, url, kind)
    }

    fn blocks_hint(&self, url: &Url) -> bool {
        self.protection.blocks_hint(&self.site, url)
    }
}

#[cfg(test)]
mod tests;
