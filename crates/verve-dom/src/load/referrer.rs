//! What the requests of a document are referred from: its address, cut by the policy its
//! `Referrer-Policy` header, its last `<meta name="referrer">` or the asking element names
//! (`referrerpolicy`, `rel="noreferrer"`). What was said to the document itself is its
//! `document.referrer`.

use url::Url;
use verve::browser_net::{PageReferrer, RequestSource, policy_named, policy_of_headers};

use crate::Document;
use crate::dom::NodeId;
use crate::state::State;

impl Document {
    /// What opening the link, picture or media `target` by hand is asked from: its document's
    /// origin, and the address and policy its `Referer` follows.
    pub fn request_source(&self, target: NodeId) -> RequestSource {
        let state = self.state.borrow();
        RequestSource {
            origin: Some(state.document_origin(state.dom.node_document(target))),
            user_activated: true,
            referrer: state.page_referrer(target),
        }
    }
}

/// What a document's response and its own navigation said.
#[derive(Debug, Default)]
pub(crate) struct Referral {
    /// The policy of its `Referrer-Policy` header.
    policy: Option<String>,
    /// `document.referrer`.
    from: String,
}

impl Referral {
    /// Of a document that came from `came` with `headers`: `asked` is the page it was asked for
    /// from and the address it was asked at, when a page asked.
    pub(super) fn new(
        headers: &[(String, String)],
        came: &Url,
        asked: Option<&(PageReferrer, Url)>,
    ) -> Self {
        Self {
            policy: policy_of_headers(headers),
            from: asked.map_or_else(String::new, |(page, url)| page.said_to(url, came)),
        }
    }
}

/// The policy a `<meta name="referrer">` of `content` names, by its older names too.
pub(super) fn policy_of_meta(content: &str) -> Option<&'static str> {
    let content = content.trim_ascii();
    let old = |name: &str| content.eq_ignore_ascii_case(name);
    if old("never") {
        Some("no-referrer")
    } else if old("default") {
        Some("strict-origin-when-cross-origin")
    } else if old("always") {
        Some("unsafe-url")
    } else if old("origin-when-crossorigin") {
        Some("origin-when-cross-origin")
    } else {
        policy_named(content)
    }
}

impl State {
    /// `document.referrer`. A frame's document that was not fetched was made by the page around
    /// it, which is where it came from.
    pub(crate) fn document_referrer(&self, doc: NodeId) -> String {
        if let Some(referral) = self.referrals.get(&doc) {
            return referral.from.clone();
        }
        let origin = self.origin_document(doc);
        if origin == doc {
            return String::new();
        }
        let url = self.document_url(origin);
        self.page_referrer(origin)
            .map_or_else(String::new, |page| page.said_to(&url, &url))
    }

    /// The policy of the document `doc`: its last `<meta>`'s, else its header's, else, for a
    /// frame's document that was not fetched, the policy of the page around it.
    fn document_referrer_policy(&self, doc: NodeId) -> String {
        if let Some(policy) = self.meta_referrer_policy(doc) {
            return policy.to_owned();
        }
        if let Some(policy) = self.referrals.get(&doc).and_then(|r| r.policy.clone()) {
            return policy;
        }
        match self.origin_document(doc) {
            origin if origin != doc => self.document_referrer_policy(origin),
            _ => String::new(),
        }
    }

    /// Only the children of `<head>` are read: this is asked for each request of the page.
    fn meta_referrer_policy(&self, doc: NodeId) -> Option<&'static str> {
        let head = self.head_of(doc)?;
        self.dom
            .get(head)?
            .children()
            .iter()
            .filter_map(|&node| self.dom.get(node))
            .filter(|node| node.tag() == Some("meta"))
            .filter(|node| {
                node.attr("name")
                    .is_some_and(|name| name.trim_ascii().eq_ignore_ascii_case("referrer"))
            })
            .filter_map(|node| policy_of_meta(node.attr("content")?))
            .last()
    }

    /// Where the links and forms of `doc` go when they name no `target`: its first
    /// `<base target>`'s.
    pub(crate) fn base_target(&self, doc: NodeId) -> Option<String> {
        let head = self.head_of(doc)?;
        self.dom.get(head)?.children().iter().find_map(|&node| {
            let node = self.dom.get(node).filter(|n| n.tag() == Some("base"))?;
            node.attr("target").map(str::to_owned)
        })
    }

    fn head_of(&self, doc: NodeId) -> Option<NodeId> {
        let child = |parent: NodeId, tag: &str| {
            let mut children = self.dom.get(parent)?.children().iter().copied();
            children.find(|&node| self.dom.get(node).and_then(|n| n.tag()) == Some(tag))
        };
        child(child(doc, "html")?, "head")
    }

    /// The page the requests of `client` (an element, or a document itself) are referred from.
    /// `None` for a document of an opaque origin, which refers from nowhere.
    pub(crate) fn page_referrer(&self, client: NodeId) -> Option<PageReferrer> {
        let doc = self.dom.node_document(client);
        let origin = self.origin_document(doc);
        let url = self.document_url(origin);
        if !matches!(url.scheme(), "http" | "https") || self.document_origin(doc) == "null" {
            return None;
        }
        Some(PageReferrer {
            url: url.into(),
            policy: self
                .element_referrer_policy(client)
                .unwrap_or_else(|| self.document_referrer_policy(doc)),
        })
    }

    /// The policy the element itself names.
    fn element_referrer_policy(&self, element: NodeId) -> Option<String> {
        let node = self.dom.get(element)?;
        let tag = node.tag()?;
        let quiet = || {
            node.attr("rel").is_some_and(|rel| {
                rel.split_ascii_whitespace()
                    .any(|token| token.eq_ignore_ascii_case("noreferrer"))
            })
        };
        if matches!(tag, "a" | "area" | "form") && quiet() {
            return Some("no-referrer".to_owned());
        }
        matches!(tag, "a" | "area" | "img" | "iframe" | "link" | "script")
            .then(|| node.attr("referrerpolicy"))
            .flatten()
            .and_then(policy_named)
            .map(str::to_owned)
    }
}
