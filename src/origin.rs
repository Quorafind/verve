//! The WHATWG HTML `Origin` class: tuple origins `(scheme, host, port)` and unique opaque
//! origins, compared by same-origin and schemeful same-site, and extracted via `Origin.from()`.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsValue, heap::HeapObj, js_string,
    native_function::NativeFunctionPointer, property::PropertyDescriptor,
};
use boa_heap::Trace;

use crate::dom_events::web_class;
use crate::native::{arg, define_global, function, type_error};
use crate::world::{realm_data, set_realm_data};

/// Monotonic generator for distinct opaque origin identities across the process.
static NEXT_OPAQUE_ID: AtomicU64 = AtomicU64::new(1);

/// Allocates a fresh, globally unique identity for an opaque origin.
pub fn fresh_opaque_id() -> u64 {
    NEXT_OPAQUE_ID.fetch_add(1, Ordering::Relaxed)
}

/// A WHATWG HTML origin value: either a unique opaque origin or a `(scheme, host, port)` tuple.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum OriginValue {
    /// An opaque origin, equal only to itself.
    Opaque(u64),
    /// A tuple origin `(scheme, host, port)`.
    Tuple {
        /// Lower-cased URL scheme (e.g. `"https"`).
        scheme: String,
        /// Serialized host (domain, IPv4, or bracketed IPv6).
        host: String,
        /// Effective port (default port already resolved for special schemes).
        port: u16,
    },
}

impl OriginValue {
    /// Creates a new unique opaque origin.
    pub fn new_opaque() -> Self {
        Self::Opaque(fresh_opaque_id())
    }

    /// Computes the origin of `url` per WHATWG URL (`file:` and non-special schemes yield a new
    /// opaque origin; `blob:` inherits the nested URL's origin).
    pub fn from_url(url: &url::Url) -> Self {
        match url.origin() {
            url::Origin::Tuple(scheme, host, port) => Self::Tuple {
                scheme,
                host: host.to_string(),
                port,
            },
            url::Origin::Opaque(_) => Self::new_opaque(),
        }
    }

    /// Parses `input` as an absolute URL and returns its origin.
    pub fn parse(input: &str) -> Option<Self> {
        let url = url::Url::parse(input).ok()?;
        Some(Self::from_url(&url))
    }

    /// Whether this origin is opaque.
    pub fn is_opaque(&self) -> bool {
        matches!(self, Self::Opaque(_))
    }

    /// ASCII serialization per WHATWG HTML (`"null"` for opaque origins; omits default port for
    /// special schemes).
    pub fn serialize(&self) -> String {
        match self {
            Self::Opaque(_) => "null".to_owned(),
            Self::Tuple { scheme, host, port } => {
                let default_port = match scheme.as_str() {
                    "http" | "ws" => Some(80),
                    "https" | "wss" => Some(443),
                    "ftp" => Some(21),
                    _ => None,
                };
                if default_port == Some(*port) {
                    format!("{scheme}://{host}")
                } else {
                    format!("{scheme}://{host}:{port}")
                }
            }
        }
    }

    /// WHATWG "same origin" comparison.
    pub fn is_same_origin(&self, other: &Self) -> bool {
        self == other
    }

    /// The schemeful site of a tuple origin, serialized: its scheme and its registrable domain
    /// (`https://example.com` for `https://a.example.com:8443`), or its host when it has none
    /// (an IP address, `localhost`). `None` for an opaque origin.
    pub fn site(&self) -> Option<String> {
        match self {
            Self::Opaque(_) => None,
            Self::Tuple { scheme, host, .. } => {
                let domain = registrable_domain(host).unwrap_or_else(|| host.clone());
                Some(format!("{scheme}://{domain}"))
            }
        }
    }

    /// WHATWG "schemefully same site" comparison.
    pub fn is_same_site(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Opaque(a), Self::Opaque(b)) => a == b,
            (
                Self::Tuple {
                    scheme: s1,
                    host: h1,
                    ..
                },
                Self::Tuple {
                    scheme: s2,
                    host: h2,
                    ..
                },
            ) => {
                if s1 != s2 {
                    return false;
                }
                if h1 == h2 {
                    return true;
                }
                match (registrable_domain(h1), registrable_domain(h2)) {
                    (Some(a), Some(b)) => a == b,
                    _ => false,
                }
            }
            _ => false,
        }
    }
}

/// Host hook used by `Origin.from(value)` to extract origins from host-defined platform objects
/// (such as `Window`, `WindowProxy`, and hyperlink elements).
pub type HostOriginExtractor = fn(&JsValue, &mut Context) -> JsResult<Option<OriginValue>>;

#[derive(Clone, Copy)]
struct HostOriginHook(HostOriginExtractor);

/// Registers the host hook consulted by `Origin.from(value)` for host-owned objects.
pub fn set_host_origin_extractor(context: &mut Context, extractor: HostOriginExtractor) {
    context.insert_data(HostOriginHook(extractor));
}

/// Extracts the origin of the currently running realm's global object (worker or DOM window).
pub(crate) fn current_origin(context: &mut Context) -> Option<OriginValue> {
    let global = context.global_object();
    #[cfg(feature = "web-worker")]
    if let Some(origin) = crate::worker::scope::origin_value_of(&global, context) {
        return Some(origin);
    }
    if let Some(HostOriginHook(extractor)) = context.get_data::<HostOriginHook>().copied()
        && let Ok(Some(origin)) = extractor(&global.into(), context)
    {
        return Some(origin);
    }
    None
}

#[derive(Trace, JsData)]
struct OriginData {
    #[boa_heap(ignore)]
    value: OriginValue,
}

#[derive(Clone, Trace)]
struct OriginProto(HeapObj);

fn make_origin(prototype: &JsObject, _: &[JsValue], context: &mut Context) -> JsResult<JsObject> {
    Ok(JsObject::from_proto_and_data_in(
        prototype.clone(),
        OriginData {
            value: OriginValue::new_opaque(),
        },
        context.heap_mut(),
    ))
}

fn new_origin(context: &mut Context, value: OriginValue) -> JsResult<JsValue> {
    let proto = realm_data::<OriginProto>(context)
        .map(|p| p.0.to_js_object())
        .ok_or_else(|| type_error("Origin is not installed in this realm"))?;
    Ok(JsObject::from_proto_and_data_in(proto, OriginData { value }, context.heap_mut()).into())
}

fn origin_of(value: &JsValue, message: &str) -> JsResult<OriginValue> {
    let object = value.as_object().ok_or_else(|| type_error(message))?;
    let data = object
        .downcast_ref::<OriginData>()
        .ok_or_else(|| type_error(message))?;
    Ok(data.value.clone())
}

fn origin_from(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let value = arg(args, 0);
    if let Some(text) = value.as_string() {
        let input = text.to_std_string_lossy();
        let origin = OriginValue::parse(&input).ok_or_else(|| {
            type_error(format!(
                "Failed to execute 'from' on 'Origin': Invalid URL '{input}'."
            ))
        })?;
        return new_origin(context, origin);
    }
    if let Some(object) = value.as_object() {
        if let Some(data) = object.downcast_ref::<OriginData>() {
            return new_origin(context, data.value.clone());
        }
        if let Some(url) = crate::url::url_of(&value) {
            return new_origin(context, OriginValue::from_url(&url));
        }
        if let Some(origin) = crate::dom_events::event_origin(&value) {
            return new_origin(context, origin);
        }
        #[cfg(feature = "web-worker")]
        if let Some(origin) = crate::worker::scope::origin_value_of(&object, context) {
            return new_origin(context, origin);
        }
        if let Some(HostOriginHook(extractor)) = context.get_data::<HostOriginHook>().copied()
            && let Some(origin) = extractor(&value, context)?
        {
            return new_origin(context, origin);
        }
    }
    Err(type_error(
        "Failed to execute 'from' on 'Origin': Value cannot be converted to an Origin.",
    ))
}

const ORIGIN_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("isSameOrigin", 1, |this, args, _| {
        let left = origin_of(
            this,
            "Failed to execute 'isSameOrigin' on 'Origin': Illegal invocation",
        )?;
        let right = origin_of(
            &arg(args, 0),
            "Failed to execute 'isSameOrigin' on 'Origin': parameter 1 is not of type 'Origin'.",
        )?;
        Ok(left.is_same_origin(&right).into())
    }),
    ("isSameSite", 1, |this, args, _| {
        let left = origin_of(
            this,
            "Failed to execute 'isSameSite' on 'Origin': Illegal invocation",
        )?;
        let right = origin_of(
            &arg(args, 0),
            "Failed to execute 'isSameSite' on 'Origin': parameter 1 is not of type 'Origin'.",
        )?;
        Ok(left.is_same_site(&right).into())
    }),
];

type Accessor = (
    &'static str,
    NativeFunctionPointer,
    Option<NativeFunctionPointer>,
);

const ORIGIN_ACCESSORS: &[Accessor] = &[(
    "opaque",
    |this, _, _| {
        let value = origin_of(
            this,
            "Failed to read the 'opaque' property from 'Origin': Illegal invocation",
        )?;
        Ok(value.is_opaque().into())
    },
    None,
)];

/// Installs the global `Origin` interface into the running realm.
pub(crate) fn install(context: &mut Context) -> JsResult<()> {
    let (constructor, prototype) = web_class(
        context,
        "Origin",
        0,
        make_origin,
        None,
        ORIGIN_METHODS,
        ORIGIN_ACCESSORS,
    )?;
    set_realm_data(context, OriginProto(HeapObj::from_js_object(prototype)));
    let from = function(context, "from", 1, origin_from);
    constructor.define_property_or_throw(
        js_string!("from"),
        PropertyDescriptor::builder()
            .value(from)
            .writable(true)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    define_global(context, "Origin", constructor)?;
    Ok(())
}

// ─── Registrable domain (eTLD+1) ────────────────────────────────────────────────────────────

/// Common two-label public suffixes for schemeful same-site comparison without a full PSL crate.
const TWO_LABEL_PUBLIC_SUFFIXES: &[&str] = &[
    "ac.cn",
    "ac.id",
    "ac.il",
    "ac.in",
    "ac.jp",
    "ac.kr",
    "ac.nz",
    "ac.uk",
    "ac.za",
    "appspot.com",
    "asn.au",
    "azurewebsites.net",
    "cloudfront.net",
    "co.id",
    "co.il",
    "co.in",
    "co.jp",
    "co.kr",
    "co.nz",
    "co.uk",
    "co.za",
    "com.ar",
    "com.au",
    "com.br",
    "com.cn",
    "com.es",
    "com.fr",
    "com.hk",
    "com.mx",
    "com.my",
    "com.pl",
    "com.ru",
    "com.sg",
    "com.tr",
    "com.tw",
    "com.ua",
    "ed.jp",
    "edu.ar",
    "edu.au",
    "edu.br",
    "edu.cn",
    "edu.es",
    "edu.hk",
    "edu.mx",
    "edu.my",
    "edu.pl",
    "edu.sg",
    "edu.tr",
    "edu.tw",
    "edu.ua",
    "firebaseapp.com",
    "fly.dev",
    "github.io",
    "gitlab.io",
    "go.id",
    "go.jp",
    "go.kr",
    "gob.es",
    "gob.mx",
    "gov.ar",
    "gov.au",
    "gov.br",
    "gov.cn",
    "gov.hk",
    "gov.il",
    "gov.in",
    "gov.my",
    "gov.pl",
    "gov.sg",
    "gov.tr",
    "gov.tw",
    "gov.ua",
    "gov.uk",
    "gov.za",
    "govt.nz",
    "gr.jp",
    "herokuapp.com",
    "id.au",
    "ltd.uk",
    "me.uk",
    "ne.jp",
    "ne.kr",
    "net.au",
    "net.br",
    "net.cn",
    "net.hk",
    "net.in",
    "net.my",
    "net.nz",
    "net.pl",
    "net.ru",
    "net.sg",
    "net.tw",
    "netlify.app",
    "onrender.com",
    "or.id",
    "or.jp",
    "or.kr",
    "org.ar",
    "org.au",
    "org.br",
    "org.cn",
    "org.es",
    "org.hk",
    "org.il",
    "org.in",
    "org.mx",
    "org.my",
    "org.nz",
    "org.pl",
    "org.ru",
    "org.sg",
    "org.tr",
    "org.tw",
    "org.ua",
    "org.uk",
    "org.za",
    "pages.dev",
    "plc.uk",
    "vercel.app",
    "web.app",
    "workers.dev",
];

/// Computes the registrable domain (eTLD+1) of a serialized host, or `None` for IP addresses,
/// single-label hosts, and bare public suffixes.
fn registrable_domain(host: &str) -> Option<String> {
    if host.is_empty() || host.starts_with('[') || host.parse::<Ipv4Addr>().is_ok() {
        return None;
    }
    let (trimmed, trailing_dot) = match host.strip_suffix('.') {
        Some(rest) => (rest, true),
        None => (host, false),
    };
    let labels: Vec<&str> = trimmed.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|label| label.is_empty()) {
        return None;
    }
    let suffix_len =
        if labels.len() >= 3 && labels[labels.len() - 3..].join(".") == "s3.amazonaws.com" {
            3
        } else {
            let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
            if TWO_LABEL_PUBLIC_SUFFIXES
                .binary_search(&last_two.as_str())
                .is_ok()
            {
                2
            } else {
                1
            }
        };
    if labels.len() <= suffix_len {
        return None;
    }
    let mut domain = labels[labels.len() - (suffix_len + 1)..].join(".");
    if trailing_dot {
        domain.push('.');
    }
    Some(domain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_suffix_table_is_sorted_and_unique() {
        for pair in TWO_LABEL_PUBLIC_SUFFIXES.windows(2) {
            assert!(
                pair[0] < pair[1],
                "TWO_LABEL_PUBLIC_SUFFIXES out of order: {} >= {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn a_site_is_the_scheme_and_the_registrable_domain() {
        let site = |input: &str| OriginValue::parse(input).and_then(|origin| origin.site());
        assert_eq!(
            site("https://a.b.example.com:8443").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            site("http://sub.site.co.uk").as_deref(),
            Some("http://site.co.uk")
        );
        assert_eq!(
            site("http://127.0.0.1:8000").as_deref(),
            Some("http://127.0.0.1")
        );
        assert_eq!(OriginValue::new_opaque().site(), None);
    }

    #[test]
    fn registrable_domain_edge_cases() {
        assert_eq!(
            registrable_domain("a.example").as_deref(),
            Some("a.example")
        );
        assert_eq!(
            registrable_domain("a.a.example").as_deref(),
            Some("a.example")
        );
        assert_eq!(
            registrable_domain("sub.site.co.uk").as_deref(),
            Some("site.co.uk")
        );
        assert_eq!(registrable_domain("co.uk"), None);
        assert_eq!(
            registrable_domain("a.github.io").as_deref(),
            Some("a.github.io")
        );
        assert_eq!(registrable_domain("github.io"), None);
        assert_eq!(registrable_domain("localhost"), None);
        assert_eq!(registrable_domain("127.0.0.1"), None);
        assert_eq!(registrable_domain("[::1]"), None);
        assert_eq!(
            registrable_domain("sub.a.example.").as_deref(),
            Some("a.example.")
        );
    }
}
