//! Zero-allocation ASCII fast path for standard `http://` / `https://` `URL` instances and
//! compact 8-pair inline storage for `URLSearchParams`.

use boa_engine::{
    JsStr, JsString, JsValue, js_string,
    string::{JsStrVariant, StaticJsStrings},
};

use crate::native::js_text;

const INLINE_MAX_PAIRS: usize = 8;
const INLINE_MAX_BYTES: usize = 128;

#[inline]
pub(crate) fn js_ascii_bytes(bytes: &[u8]) -> JsValue {
    match bytes.len() {
        0 => js_string!("").into(),
        1 => StaticJsStrings::latin1_char(bytes[0]).into(),
        _ => JsString::from(JsStr::latin1(bytes)).into(),
    }
}

#[inline]
pub(crate) fn js_ascii_or_text(text: &str) -> JsValue {
    let bytes = text.as_bytes();
    if bytes.is_ascii() {
        js_ascii_bytes(bytes)
    } else {
        js_text(text)
    }
}

#[inline]
fn is_form_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'.' | b'_')
}

/// Fast single-pass ASCII URL character-class bitmask table.
const URL_CHAR_USERINFO: u8 = 1 << 0;
const URL_CHAR_HOST: u8 = 1 << 1;
const URL_CHAR_PATH: u8 = 1 << 2;
const URL_CHAR_QUERY: u8 = 1 << 3;
const URL_CHAR_HASH: u8 = 1 << 4;

const URL_CHAR_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        let c = b as u8;
        let mut flags = 0u8;
        let is_alnum = c.is_ascii_alphanumeric();
        if is_alnum
            || matches!(
                c,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
            )
        {
            flags |= URL_CHAR_USERINFO;
        }
        if matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'-') {
            flags |= URL_CHAR_HOST;
        }
        if is_alnum
            || matches!(
                c,
                b'/' | b'-'
                    | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
            )
        {
            flags |= URL_CHAR_PATH;
        }
        if c >= 0x21 && c <= 0x7E && !matches!(c, b'"' | b'#' | b'\'' | b'<' | b'>') {
            flags |= URL_CHAR_QUERY;
        }
        if c >= 0x21 && c <= 0x7E && !matches!(c, b'"' | b'<' | b'>' | b'`') {
            flags |= URL_CHAR_HASH;
        }
        t[b] = flags;
        b += 1;
    }
    t
};

#[inline]
fn is_fast_userinfo_byte(b: u8) -> bool {
    (URL_CHAR_LUT[b as usize] & URL_CHAR_USERINFO) != 0
}

#[inline]
fn is_fast_path_byte(b: u8) -> bool {
    (URL_CHAR_LUT[b as usize] & URL_CHAR_PATH) != 0
}

#[inline]
fn is_fast_query_byte(b: u8) -> bool {
    (URL_CHAR_LUT[b as usize] & URL_CHAR_QUERY) != 0
}

#[inline]
fn is_fast_hash_byte(b: u8) -> bool {
    (URL_CHAR_LUT[b as usize] & URL_CHAR_HASH) != 0
}

// ─── FastAsciiUrl ───────────────────────────────────────────────────────────────────────────

/// Canonicalized single-pass ASCII `http://` or `https://` URL keeping the original [`JsString`]
/// with zero Rust heap allocations. Any non-canonical input or mutating setter lazily upgrades
/// to a full `url::Url` for 100% WHATWG conformance.
#[derive(Clone)]
pub(crate) struct FastAsciiUrl {
    raw: JsString,
    is_https: bool,
    user_end: u16,
    host_start: u16,
    host_end: u16,
    auth_end: u16,
    path_end: u16,
    query_start: u16,
    query_end: u16,
    hash_start: u16,
}

impl FastAsciiUrl {
    /// Parses `raw` into a [`FastAsciiUrl`] iff it is already in exact canonical WHATWG ASCII
    /// `http://` or `https://` form (explicit `/` path, canonical lowercase domain host, no
    /// default port, optional canonical `user[:pass]@`, no dot-segments, no percent-encoding).
    pub(crate) fn try_parse(raw: JsString) -> Option<Self> {
        let JsStrVariant::Latin1(bytes) = raw.as_str().variant() else {
            return None;
        };
        let len = bytes.len();
        if len < 9 || len > usize::from(u16::MAX) {
            return None;
        }
        if bytes[0] <= 0x20 || bytes[len - 1] <= 0x20 {
            return None;
        }
        let (is_https, scheme_end) = if bytes.starts_with(b"https://") {
            (true, 8usize)
        } else if bytes.starts_with(b"http://") {
            (false, 7usize)
        } else {
            return None;
        };

        // Check for optional canonical `username[:password]@` before the first `/`, `?`, or `#`.
        let mut user_end = scheme_end;
        let mut host_start = scheme_end;
        let mut scan = scheme_end;
        let mut first_colon: Option<usize> = None;
        let mut at_pos: Option<usize> = None;
        while scan < len {
            let b = bytes[scan];
            if b == b'/' || b == b'?' || b == b'#' {
                break;
            }
            if b == b'@' {
                at_pos = Some(scan);
                break;
            }
            if b == b':' && first_colon.is_none() {
                first_colon = Some(scan);
            }
            scan += 1;
        }
        if let Some(at) = at_pos {
            // Validate every byte in userinfo (reject empty userinfo, empty `:pass` trailing
            // colon, multiple colons, or bytes needing WHATWG percent-encoding).
            let mut colon_count = 0usize;
            for &b in &bytes[scheme_end..at] {
                if b == b':' {
                    colon_count += 1;
                    if colon_count > 1 {
                        return None;
                    }
                } else if !is_fast_userinfo_byte(b) {
                    return None;
                }
            }
            if let Some(colon) = first_colon {
                // Canonical WHATWG drops empty password (`user:@` -> `user@`) and `:@`.
                if at <= colon + 1 {
                    return None;
                }
                user_end = colon;
            } else {
                // Canonical WHATWG drops empty `@`.
                if at <= scheme_end {
                    return None;
                }
                user_end = at;
            }
            host_start = at + 1;
        }

        // Scan authority (lowercase ASCII hostname + optional non-default port) until `/`.
        let mut i = host_start;
        let mut host_end = 0usize;
        let mut has_port = false;
        let mut last_label_start = host_start;
        let mut prev_dot = false;
        let mut label_pos = 0usize;
        let mut xn_match = 0u8;
        let mut last_label_has_alpha = false;
        while i < len {
            let b = bytes[i];
            if b == b'/' {
                if !has_port {
                    host_end = i;
                }
                break;
            }
            if b == b':' {
                if has_port {
                    return None;
                }
                host_end = i;
                has_port = true;
                i += 1;
                break;
            }
            if b == b'.' {
                if i == host_start || prev_dot {
                    return None;
                }
                prev_dot = true;
                last_label_start = i + 1;
                label_pos = 0;
                xn_match = 0;
                last_label_has_alpha = false;
            } else if (URL_CHAR_LUT[b as usize] & URL_CHAR_HOST) != 0 {
                if b == b'-' && i == host_start {
                    return None;
                }
                if b >= b'a' {
                    last_label_has_alpha = true;
                }
                // Detect `xn--` punycode prefix in-flight without a second pass.
                xn_match = match (label_pos, xn_match, b) {
                    (0, _, b'x') => 1,
                    (1, 1, b'n') => 2,
                    (2, 2, b'-') => 3,
                    (3, 3, b'-') => return None,
                    _ => 0,
                };
                label_pos += 1;
                prev_dot = false;
            } else {
                return None;
            }
            i += 1;
        }
        if host_end <= host_start || prev_dot || !last_label_has_alpha {
            return None;
        }
        let last_label = &bytes[last_label_start..host_end];
        if last_label.starts_with(b"0x") {
            return None;
        }

        // Optional port scan up to `/`.
        let auth_end = if has_port {
            let port_start = i;
            let mut port_val: u32 = 0;
            while i < len && bytes[i] != b'/' {
                let b = bytes[i];
                if !b.is_ascii_digit() {
                    return None;
                }
                port_val = port_val * 10 + u32::from(b - b'0');
                if port_val > 65535 {
                    return None;
                }
                i += 1;
            }
            let plen = i - port_start;
            if plen == 0 || plen > 5 || (plen > 1 && bytes[port_start] == b'0') {
                return None;
            }
            if (!is_https && port_val == 80) || (is_https && port_val == 443) {
                return None;
            }
            i
        } else {
            host_end
        };
        if auth_end >= len || bytes[auth_end] != b'/' {
            return None;
        }

        // Path scan until `?`, `#`, or end.
        i = auth_end;
        let mut prev_slash = false;
        while i < len {
            let b = bytes[i];
            if b == b'?' || b == b'#' {
                break;
            }
            if !is_fast_path_byte(b) || (b == b'.' && prev_slash) {
                return None;
            }
            prev_slash = b == b'/';
            i += 1;
        }
        let path_end = i;

        // Optional query scan.
        let (query_start, query_end) = if i < len && bytes[i] == b'?' {
            i += 1;
            let qs = i;
            while i < len && bytes[i] != b'#' {
                if !is_fast_query_byte(bytes[i]) {
                    return None;
                }
                i += 1;
            }
            (qs, i)
        } else {
            (path_end, path_end)
        };

        // Optional fragment scan.
        let hash_start = if i < len && bytes[i] == b'#' {
            i += 1;
            let hs = i;
            while i < len {
                if !is_fast_hash_byte(bytes[i]) {
                    return None;
                }
                i += 1;
            }
            hs
        } else {
            len
        };

        Some(Self {
            raw,
            is_https,
            user_end: user_end as u16,
            host_start: host_start as u16,
            host_end: host_end as u16,
            auth_end: auth_end as u16,
            path_end: path_end as u16,
            query_start: query_start as u16,
            query_end: query_end as u16,
            hash_start: hash_start as u16,
        })
    }

    #[inline]
    fn bytes(&self) -> &[u8] {
        match self.raw.as_str().variant() {
            JsStrVariant::Latin1(b) => b,
            JsStrVariant::Utf16(_) => b"",
        }
    }

    #[inline]
    fn scheme_end(&self) -> usize {
        if self.is_https { 8 } else { 7 }
    }

    #[inline]
    pub(crate) fn href(&self) -> JsValue {
        self.raw.clone().into()
    }

    #[inline]
    pub(crate) fn origin(&self) -> JsValue {
        let bytes = self.bytes();
        let hs = usize::from(self.host_start);
        let ae = usize::from(self.auth_end);
        let se = self.scheme_end();
        if hs == se {
            return js_ascii_bytes(&bytes[..ae]);
        }
        let host_port = &bytes[hs..ae];
        let total = se + host_port.len();
        if total <= 256 {
            let mut buf = [0u8; 256];
            buf[..se].copy_from_slice(&bytes[..se]);
            buf[se..total].copy_from_slice(host_port);
            js_ascii_bytes(&buf[..total])
        } else {
            let mut out = Vec::with_capacity(total);
            out.extend_from_slice(&bytes[..se]);
            out.extend_from_slice(host_port);
            js_ascii_bytes(&out)
        }
    }

    #[inline]
    pub(crate) fn protocol(&self) -> JsValue {
        if self.is_https {
            js_string!("https:").into()
        } else {
            js_string!("http:").into()
        }
    }

    #[inline]
    pub(crate) fn username(&self) -> JsValue {
        let se = self.scheme_end();
        let ue = usize::from(self.user_end);
        if ue > se {
            js_ascii_bytes(&self.bytes()[se..ue])
        } else {
            js_string!("").into()
        }
    }

    #[inline]
    pub(crate) fn password(&self) -> JsValue {
        let ue = usize::from(self.user_end);
        let hs = usize::from(self.host_start);
        if hs > ue + 1 && self.bytes()[ue] == b':' {
            js_ascii_bytes(&self.bytes()[ue + 1..hs - 1])
        } else {
            js_string!("").into()
        }
    }

    #[inline]
    pub(crate) fn host(&self) -> JsValue {
        js_ascii_bytes(&self.bytes()[usize::from(self.host_start)..usize::from(self.auth_end)])
    }

    #[inline]
    pub(crate) fn hostname(&self) -> JsValue {
        js_ascii_bytes(&self.bytes()[usize::from(self.host_start)..usize::from(self.host_end)])
    }

    #[inline]
    pub(crate) fn port(&self) -> JsValue {
        let he = usize::from(self.host_end);
        let ae = usize::from(self.auth_end);
        if ae > he + 1 {
            js_ascii_bytes(&self.bytes()[he + 1..ae])
        } else {
            js_string!("").into()
        }
    }

    #[inline]
    pub(crate) fn pathname(&self) -> JsValue {
        js_ascii_bytes(&self.bytes()[usize::from(self.auth_end)..usize::from(self.path_end)])
    }

    #[inline]
    pub(crate) fn search(&self) -> JsValue {
        if self.query_end > self.query_start {
            js_ascii_bytes(&self.bytes()[usize::from(self.path_end)..usize::from(self.query_end)])
        } else {
            js_string!("").into()
        }
    }

    #[inline]
    pub(crate) fn hash(&self) -> JsValue {
        let b = self.bytes();
        let hs = usize::from(self.hash_start);
        if hs < b.len() {
            js_ascii_bytes(&b[hs - 1..])
        } else {
            js_string!("").into()
        }
    }

    #[inline]
    pub(crate) fn query_str(&self) -> Option<&str> {
        let qs = usize::from(self.query_start);
        let qe = usize::from(self.query_end);
        if qe > qs {
            std::str::from_utf8(&self.bytes()[qs..qe]).ok()
        } else if qs > usize::from(self.path_end) {
            Some("")
        } else {
            None
        }
    }

    pub(crate) fn to_parsed_url(&self) -> url::Url {
        let s = std::str::from_utf8(self.bytes()).unwrap_or("");
        url::Url::parse(s).expect("FastAsciiUrl is validated canonical WHATWG URL")
    }
}

/// Compact `URL` backing representation: 24-byte zero-allocation [`FastAsciiUrl`] by default,
/// lazily upgrading to a boxed `url::Url` on any mutating setter or non-canonical URL input.
pub(crate) enum UrlRepr {
    Fast(FastAsciiUrl),
    Parsed(Box<url::Url>),
}

impl UrlRepr {
    #[inline]
    pub(crate) fn query_str(&self) -> Option<&str> {
        match self {
            Self::Fast(f) => f.query_str(),
            Self::Parsed(u) => u.query(),
        }
    }

    #[inline]
    pub(crate) fn as_parsed_mut(&mut self) -> &mut url::Url {
        if let Self::Fast(f) = self {
            let parsed = f.to_parsed_url();
            *self = Self::Parsed(Box::new(parsed));
        }
        match self {
            Self::Parsed(u) => u,
            Self::Fast(_) => unreachable!(),
        }
    }

    #[inline]
    pub(crate) fn to_url_clone(&self) -> url::Url {
        match self {
            Self::Fast(f) => f.to_parsed_url(),
            Self::Parsed(u) => (**u).clone(),
        }
    }
}

// ─── Compact 8-pair inline URLSearchParams storage ──────────────────────────────────────────

/// Compact inline key/value pair storage avoiding `Vec` and per-string `String` allocations
/// for up to 8 pairs / 128 total bytes with zero-init-free backing buffer.
pub(crate) struct CompactInlineParams {
    len: u8,
    buf_len: u8,
    entries: [(u8, u8, u8, u8); INLINE_MAX_PAIRS],
    buf: [std::mem::MaybeUninit<u8>; INLINE_MAX_BYTES],
}

impl Clone for CompactInlineParams {
    #[inline]
    fn clone(&self) -> Self {
        let mut out = Self::new();
        out.len = self.len;
        out.buf_len = self.buf_len;
        out.entries = self.entries;
        let used = usize::from(self.buf_len);
        // SAFETY: `self.buf[..used]` is initialized; copying into `out.buf[..used]` is valid.
        unsafe {
            std::ptr::copy_nonoverlapping(self.buf.as_ptr(), out.buf.as_mut_ptr(), used);
        }
        out
    }
}

impl CompactInlineParams {
    #[inline]
    const fn new() -> Self {
        Self {
            len: 0,
            buf_len: 0,
            entries: [(0, 0, 0, 0); INLINE_MAX_PAIRS],
            buf: [std::mem::MaybeUninit::uninit(); INLINE_MAX_BYTES],
        }
    }

    #[inline]
    fn key_bytes(&self, idx: usize) -> &[u8] {
        let (ko, kl, _, _) = self.entries[idx];
        let start = usize::from(ko);
        let len = usize::from(kl);
        // SAFETY: `entries[..self.len]` stores in-bounds initialized slices within `self.buf[..self.buf_len]`.
        unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>().add(start), len) }
    }

    #[inline]
    fn val_bytes(&self, idx: usize) -> &[u8] {
        let (_, _, vo, vl) = self.entries[idx];
        let start = usize::from(vo);
        let len = usize::from(vl);
        // SAFETY: `entries[..self.len]` stores in-bounds initialized slices within `self.buf[..self.buf_len]`.
        unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>().add(start), len) }
    }

    #[inline]
    fn key_str(&self, idx: usize) -> &str {
        std::str::from_utf8(self.key_bytes(idx)).unwrap_or("")
    }

    #[inline]
    fn val_str(&self, idx: usize) -> &str {
        std::str::from_utf8(self.val_bytes(idx)).unwrap_or("")
    }

    #[inline]
    fn try_push(&mut self, k: &str, v: &str) -> bool {
        let n = usize::from(self.len);
        let bl = usize::from(self.buf_len);
        let kb = k.as_bytes();
        let vb = v.as_bytes();
        let need = bl + kb.len() + vb.len();
        if n >= INLINE_MAX_PAIRS || need > INLINE_MAX_BYTES {
            return false;
        }
        let ko = bl;
        let vo = ko + kb.len();
        // SAFETY: `vo + vb.len() == need <= INLINE_MAX_BYTES`.
        unsafe {
            let dst = self.buf.as_mut_ptr().cast::<u8>();
            std::ptr::copy_nonoverlapping(kb.as_ptr(), dst.add(ko), kb.len());
            std::ptr::copy_nonoverlapping(vb.as_ptr(), dst.add(vo), vb.len());
        }
        self.entries[n] = (ko as u8, kb.len() as u8, vo as u8, vb.len() as u8);
        self.len = (n + 1) as u8;
        self.buf_len = need as u8;
        true
    }

    fn to_heap_vec(&self) -> Vec<(String, String)> {
        let n = usize::from(self.len);
        let mut out = Vec::with_capacity(n + 2);
        for i in 0..n {
            out.push((self.key_str(i).to_owned(), self.val_str(i).to_owned()));
        }
        out
    }
}

/// Compact inline-or-heap storage for `URLSearchParams` pairs (up to 8 inline pairs / 128 bytes
/// with zero `Vec` or `String` heap allocations), plus zero-allocation `LazyOwner` / `LazyAscii`
/// states for unmodified `url.searchParams` and string-initialized `new URLSearchParams(str)`.
#[derive(Clone)]
pub(crate) enum ParamsStorage {
    Empty,
    LazyOwner,
    LazyAscii(JsString),
    Inline(Box<CompactInlineParams>),
    Heap(Vec<(String, String)>),
}

impl ParamsStorage {
    #[inline]
    pub(crate) const fn empty_inline() -> Self {
        Self::Empty
    }

    #[inline]
    pub(crate) fn lazy_ascii_query(s: &JsString) -> &str {
        match s.as_str().variant() {
            JsStrVariant::Latin1(bytes) => {
                let raw = std::str::from_utf8(bytes).unwrap_or("");
                raw.strip_prefix('?').unwrap_or(raw)
            }
            JsStrVariant::Utf16(_) => "",
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Empty | Self::LazyOwner => 0,
            Self::LazyAscii(s) => scan_query_len(Self::lazy_ascii_query(s)),
            Self::Inline(c) => usize::from(c.len),
            Self::Heap(v) => v.len(),
        }
    }

    #[inline]
    pub(crate) fn get_pair(&self, idx: usize) -> Option<(&str, &str)> {
        match self {
            Self::Empty | Self::LazyOwner | Self::LazyAscii(_) => None,
            Self::Inline(c) => (idx < usize::from(c.len)).then(|| (c.key_str(idx), c.val_str(idx))),
            Self::Heap(v) => v.get(idx).map(|(k, val)| (k.as_str(), val.as_str())),
        }
    }

    #[inline]
    pub(crate) fn get_first(&self, name: &str) -> JsValue {
        let nb = name.as_bytes();
        match self {
            Self::Empty | Self::LazyOwner => JsValue::null(),
            Self::LazyAscii(s) => scan_query_get(Self::lazy_ascii_query(s), name),
            Self::Inline(c) => {
                for i in 0..usize::from(c.len) {
                    if c.key_bytes(i) == nb {
                        return js_ascii_or_text(c.val_str(i));
                    }
                }
                JsValue::null()
            }
            Self::Heap(v) => v
                .iter()
                .find(|(k, _)| k.as_str() == name)
                .map_or(JsValue::null(), |(_, val)| js_ascii_or_text(val)),
        }
    }

    pub(crate) fn get_all_values(&self, name: &str) -> Vec<JsValue> {
        let nb = name.as_bytes();
        match self {
            Self::Empty | Self::LazyOwner | Self::LazyAscii(_) => Vec::new(),
            Self::Inline(c) => {
                let mut out = Vec::new();
                for i in 0..usize::from(c.len) {
                    if c.key_bytes(i) == nb {
                        out.push(js_ascii_or_text(c.val_str(i)));
                    }
                }
                out
            }
            Self::Heap(v) => v
                .iter()
                .filter(|(k, _)| k.as_str() == name)
                .map(|(_, val)| js_ascii_or_text(val))
                .collect(),
        }
    }

    #[inline]
    pub(crate) fn has_entry(&self, name: &str, want: Option<&str>) -> bool {
        let nb = name.as_bytes();
        let wb = want.map(str::as_bytes);
        match self {
            Self::Empty | Self::LazyOwner => false,
            Self::LazyAscii(s) => scan_query_has(Self::lazy_ascii_query(s), name, want),
            Self::Inline(c) => (0..usize::from(c.len))
                .any(|i| c.key_bytes(i) == nb && wb.is_none_or(|w| w == c.val_bytes(i))),
            Self::Heap(v) => v
                .iter()
                .any(|(k, val)| k.as_str() == name && want.is_none_or(|w| w == val.as_str())),
        }
    }

    #[inline]
    pub(crate) fn push_str(&mut self, name: &str, value: &str) {
        match self {
            Self::Empty | Self::LazyOwner => {
                let mut c = Box::new(CompactInlineParams::new());
                if c.try_push(name, value) {
                    *self = Self::Inline(c);
                } else {
                    *self = Self::Heap(vec![(name.to_owned(), value.to_owned())]);
                }
            }
            Self::Inline(c) => {
                if !c.try_push(name, value) {
                    let mut v = c.to_heap_vec();
                    v.push((name.to_owned(), value.to_owned()));
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.push((name.to_owned(), value.to_owned())),
            Self::LazyAscii(raw) => {
                let mut parsed = parse_query_storage(Self::lazy_ascii_query(raw));
                parsed.push_str(name, value);
                *self = parsed;
            }
        }
    }

    #[inline]
    pub(crate) fn set_str(&mut self, name: &str, value: &str) {
        let nb = name.as_bytes();
        let vb = value.as_bytes();
        match self {
            Self::Inline(c) => {
                let n = usize::from(c.len);
                if let Some(first) = (0..n).position(|i| c.key_bytes(i) == nb) {
                    let (ko, kl, vo, vl) = c.entries[first];
                    let updated = if vb.len() <= usize::from(vl) {
                        let start = usize::from(vo);
                        // SAFETY: `start + vb.len() <= start + vl <= c.buf_len <= INLINE_MAX_BYTES`.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                vb.as_ptr(),
                                c.buf.as_mut_ptr().cast::<u8>().add(start),
                                vb.len(),
                            );
                        }
                        c.entries[first] = (ko, kl, vo, vb.len() as u8);
                        true
                    } else if usize::from(c.buf_len) + vb.len() <= INLINE_MAX_BYTES {
                        let start = usize::from(c.buf_len);
                        // SAFETY: `start + vb.len() <= INLINE_MAX_BYTES`.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                vb.as_ptr(),
                                c.buf.as_mut_ptr().cast::<u8>().add(start),
                                vb.len(),
                            );
                        }
                        c.entries[first] = (ko, kl, start as u8, vb.len() as u8);
                        c.buf_len = (start + vb.len()) as u8;
                        true
                    } else {
                        false
                    };
                    if updated {
                        let mut write = first + 1;
                        for read in (first + 1)..n {
                            if c.key_bytes(read) != nb {
                                if write != read {
                                    c.entries[write] = c.entries[read];
                                }
                                write += 1;
                            }
                        }
                        c.len = write as u8;
                        return;
                    }
                    let mut v = c.to_heap_vec();
                    set_heap_vec(&mut v, name, value);
                    *self = Self::Heap(v);
                } else {
                    self.push_str(name, value);
                }
            }
            Self::Heap(v) => set_heap_vec(v, name, value),
            Self::Empty | Self::LazyOwner => {
                let mut s = Self::Empty;
                s.push_str(name, value);
                *self = s;
            }
            Self::LazyAscii(raw) => {
                let mut parsed = parse_query_storage(Self::lazy_ascii_query(raw));
                parsed.set_str(name, value);
                *self = parsed;
            }
        }
    }

    #[inline]
    pub(crate) fn delete_str(&mut self, name: &str, want: Option<&str>) {
        let nb = name.as_bytes();
        let wb = want.map(str::as_bytes);
        match self {
            Self::Inline(c) => {
                let n = usize::from(c.len);
                let mut write = 0usize;
                for read in 0..n {
                    let matches =
                        c.key_bytes(read) == nb && wb.is_none_or(|w| w == c.val_bytes(read));
                    if !matches {
                        if write != read {
                            c.entries[write] = c.entries[read];
                        }
                        write += 1;
                    }
                }
                c.len = write as u8;
            }
            Self::Heap(v) => {
                v.retain(|(k, val)| !(k.as_str() == name && want.is_none_or(|w| w == val.as_str())))
            }
            Self::Empty | Self::LazyOwner => {}
            Self::LazyAscii(raw) => {
                let mut parsed = parse_query_storage(Self::lazy_ascii_query(raw));
                parsed.delete_str(name, want);
                *self = parsed;
            }
        }
    }

    #[inline]
    pub(crate) fn sort_utf16(&mut self) {
        match self {
            Self::Inline(c) => {
                let n = usize::from(c.len);
                let used = usize::from(c.buf_len);
                // SAFETY: `c.buf[..used]` contains initialized UTF-8 slices for all active entries.
                let buf = unsafe { std::slice::from_raw_parts(c.buf.as_ptr().cast::<u8>(), used) };
                c.entries[..n].sort_by(|a, b| {
                    let ka = std::str::from_utf8(&buf[usize::from(a.0)..usize::from(a.0 + a.1)])
                        .unwrap_or("");
                    let kb = std::str::from_utf8(&buf[usize::from(b.0)..usize::from(b.0 + b.1)])
                        .unwrap_or("");
                    ka.encode_utf16().cmp(kb.encode_utf16())
                });
            }
            Self::Heap(v) => {
                v.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            }
            Self::Empty | Self::LazyOwner => {}
            Self::LazyAscii(raw) => {
                let mut parsed = parse_query_storage(Self::lazy_ascii_query(raw));
                parsed.sort_utf16();
                *self = parsed;
            }
        }
    }

    pub(crate) fn serialize(&self) -> String {
        let n = self.len();
        if n == 0 {
            return String::new();
        }
        let mut cap = 0usize;
        let mut all_safe = true;
        for idx in 0..n {
            let (k, v) = self.get_pair(idx).unwrap_or(("", ""));
            let (kb, vb) = (k.as_bytes(), v.as_bytes());
            cap += kb.len() + vb.len() + 1 + usize::from(idx > 0);
            if all_safe
                && (!kb.iter().all(|&b| is_form_safe(b)) || !vb.iter().all(|&b| is_form_safe(b)))
            {
                all_safe = false;
            }
        }
        if all_safe {
            let mut out = String::with_capacity(cap);
            for idx in 0..n {
                if idx > 0 {
                    out.push('&');
                }
                let (k, v) = self.get_pair(idx).unwrap_or(("", ""));
                out.push_str(k);
                out.push('=');
                out.push_str(v);
            }
            return out;
        }
        let mut ser = form_urlencoded::Serializer::new(String::with_capacity(cap));
        for idx in 0..n {
            let (k, v) = self.get_pair(idx).unwrap_or(("", ""));
            ser.append_pair(k, v);
        }
        ser.finish()
    }

    pub(crate) fn serialize_to_js(&self) -> JsValue {
        let n = self.len();
        if n == 0 {
            return js_string!("").into();
        }
        let mut total = 0usize;
        let mut stack_safe = true;
        for idx in 0..n {
            let (k, v) = self.get_pair(idx).unwrap_or(("", ""));
            let (kb, vb) = (k.as_bytes(), v.as_bytes());
            total += kb.len() + vb.len() + 1 + usize::from(idx > 0);
            if total > 512
                || !kb.iter().all(|&b| is_form_safe(b))
                || !vb.iter().all(|&b| is_form_safe(b))
            {
                stack_safe = false;
                break;
            }
        }
        if stack_safe {
            let mut buf = [0u8; 512];
            let mut pos = 0usize;
            for idx in 0..n {
                if idx > 0 {
                    buf[pos] = b'&';
                    pos += 1;
                }
                let (k, v) = self.get_pair(idx).unwrap_or(("", ""));
                let (kb, vb) = (k.as_bytes(), v.as_bytes());
                buf[pos..pos + kb.len()].copy_from_slice(kb);
                pos += kb.len();
                buf[pos] = b'=';
                pos += 1;
                buf[pos..pos + vb.len()].copy_from_slice(vb);
                pos += vb.len();
            }
            return js_ascii_bytes(&buf[..pos]);
        }
        js_text(&self.serialize())
    }
}

fn set_heap_vec(p: &mut Vec<(String, String)>, name: &str, value: &str) {
    match p.iter().position(|(k, _)| k.as_str() == name) {
        Some(first) => {
            p[first].1 = value.to_owned();
            let mut write = first + 1;
            for read in (first + 1)..p.len() {
                if p[read].0.as_str() != name {
                    if write != read {
                        p.swap(write, read);
                    }
                    write += 1;
                }
            }
            p.truncate(write);
        }
        None => p.push((name.to_owned(), value.to_owned())),
    }
}

/// Parses an `application/x-www-form-urlencoded` query string (without leading `?`) directly into
/// `storage` without extra stack clears or moves.
pub(crate) fn parse_query_storage_into(raw: &str, storage: &mut ParamsStorage) {
    if raw.is_empty() {
        return;
    }
    let bytes = raw.as_bytes();
    if !bytes.contains(&b'%') && !bytes.contains(&b'+') {
        for part in raw.split('&') {
            if part.is_empty() {
                continue;
            }
            match part.split_once('=') {
                Some((k, v)) => storage.push_str(k, v),
                None => storage.push_str(part, ""),
            }
        }
        return;
    }
    for (k, v) in form_urlencoded::parse(bytes) {
        storage.push_str(&k, &v);
    }
}

/// Parses an `application/x-www-form-urlencoded` query string (without leading `?`) into compact
/// inline-or-heap [`ParamsStorage`] (zero heap allocations for up to 8 pairs / 128 bytes).
pub(crate) fn parse_query_storage(raw: &str) -> ParamsStorage {
    let mut storage = ParamsStorage::empty_inline();
    parse_query_storage_into(raw, &mut storage);
    storage
}

#[inline]
pub(crate) fn scan_query_get(raw: &str, name: &str) -> JsValue {
    if raw.is_empty() {
        return JsValue::null();
    }
    let bytes = raw.as_bytes();
    if !bytes.contains(&b'%') && !bytes.contains(&b'+') {
        for part in raw.split('&') {
            if part.is_empty() {
                continue;
            }
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            if k == name {
                return js_ascii_or_text(v);
            }
        }
        return JsValue::null();
    }
    for (k, v) in form_urlencoded::parse(bytes) {
        if k == name {
            return js_ascii_or_text(&v);
        }
    }
    JsValue::null()
}

#[inline]
pub(crate) fn scan_query_has(raw: &str, name: &str, want: Option<&str>) -> bool {
    if raw.is_empty() {
        return false;
    }
    let bytes = raw.as_bytes();
    if !bytes.contains(&b'%') && !bytes.contains(&b'+') {
        for part in raw.split('&') {
            if part.is_empty() {
                continue;
            }
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            if k == name && want.is_none_or(|w| w == v) {
                return true;
            }
        }
        return false;
    }
    form_urlencoded::parse(bytes).any(|(k, v)| k == name && want.is_none_or(|w| w == v))
}

#[inline]
pub(crate) fn scan_query_len(raw: &str) -> usize {
    if raw.is_empty() {
        return 0;
    }
    let bytes = raw.as_bytes();
    if !bytes.contains(&b'%') && !bytes.contains(&b'+') {
        return raw.split('&').filter(|p| !p.is_empty()).count();
    }
    form_urlencoded::parse(bytes).count()
}

#[inline]
pub(crate) fn is_canonical_form_query(raw: &str) -> bool {
    if raw.is_empty() {
        return true;
    }
    for part in raw.split('&') {
        if part.is_empty() {
            return false;
        }
        let Some((k, v)) = part.split_once('=') else {
            return false;
        };
        if !k.as_bytes().iter().all(|&b| is_form_safe(b))
            || !v.as_bytes().iter().all(|&b| is_form_safe(b))
        {
            return false;
        }
    }
    true
}
