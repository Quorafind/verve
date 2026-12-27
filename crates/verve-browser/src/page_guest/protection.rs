//! Profile 的过滤索引由各标签共享，顶层站点只在导航时绑定。

use std::sync::Arc;

use url::Url;
use verve::browser_net::{RequestFilter, ResourceType};

use crate::protection::{PageSite, Protection};

struct PageFilter {
    site: PageSite,
    protection: Protection,
}

pub(super) fn install(runtime: &mut verve::Runtime, protection: Protection) {
    runtime.set_request_filter(Some(Arc::new(PageFilter {
        site: PageSite::default(),
        protection,
    })));
}

impl RequestFilter for PageFilter {
    fn for_document(&self, url: &Url) -> Arc<dyn RequestFilter> {
        Arc::new(Self {
            site: PageSite::from_url(url),
            protection: self.protection.clone(),
        })
    }

    fn blocks(&self, url: &Url, kind: ResourceType) -> bool {
        self.protection.blocks(&self.site, url, kind)
    }

    fn blocks_hint(&self, url: &Url) -> bool {
        self.protection.blocks_hint(&self.site, url)
    }
}

#[cfg(test)]
mod tests;
