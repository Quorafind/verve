//! The `Referer` a page's request goes with, as the Referrer Policy standard decides it: the
//! request's referrer (by default the page's address, its client's), stripped of credentials
//! and fragment, then cut by the policy (by default `strict-origin-when-cross-origin`, as
//! Chromium's) for the address each hop goes to.

/// The page a request is referred from, and the policy that says how much of its address goes
/// along: empty for the default one.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PageReferrer {
    pub url: String,
    pub policy: String,
}

impl PageReferrer {
    /// What a document fetched from `asked` that came from `came` was referred by
    /// (`document.referrer`): empty when nothing was said.
    pub fn said_to(&self, asked: &url::Url, came: &url::Url) -> String {
        let mut referrer = Referrer::of("client", &self.policy, &self.url);
        let mut said = Referrer::hop(&mut referrer, asked);
        if asked != came {
            said = Referrer::hop(&mut referrer, came);
        }
        said.unwrap_or_default()
    }
}

/// The policy `Referrer-Policy` headers name: the last token of theirs that is one.
pub fn policy_of_headers(headers: &[(String, String)]) -> Option<String> {
    headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("referrer-policy"))
        .flat_map(|(_, value)| value.split(','))
        .filter_map(policy_named)
        .next_back()
        .map(str::to_owned)
}

/// The policy `token` names, if it is one.
pub fn policy_named(token: &str) -> Option<&'static str> {
    let token = token.trim_ascii();
    POLICIES
        .into_iter()
        .find(|policy| policy.eq_ignore_ascii_case(token))
}

/// What a request remembers to decide its `Referer` by at each hop.
#[derive(Clone)]
pub(super) struct Referrer {
    url: url::Url,
    policy: String,
}

impl Referrer {
    /// The referrer of a request whose `referrer` is `given` (`about:client`, empty, or an
    /// address) and whose policy is `policy`, made for the page at `page` (empty: none). `None`
    /// when it has none: no page, `no-referrer`, or a page that is not `http(s)`.
    pub(super) fn of(given: &str, policy: &str, page: &str) -> Option<Self> {
        let page = url::Url::parse(page).ok()?;
        let url = match given {
            "" => return None,
            "about:client" | "client" => page,
            // An address of another origin than the page's is the page's own.
            other => url::Url::parse(other)
                .ok()
                .filter(|url| url.origin() == page.origin())
                .unwrap_or(page),
        };
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        Some(Self {
            url,
            policy: policy.to_owned(),
        })
    }

    /// Takes the policy a redirect's `Referrer-Policy` names, if it names one: its last token
    /// that is a policy.
    pub(super) fn adopt(&mut self, headers: &[(String, String)]) {
        if let Some(policy) = policy_of_headers(headers) {
            self.policy = policy;
        }
    }

    /// The `Referer` of a hop to `to`, as the standard's main fetch decides it at each hop: what
    /// it decides is the request's referrer from then on, and none is none for good.
    pub(super) fn hop(referrer: &mut Option<Self>, to: &url::Url) -> Option<String> {
        let decided = referrer.as_ref()?.header(to);
        match decided.as_deref().map(url::Url::parse) {
            Some(Ok(url)) => {
                if let Some(referrer) = referrer {
                    referrer.url = url;
                }
            }
            _ => *referrer = None,
        }
        decided
    }

    /// The `Referer` for a hop to `to`, or none.
    pub(super) fn header(&self, to: &url::Url) -> Option<String> {
        let mut full = self.url.clone();
        let _ = full.set_username("");
        let _ = full.set_password(None);
        full.set_fragment(None);
        let origin = format!("{}/", self.url.origin().ascii_serialization());
        let full = if full.as_str().len() > 4096 {
            origin.clone()
        } else {
            full.to_string()
        };
        let same = self.url.origin() == to.origin();
        let downgrade = trustworthy(&self.url) && !trustworthy(to);
        match self.policy.as_str() {
            "no-referrer" => None,
            "unsafe-url" => Some(full),
            "origin" => Some(origin),
            "same-origin" => same.then_some(full),
            "origin-when-cross-origin" => Some(if same { full } else { origin }),
            "no-referrer-when-downgrade" => (!downgrade).then_some(full),
            "strict-origin" => (!downgrade).then_some(origin),
            _ if same => Some(full),
            _ => (!downgrade).then_some(origin),
        }
    }
}

/// The referrer policies there are.
const POLICIES: [&str; 8] = [
    "no-referrer",
    "no-referrer-when-downgrade",
    "same-origin",
    "origin",
    "strict-origin",
    "origin-when-cross-origin",
    "strict-origin-when-cross-origin",
    "unsafe-url",
];

/// Whether `url` is potentially trustworthy: `https`, `wss`, or the loopback.
pub(super) fn trustworthy(url: &url::Url) -> bool {
    if matches!(url.scheme(), "https" | "wss") {
        return true;
    }
    match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to(text: &str) -> url::Url {
        url::Url::parse(text).unwrap()
    }

    #[test]
    fn a_page_sends_its_address_to_its_origin_and_its_origin_elsewhere() {
        let page = "https://u:p@a.test/x/page?q=1#f";
        let referrer = Referrer::of("about:client", "", page).unwrap();
        assert_eq!(
            referrer.header(&to("https://a.test/y")).as_deref(),
            Some("https://a.test/x/page?q=1")
        );
        assert_eq!(
            referrer.header(&to("https://b.test/")).as_deref(),
            Some("https://a.test/")
        );
        assert_eq!(referrer.header(&to("http://b.test/")), None);
        let unsafe_url = Referrer::of("about:client", "unsafe-url", page).unwrap();
        assert_eq!(
            unsafe_url.header(&to("http://b.test/")).as_deref(),
            Some("https://a.test/x/page?q=1")
        );
        assert!(Referrer::of("", "", page).is_none());
        assert!(Referrer::of("about:client", "", "about:blank").is_none());
        // A redirect's policy is the request's from then on: its last one that is a policy.
        let mut hops = Referrer::of("about:client", "", page);
        let said = [("referrer-policy".to_owned(), "origin, bogus".to_owned())];
        hops.as_mut().unwrap().adopt(&said);
        assert_eq!(
            Referrer::hop(&mut hops, &to("https://a.test/")).as_deref(),
            Some("https://a.test/")
        );
        // What a hop decided is the referrer of the next: the origin stays the origin.
        let said = [("referrer-policy".to_owned(), "unsafe-url".to_owned())];
        hops.as_mut().unwrap().adopt(&said);
        assert_eq!(
            Referrer::hop(&mut hops, &to("http://b.test/")).as_deref(),
            Some("https://a.test/")
        );
        // None is none for good.
        let mut none = Referrer::of("about:client", "no-referrer", page);
        assert_eq!(Referrer::hop(&mut none, &to("https://a.test/")), None);
        assert!(none.is_none());
        let other = Referrer::of("https://b.test/z", "unsafe-url", page).unwrap();
        assert_eq!(
            other.header(&to("https://a.test/")).as_deref(),
            Some("https://a.test/x/page?q=1")
        );
    }
}
