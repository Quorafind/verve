//! `path`: Node's two flavours of it, `path.posix` and `path.win32`, each working as Node's does
//! case for case (they follow the algorithms of Node's own `lib/path.js`), and the one
//! `require('path')` answers.
//!
//! On macOS, Linux and the rest, `require('path')` is `path.posix`, as in Node. On Windows it is
//! a third flavour, the one this runtime has always had: it reads `\` and `/` alike and knows a
//! drive (`C:`), but writes `/` — `path.join('notes', 'a.md')` is `notes/a.md`. Node's own
//! `path.win32` would write `notes\a.md`, and a plugin that builds a vault path with
//! `path.join` and hands it to Obsidian's API (whose paths are always `/`-separated) then names
//! a file that does not exist; Windows itself takes `/` in a file path as well as `\`. A plugin
//! that wants Node's exact Windows behaviour has it as `path.win32`.

mod win32;

use boa_engine::{
    Context, JsResult, JsStr, JsString, JsValue, js_string, native_function::NativeFunctionPointer,
};

pub(crate) use self::win32::win32_resolve;
use self::win32::*;
use crate::native::{FastText, arg, coded_error, function, get, js_text, object, text_of};

/// The flavours, as the constant each function is made for.
pub(crate) const POSIX: u8 = 0;
pub(crate) const WIN32: u8 = 1;
/// Drive-aware, `/`-writing: `require('path')` on Windows.
const MIXED: u8 = 2;

fn is_posix_sep(c: u8) -> bool {
    c == b'/'
}

fn is_sep(c: u8) -> bool {
    c == b'/' || c == b'\\'
}

fn is_drive_letter(c: u8) -> bool {
    c.is_ascii_alphabetic()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

const STACK_PATH_CAP: usize = 512;

/// Inline stack byte buffer with seamless heap fallback for paths longer than 512 bytes.
#[allow(clippy::large_enum_variant)]
enum PathBytes {
    Stack {
        buf: [u8; STACK_PATH_CAP],
        len: usize,
    },
    Heap(Vec<u8>),
}

impl PathBytes {
    #[inline]
    fn with_capacity(cap: usize) -> Self {
        if cap <= STACK_PATH_CAP {
            Self::Stack {
                buf: [0u8; STACK_PATH_CAP],
                len: 0,
            }
        } else {
            Self::Heap(Vec::with_capacity(cap))
        }
    }

    #[inline]
    fn from_slice(s: &[u8]) -> Self {
        let mut out = Self::with_capacity(s.len());
        out.extend_from_slice(s);
        out
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Stack { len, .. } => *len,
            Self::Heap(v) => v.len(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Stack { buf, len } => &buf[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        match self {
            Self::Stack { buf, len } => &mut buf[..*len],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }

    #[inline]
    fn push(&mut self, b: u8) {
        match self {
            Self::Stack { buf, len } if *len < STACK_PATH_CAP => {
                buf[*len] = b;
                *len += 1;
            }
            Self::Stack { buf, len } => {
                let mut v = Vec::with_capacity(*len + 64);
                v.extend_from_slice(&buf[..*len]);
                v.push(b);
                *self = Self::Heap(v);
            }
            Self::Heap(v) => v.push(b),
        }
    }

    #[inline]
    fn extend_from_slice(&mut self, s: &[u8]) {
        match self {
            Self::Stack { buf, len } if *len + s.len() <= STACK_PATH_CAP => {
                buf[*len..*len + s.len()].copy_from_slice(s);
                *len += s.len();
            }
            Self::Stack { buf, len } => {
                let mut v = Vec::with_capacity((*len + s.len()).max(STACK_PATH_CAP * 2));
                v.extend_from_slice(&buf[..*len]);
                v.extend_from_slice(s);
                *self = Self::Heap(v);
            }
            Self::Heap(v) => v.extend_from_slice(s),
        }
    }

    #[inline]
    fn truncate(&mut self, new_len: usize) {
        match self {
            Self::Stack { len, .. } => {
                if new_len < *len {
                    *len = new_len;
                }
            }
            Self::Heap(v) => v.truncate(new_len),
        }
    }

    fn into_string(self) -> String {
        match self {
            Self::Stack { buf, len } => String::from_utf8_lossy(&buf[..len]).into_owned(),
            Self::Heap(v) => String::from_utf8(v)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
        }
    }
}

#[inline]
fn js_bytes(bytes: &[u8]) -> JsValue {
    if bytes.is_ascii() {
        JsString::from(JsStr::latin1(bytes)).into()
    } else {
        js_text(&String::from_utf8_lossy(bytes))
    }
}

/// Resolves `.` and `..` in a path with no root into `res`, appending after `res`'s existing
/// prefix (e.g. `/` or `C:/`), following Node's `normalizeString`.
fn normalize_string_into(
    path: &[u8],
    allow_above_root: bool,
    separator: u8,
    is_separator: fn(u8) -> bool,
    res: &mut PathBytes,
) {
    let base = res.len();
    let mut last_segment_length = 0usize;
    let mut last_slash: isize = -1;
    let mut dots: i32 = 0;
    let mut code = 0u8;
    let mut i = 0usize;
    while i <= path.len() {
        if i < path.len() {
            code = path[i];
        } else if is_separator(code) {
            break;
        } else {
            code = b'/';
        }
        if is_separator(code) {
            if last_slash == i as isize - 1 || dots == 1 {
                // Nothing: an empty segment or `.`.
            } else if dots == 2 {
                let slice = res.as_slice();
                let cur_len = slice.len() - base;
                let ends_in_dots = cur_len >= 2
                    && last_segment_length == 2
                    && slice[slice.len() - 1] == b'.'
                    && slice[slice.len() - 2] == b'.';
                if !ends_in_dots {
                    if cur_len > 2 {
                        match slice[base..].iter().rposition(|&c| c == separator) {
                            None => {
                                res.truncate(base);
                                last_segment_length = 0;
                            }
                            Some(at) => {
                                res.truncate(base + at);
                                let after = res.as_slice();
                                // `lastIndexOf` answers -1 when there is none.
                                last_segment_length =
                                    match after[base..].iter().rposition(|&c| c == separator) {
                                        Some(p) => (after.len() - base) - 1 - p,
                                        None => after.len() - base,
                                    };
                            }
                        }
                        last_slash = i as isize;
                        dots = 0;
                        i += 1;
                        continue;
                    } else if cur_len > 0 {
                        res.truncate(base);
                        last_segment_length = 0;
                        last_slash = i as isize;
                        dots = 0;
                        i += 1;
                        continue;
                    }
                }
                if allow_above_root {
                    if res.len() > base {
                        res.push(separator);
                    }
                    res.extend_from_slice(b"..");
                    last_segment_length = 2;
                }
            } else {
                let segment = &path[(last_slash + 1) as usize..i];
                if res.len() > base {
                    res.push(separator);
                }
                res.extend_from_slice(segment);
                last_segment_length = segment.len();
            }
            last_slash = i as isize;
            dots = 0;
        } else if code == b'.' && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
        i += 1;
    }
}

/// The working folder, as `path.resolve` starts from it, in a flavour's terms.
pub(crate) fn cwd(context: &Context, flavour: u8) -> String {
    let cwd = crate::shared(context).cwd.borrow().clone();
    match flavour {
        // Node's: on Windows, the working folder with its drive taken off and `/` throughout.
        POSIX if cfg!(windows) => {
            let slashed = cwd.replace('\\', "/");
            match slashed.find('/') {
                Some(at) => slashed[at..].to_owned(),
                None => "/".into(),
            }
        }
        MIXED => cwd.replace('\\', "/"),
        _ => cwd,
    }
}

// ─── posix ──────────────────────────────────────────────────────────────────────────────────

fn posix_resolve_bytes(paths: &[&str], get_cwd: impl FnOnce() -> PathBytes) -> PathBytes {
    let mut start_idx = 0usize;
    let mut absolute = false;
    for (idx, p) in paths.iter().enumerate().rev() {
        let b = p.as_bytes();
        if b.is_empty() {
            continue;
        }
        if b[0] == b'/' {
            start_idx = idx;
            absolute = true;
            break;
        }
    }
    let cwd_owned = if !absolute {
        let c = get_cwd();
        if c.as_slice().first() == Some(&b'/') {
            absolute = true;
        }
        Some(c)
    } else {
        None
    };
    let slice = &paths[start_idx..];
    let mut total = cwd_owned
        .as_ref()
        .map_or(0, |c| if c.is_empty() { 0 } else { c.len() + 1 });
    for p in slice {
        if !p.is_empty() {
            total += p.len() + 1;
        }
    }
    let mut joined = PathBytes::with_capacity(total);
    if let Some(ref c) = cwd_owned
        && !c.is_empty()
    {
        joined.extend_from_slice(c.as_slice());
        joined.push(b'/');
    }
    for p in slice {
        if !p.is_empty() {
            joined.extend_from_slice(p.as_bytes());
            joined.push(b'/');
        }
    }
    let mut out = PathBytes::with_capacity(joined.len() + 1);
    if absolute {
        out.push(b'/');
    }
    normalize_string_into(joined.as_slice(), !absolute, b'/', is_posix_sep, &mut out);
    if !absolute && out.is_empty() {
        out.push(b'.');
    }
    out
}

pub(crate) fn posix_resolve(paths: &[String], cwd: &str) -> String {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    posix_resolve_bytes(&refs, || PathBytes::from_slice(cwd.as_bytes())).into_string()
}

fn posix_normalize_bytes(bytes: &[u8]) -> PathBytes {
    if bytes.is_empty() {
        return PathBytes::from_slice(b".");
    }
    let absolute = bytes[0] == b'/';
    let trailing = bytes[bytes.len() - 1] == b'/';
    let mut out = PathBytes::with_capacity(bytes.len() + 1);
    if absolute {
        out.push(b'/');
    }
    let base = out.len();
    normalize_string_into(bytes, !absolute, b'/', is_posix_sep, &mut out);
    if out.len() == base {
        if absolute {
            return out;
        }
        return if trailing {
            PathBytes::from_slice(b"./")
        } else {
            PathBytes::from_slice(b".")
        };
    }
    if trailing {
        out.push(b'/');
    }
    out
}

#[cfg(test)]
fn posix_normalize(path: &str) -> String {
    posix_normalize_bytes(path.as_bytes()).into_string()
}

fn posix_join_bytes(paths: &[&str]) -> PathBytes {
    let mut total = 0usize;
    let mut non_empty = 0usize;
    let mut only = "";
    for &p in paths {
        if !p.is_empty() {
            total += p.len();
            non_empty += 1;
            only = p;
        }
    }
    if non_empty == 0 {
        return PathBytes::from_slice(b".");
    }
    if non_empty == 1 {
        return posix_normalize_bytes(only.as_bytes());
    }
    let mut joined = PathBytes::with_capacity(total + non_empty - 1);
    for &p in paths {
        if !p.is_empty() {
            if !joined.is_empty() {
                joined.push(b'/');
            }
            joined.extend_from_slice(p.as_bytes());
        }
    }
    posix_normalize_bytes(joined.as_slice())
}

#[cfg(test)]
fn posix_join(paths: &[String]) -> String {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    posix_join_bytes(&refs).into_string()
}

/// `path.posix.relative` of two paths already resolved.
fn posix_relative_resolved(from: &str, to: &str) -> String {
    if from == to {
        return String::new();
    }
    let (from, to) = (from.as_bytes(), to.as_bytes());
    let from_start = 1;
    let from_end = from.len();
    let from_len = from_end - from_start;
    let to_start = 1;
    let to_len = to.len() - to_start;
    let length = from_len.min(to_len);
    let mut last_common: isize = -1;
    let mut i = 0;
    while i < length {
        let c = from[from_start + i];
        if c != to[to_start + i] {
            break;
        } else if c == b'/' {
            last_common = i as isize;
        }
        i += 1;
    }
    if i == length {
        if to_len > length {
            if to[to_start + i] == b'/' {
                return text(&to[to_start + i + 1..]);
            }
            if i == 0 {
                return text(&to[to_start + i..]);
            }
        } else if from_len > length {
            if from[from_start + i] == b'/' {
                last_common = i as isize;
            } else if i == 0 {
                last_common = 0;
            }
        }
    }
    let mut out = String::new();
    let mut j = (from_start as isize + last_common + 1) as usize;
    while j <= from_end {
        if j == from_end || from[j] == b'/' {
            out.push_str(if out.is_empty() { ".." } else { "/.." });
        }
        j += 1;
    }
    format!(
        "{out}{}",
        text(&to[(to_start as isize + last_common) as usize..])
    )
}

fn posix_dirname(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return ".".into();
    }
    let has_root = bytes[0] == b'/';
    let mut end: isize = -1;
    let mut matched_slash = true;
    for i in (1..bytes.len()).rev() {
        if bytes[i] == b'/' {
            if !matched_slash {
                end = i as isize;
                break;
            }
        } else {
            matched_slash = false;
        }
    }
    if end == -1 {
        return if has_root { "/".into() } else { ".".into() };
    }
    if has_root && end == 1 {
        return "//".into();
    }
    text(&bytes[..end as usize])
}

/// `basename`, both flavours': `start` skips a drive, `is_separator` says what divides.
fn basename_with(
    path: &str,
    suffix: Option<&str>,
    start_at: usize,
    is_separator: fn(u8) -> bool,
) -> String {
    let bytes = path.as_bytes();
    let mut start = start_at;
    let mut end: isize = -1;
    let mut matched_slash = true;
    if let Some(suffix) = suffix.filter(|s| !s.is_empty() && s.len() <= bytes.len()) {
        if suffix == path {
            return String::new();
        }
        let suffix = suffix.as_bytes();
        let mut ext_idx = suffix.len() as isize - 1;
        let mut first_non_slash_end: isize = -1;
        let mut i = bytes.len() as isize - 1;
        while i >= start_at as isize {
            let c = bytes[i as usize];
            if is_separator(c) {
                if !matched_slash {
                    start = i as usize + 1;
                    break;
                }
            } else {
                if first_non_slash_end == -1 {
                    matched_slash = false;
                    first_non_slash_end = i + 1;
                }
                if ext_idx >= 0 {
                    if c == suffix[ext_idx as usize] {
                        ext_idx -= 1;
                        if ext_idx == -1 {
                            end = i;
                        }
                    } else {
                        ext_idx = -1;
                        end = first_non_slash_end;
                    }
                }
            }
            i -= 1;
        }
        if start as isize == end {
            end = first_non_slash_end;
        } else if end == -1 {
            end = bytes.len() as isize;
        }
        if end < start as isize {
            return String::new();
        }
        return text(&bytes[start..end as usize]);
    }
    let mut i = bytes.len() as isize - 1;
    while i >= start_at as isize {
        if is_separator(bytes[i as usize]) {
            if !matched_slash {
                start = i as usize + 1;
                break;
            }
        } else if end == -1 {
            matched_slash = false;
            end = i + 1;
        }
        i -= 1;
    }
    if end == -1 {
        return String::new();
    }
    text(&bytes[start..end as usize])
}

/// Where the extension starts in the last part of a path, both flavours' rule: dots that begin
/// a name (`.bashrc`, `..`) are not an extension. Answers `(start of part, dot, end)`.
fn find_ext(bytes: &[u8], stop: usize, is_separator: fn(u8) -> bool) -> (usize, isize, isize, i32) {
    let mut start_dot: isize = -1;
    let mut start_part = stop;
    let mut end: isize = -1;
    let mut matched_slash = true;
    let mut pre_dot_state = 0;
    let mut i = bytes.len() as isize - 1;
    while i >= stop as isize {
        let c = bytes[i as usize];
        if is_separator(c) {
            if !matched_slash {
                start_part = i as usize + 1;
                break;
            }
            i -= 1;
            continue;
        }
        if end == -1 {
            matched_slash = false;
            end = i + 1;
        }
        if c == b'.' {
            if start_dot == -1 {
                start_dot = i;
            } else if pre_dot_state != 1 {
                pre_dot_state = 1;
            }
        } else if start_dot != -1 {
            pre_dot_state = -1;
        }
        i -= 1;
    }
    (start_part, start_dot, end, pre_dot_state)
}

fn no_ext(start_part: usize, start_dot: isize, end: isize, pre_dot_state: i32) -> bool {
    start_dot == -1
        || end == -1
        || pre_dot_state == 0
        || (pre_dot_state == 1 && start_dot == end - 1 && start_dot == start_part as isize + 1)
}

fn extname_with(path: &str, stop: usize, is_separator: fn(u8) -> bool) -> String {
    let bytes = path.as_bytes();
    let (start_part, start_dot, end, pre) = find_ext(bytes, stop, is_separator);
    if no_ext(start_part, start_dot, end, pre) {
        return String::new();
    }
    text(&bytes[start_dot as usize..end as usize])
}

/// What `path.parse` answers: root, dir, base, ext, name.
#[derive(Default)]
struct Parsed {
    root: String,
    dir: String,
    base: String,
    ext: String,
    name: String,
}

fn posix_parse(path: &str) -> Parsed {
    let mut out = Parsed::default();
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return out;
    }
    let absolute = bytes[0] == b'/';
    let start = if absolute {
        out.root = "/".into();
        1
    } else {
        0
    };
    let (start_part, start_dot, end, pre) = find_ext(bytes, start, is_posix_sep);
    if end != -1 {
        let from = if start_part == 0 && absolute {
            1
        } else {
            start_part
        };
        let end = end as usize;
        if no_ext(start_part, start_dot, end as isize, pre) {
            out.base = text(&bytes[from..end]);
            out.name = out.base.clone();
        } else {
            let dot = start_dot as usize;
            out.name = text(&bytes[from..dot]);
            out.base = text(&bytes[from..end]);
            out.ext = text(&bytes[dot..end]);
        }
    }
    if start_part > 0 && start_part > start {
        out.dir = text(&bytes[..start_part - 1]);
    } else if start_part > 0 {
        out.dir = text(
            &bytes[..start_part
                .saturating_sub(1)
                .max(if absolute { 1 } else { 0 })],
        );
    } else if absolute {
        out.dir = "/".into();
    }
    out
}

// ─── The mixed flavour ──────────────────────────────────────────────────────────────────────

/// A path's drive (`C:`) and the rest, `\` made `/`.
fn mixed_split(path: &str) -> (String, String) {
    let slashed = path.replace('\\', "/");
    let start = drive_start(&slashed);
    (slashed[..start].to_owned(), slashed[start..].to_owned())
}

fn mixed_is_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    !b.is_empty() && (is_sep(b[0]) || (b.len() >= 2 && is_drive_letter(b[0]) && b[1] == b':'))
}

fn mixed_normalize_bytes(bytes: &[u8], strip_trailing_slash: bool) -> PathBytes {
    if bytes.is_empty() {
        return PathBytes::from_slice(b".");
    }
    let has_drive = bytes.len() >= 2 && is_drive_letter(bytes[0]) && bytes[1] == b':';
    if has_drive {
        let rest = &bytes[2..];
        let mut out = PathBytes::with_capacity(bytes.len() + 2);
        out.push(bytes[0]);
        out.push(b':');
        out.push(b'/');
        let base = out.len();
        normalize_string_into(rest, false, b'/', is_sep, &mut out);
        if !strip_trailing_slash
            && out.len() > base
            && !rest.is_empty()
            && is_sep(rest[rest.len() - 1])
        {
            out.push(b'/');
        }
        return out;
    }
    let absolute = is_sep(bytes[0]);
    let trailing = !strip_trailing_slash && is_sep(bytes[bytes.len() - 1]);
    let mut out = PathBytes::with_capacity(bytes.len() + 1);
    if absolute {
        out.push(b'/');
    }
    let base = out.len();
    normalize_string_into(bytes, !absolute, b'/', is_sep, &mut out);
    if out.len() == base {
        if absolute {
            return out;
        }
        return if trailing {
            PathBytes::from_slice(b"./")
        } else {
            PathBytes::from_slice(b".")
        };
    }
    if trailing {
        out.push(b'/');
    }
    out
}

#[cfg(test)]
fn mixed_normalize(path: &str) -> String {
    mixed_normalize_bytes(path.as_bytes(), false).into_string()
}

fn mixed_join_bytes(paths: &[&str]) -> PathBytes {
    let mut total = 0usize;
    let mut non_empty = 0usize;
    let mut only = "";
    for &p in paths {
        if !p.is_empty() {
            total += p.len();
            non_empty += 1;
            only = p;
        }
    }
    if non_empty == 0 {
        return PathBytes::from_slice(b".");
    }
    if non_empty == 1 {
        return mixed_normalize_bytes(only.as_bytes(), false);
    }
    let mut joined = PathBytes::with_capacity(total + non_empty - 1);
    for &p in paths {
        if !p.is_empty() {
            if !joined.is_empty() {
                joined.push(b'/');
            }
            joined.extend_from_slice(p.as_bytes());
        }
    }
    mixed_normalize_bytes(joined.as_slice(), false)
}

#[cfg(test)]
fn mixed_join(paths: &[String]) -> String {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    mixed_join_bytes(&refs).into_string()
}

fn mixed_resolve_bytes(paths: &[&str], get_cwd: impl FnOnce() -> PathBytes) -> PathBytes {
    let mut start_idx = 0usize;
    let mut absolute = false;
    for (idx, &part) in paths.iter().enumerate().rev() {
        if part.is_empty() {
            continue;
        }
        if mixed_is_absolute(part) {
            start_idx = idx;
            absolute = true;
            break;
        }
    }
    let cwd_owned = if !absolute { Some(get_cwd()) } else { None };
    let slice = &paths[start_idx..];
    let mut total = cwd_owned
        .as_ref()
        .map_or(0, |c| if c.is_empty() { 0 } else { c.len() + 1 });
    let mut non_empty = usize::from(cwd_owned.as_ref().is_some_and(|c| !c.is_empty()));
    let mut only_slice: &[u8] = cwd_owned.as_ref().map_or(&[], PathBytes::as_slice);
    for &p in slice {
        if !p.is_empty() {
            total += p.len() + 1;
            non_empty += 1;
            only_slice = p.as_bytes();
        }
    }
    if non_empty == 0 {
        return PathBytes::from_slice(b"/");
    }
    if non_empty == 1 {
        return mixed_normalize_bytes(only_slice, true);
    }
    let mut joined = PathBytes::with_capacity(total);
    if let Some(ref c) = cwd_owned
        && !c.is_empty()
    {
        joined.extend_from_slice(c.as_slice());
    }
    for &p in slice {
        if !p.is_empty() {
            if !joined.is_empty() {
                joined.push(b'/');
            }
            joined.extend_from_slice(p.as_bytes());
        }
    }
    mixed_normalize_bytes(joined.as_slice(), true)
}

fn mixed_resolve(paths: &[String], cwd: &str) -> String {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    mixed_resolve_bytes(&refs, || PathBytes::from_slice(cwd.as_bytes())).into_string()
}

fn mixed_relative(from: &str, to: &str, cwd: &str) -> String {
    let (from_drive, from_rest) = mixed_split(&mixed_resolve(&[from.to_owned()], cwd));
    let (to_drive, to_rest) = mixed_split(&mixed_resolve(&[to.to_owned()], cwd));
    if !from_drive.eq_ignore_ascii_case(&to_drive) {
        return format!("{to_drive}{to_rest}");
    }
    posix_relative_resolved(&from_rest, &to_rest)
}

fn mixed_dirname(path: &str) -> String {
    let (drive, rest) = mixed_split(path);
    if rest.is_empty() {
        return path.replace('\\', "/");
    }
    let dir = posix_dirname(&rest);
    if !drive.is_empty() && dir == "." {
        format!("{drive}.")
    } else {
        format!("{drive}{dir}")
    }
}

fn mixed_parse(path: &str) -> Parsed {
    let (drive, rest) = mixed_split(path);
    let mut parsed = posix_parse(&rest);
    if !drive.is_empty() {
        parsed.root = format!("{drive}{}", parsed.root);
        parsed.dir = format!("{drive}{}", parsed.dir);
    }
    parsed
}

// ─── The functions ──────────────────────────────────────────────────────────────────────────

fn fast_string(value: &JsValue, name: &str, context: &mut Context) -> JsResult<FastText> {
    if let Some(s) = value.as_string() {
        return Ok(FastText::from_js_string(s));
    }
    let received = if value.is_undefined() {
        "undefined".to_owned()
    } else {
        format!("type {}", value.type_of())
    };
    Err(coded_error(
        context,
        &format!("The \"{name}\" argument must be of type string. Received {received}"),
        "ERR_INVALID_ARG_TYPE",
    ))
}

/// Calls `f` with every argument validated as a JS string and borrowed as `&[&str]`, avoiding
/// heap allocations for up to 8 ASCII string arguments.
fn with_string_args<R>(
    args: &[JsValue],
    name: &str,
    context: &mut Context,
    f: impl FnOnce(&[&str], &Context) -> R,
) -> JsResult<R> {
    if args.len() <= 8 {
        let mut texts: [Option<FastText>; 8] = Default::default();
        for (slot, value) in texts.iter_mut().zip(args.iter()) {
            *slot = Some(fast_string(value, name, context)?);
        }
        let mut refs = [""; 8];
        for i in 0..args.len() {
            if let Some(ref t) = texts[i] {
                refs[i] = t.as_str();
            }
        }
        return Ok(f(&refs[..args.len()], context));
    }
    let mut texts = Vec::with_capacity(args.len());
    for value in args {
        texts.push(fast_string(value, name, context)?);
    }
    let refs: Vec<&str> = texts.iter().map(FastText::as_str).collect();
    Ok(f(&refs, context))
}

fn parsed_object(parsed: Parsed, context: &mut Context) -> JsResult<JsValue> {
    let out = object(context);
    for (key, value) in [
        ("root", parsed.root),
        ("dir", parsed.dir),
        ("base", parsed.base),
        ("ext", parsed.ext),
        ("name", parsed.name),
    ] {
        out.set(
            crate::native::intern_key(key),
            js_text(&value),
            false,
            context,
        )?;
    }
    Ok(out.into())
}

/// Reads `cwd` into a stack-allocated [`PathBytes`] in the given flavour with zero heap allocations
/// for paths up to 512 bytes.
fn cwd_bytes(context: &Context, flavour: u8) -> PathBytes {
    let shared = crate::shared(context);
    let raw = shared.cwd.borrow();
    let bytes = raw.as_bytes();
    match flavour {
        POSIX if cfg!(windows) => match bytes.iter().position(|&b| is_sep(b)) {
            Some(at) => {
                let tail = &bytes[at..];
                let mut out = PathBytes::with_capacity(tail.len());
                for &b in tail {
                    out.push(if b == b'\\' { b'/' } else { b });
                }
                out
            }
            None => PathBytes::from_slice(b"/"),
        },
        // `mixed_normalize_bytes` already treats both `\` and `/` as separators and writes `/`.
        _ => PathBytes::from_slice(bytes),
    }
}

fn join<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let out = with_string_args(args, "path", cx, |parts, _| match F {
        POSIX => posix_join_bytes(parts),
        WIN32 => win32_join_bytes(parts),
        _ => mixed_join_bytes(parts),
    })?;
    Ok(js_bytes(out.as_slice()))
}

fn resolve<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let out = with_string_args(args, "paths[0]", cx, |parts, cx| match F {
        POSIX => posix_resolve_bytes(parts, || cwd_bytes(cx, F)),
        WIN32 => win32_resolve_bytes(parts, || cwd_bytes(cx, F)),
        _ => mixed_resolve_bytes(parts, || cwd_bytes(cx, F)),
    })?;
    Ok(js_bytes(out.as_slice()))
}

fn normalize<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let path = fast_string(&arg(args, 0), "path", cx)?;
    let out = match F {
        POSIX => posix_normalize_bytes(path.as_str().as_bytes()),
        WIN32 => win32_normalize_bytes(path.as_str().as_bytes()),
        _ => mixed_normalize_bytes(path.as_str().as_bytes(), false),
    };
    Ok(js_bytes(out.as_slice()))
}

fn is_absolute<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let path = fast_string(&arg(args, 0), "path", cx)?;
    let p = path.as_str();
    Ok(match F {
        POSIX => p.starts_with('/'),
        WIN32 => win32_is_absolute(p),
        _ => mixed_is_absolute(p),
    }
    .into())
}

fn relative<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let from = fast_string(&arg(args, 0), "from", cx)?;
    let to = fast_string(&arg(args, 1), "to", cx)?;
    let (from_s, to_s) = (from.as_str(), to.as_str());
    let cwd = cwd(cx, F);
    Ok(js_text(&match F {
        POSIX => {
            if from_s == to_s {
                String::new()
            } else {
                let f = posix_resolve_bytes(&[from_s], || PathBytes::from_slice(cwd.as_bytes()))
                    .into_string();
                let t = posix_resolve_bytes(&[to_s], || PathBytes::from_slice(cwd.as_bytes()))
                    .into_string();
                posix_relative_resolved(&f, &t)
            }
        }
        WIN32 => win32_relative(from_s, to_s, &cwd),
        _ => mixed_relative(from_s, to_s, &cwd),
    }))
}

fn dirname<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let path = fast_string(&arg(args, 0), "path", cx)?;
    let p = path.as_str();
    Ok(js_text(&match F {
        POSIX => posix_dirname(p),
        WIN32 => win32_dirname(p),
        _ => mixed_dirname(p),
    }))
}

fn basename<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let path = fast_string(&arg(args, 0), "path", cx)?;
    let suffix = match args.get(1) {
        Some(s) if !s.is_undefined() => Some(fast_string(s, "suffix", cx)?),
        _ => None,
    };
    let p = path.as_str();
    let suf = suffix.as_ref().map(FastText::as_str);
    Ok(js_text(&match F {
        POSIX => basename_with(p, suf, 0, is_posix_sep),
        WIN32 => basename_with(p, suf, drive_start(p), is_sep),
        _ => basename_with(p, suf, drive_start(p), is_sep),
    }))
}

fn extname<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let path = fast_string(&arg(args, 0), "path", cx)?;
    let p = path.as_str();
    Ok(js_text(&match F {
        POSIX => extname_with(p, 0, is_posix_sep),
        _ => extname_with(p, drive_start(p), is_sep),
    }))
}

fn parse<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let path = fast_string(&arg(args, 0), "path", cx)?;
    let p = path.as_str();
    let parsed = match F {
        POSIX => posix_parse(p),
        WIN32 => win32_parse(p),
        _ => mixed_parse(p),
    };
    parsed_object(parsed, cx)
}

fn format<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let parts = arg(args, 0);
    if !parts.is_object() {
        return Err(coded_error(
            cx,
            &format!(
                "The \"pathObject\" argument must be of type object. Received {}",
                parts.type_of()
            ),
            "ERR_INVALID_ARG_TYPE",
        ));
    }
    let field = |name: &str, cx: &mut Context| -> JsResult<String> {
        let value = get(&parts, name, cx)?;
        if value.is_null_or_undefined() {
            Ok(String::new())
        } else {
            text_of(&value, cx)
        }
    };
    let root = field("root", cx)?;
    let dir = match field("dir", cx)? {
        d if d.is_empty() => root.clone(),
        d => d,
    };
    let base = match field("base", cx)? {
        b if !b.is_empty() => b,
        _ => {
            let ext = field("ext", cx)?;
            let ext = if !ext.is_empty() && !ext.starts_with('.') {
                format!(".{ext}")
            } else {
                ext
            };
            format!("{}{ext}", field("name", cx)?)
        }
    };
    let sep = if F == WIN32 { "\\" } else { "/" };
    Ok(js_text(&if dir.is_empty() {
        base
    } else if dir == root {
        format!("{dir}{base}")
    } else {
        format!("{dir}{sep}{base}")
    }))
}

fn to_namespaced<const F: u8>(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let value = arg(args, 0);
    if F != WIN32 || !value.is_string() {
        return Ok(value);
    }
    let path = text_of(&value, cx)?;
    let cwd = cwd(cx, F);
    Ok(js_text(&win32_to_namespaced(&path, &cwd)))
}

/// `path.matchesGlob(path, pattern)`: `*`, `**`, `?` and `[…]`, separators in the flavour's.
fn matches_glob<const F: u8>(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let path = fast_string(&arg(args, 0), "path", cx)?;
    let pattern = fast_string(&arg(args, 1), "pattern", cx)?;
    if F == POSIX {
        Ok(glob(pattern.as_str().as_bytes(), path.as_str().as_bytes()).into())
    } else {
        let p = path.as_str().replace('\\', "/");
        let pat = pattern.as_str().replace('\\', "/");
        Ok(glob(pat.as_bytes(), p.as_bytes()).into())
    }
}

fn glob(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.first() {
        None => text.is_empty(),
        Some(b'*') if pattern.get(1) == Some(&b'*') => {
            let rest = pattern[2..].strip_prefix(b"/").unwrap_or(&pattern[2..]);
            (0..=text.len()).any(|at| (at == 0 || text[at - 1] == b'/') && glob(rest, &text[at..]))
                || (0..=text.len())
                    .any(|at| glob(rest, &text[at..]) && !text[..at].is_empty() && rest.is_empty())
        }
        Some(b'*') => (0..=text.len())
            .take_while(|&at| at == 0 || text[at - 1] != b'/')
            .any(|at| glob(&pattern[1..], &text[at..])),
        Some(b'?') => text.first().is_some_and(|&c| c != b'/') && glob(&pattern[1..], &text[1..]),
        Some(b'[') => {
            let Some(close) = pattern.iter().position(|&c| c == b']') else {
                return text.first() == Some(&b'[') && glob(&pattern[1..], &text[1..]);
            };
            let Some(&c) = text.first() else { return false };
            let set = &pattern[1..close];
            let (negate, set) = match set.first() {
                Some(b'!') | Some(b'^') => (true, &set[1..]),
                _ => (false, set),
            };
            let mut hit = false;
            let mut i = 0;
            while i < set.len() {
                if i + 2 < set.len() && set[i + 1] == b'-' {
                    hit |= set[i] <= c && c <= set[i + 2];
                    i += 3;
                } else {
                    hit |= set[i] == c;
                    i += 1;
                }
            }
            hit != negate && glob(&pattern[close + 1..], &text[1..])
        }
        Some(&p) => text.first() == Some(&p) && glob(&pattern[1..], &text[1..]),
    }
}

const fn functions<const F: u8>() -> [(&'static str, usize, NativeFunctionPointer); 13] {
    [
        ("join", 0, join::<F>),
        ("resolve", 0, resolve::<F>),
        ("normalize", 1, normalize::<F>),
        ("isAbsolute", 1, is_absolute::<F>),
        ("relative", 2, relative::<F>),
        ("dirname", 1, dirname::<F>),
        ("basename", 2, basename::<F>),
        ("extname", 1, extname::<F>),
        ("parse", 1, parse::<F>),
        ("format", 1, format::<F>),
        ("toNamespacedPath", 1, to_namespaced::<F>),
        ("_makeLong", 1, to_namespaced::<F>),
        ("matchesGlob", 2, matches_glob::<F>),
    ]
}

fn flavour(
    context: &mut Context,
    list: &[(&str, usize, NativeFunctionPointer)],
    sep: &str,
    delimiter: &str,
) -> JsResult<boa_engine::JsObject> {
    let path = object(context);
    for (name, length, f) in list {
        let f = function(context, name, *length, *f);
        path.set(JsString::from(*name), f, false, context)?;
    }
    path.set(js_string!("sep"), js_text(sep), false, context)?;
    path.set(js_string!("delimiter"), js_text(delimiter), false, context)?;
    Ok(path)
}

/// `require('path')`, with its `posix` and `win32`; `path/posix` and `path/win32` are those two.
pub(crate) fn module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let posix = flavour(context, &functions::<POSIX>(), "/", ":")?;
    let win32 = flavour(context, &functions::<WIN32>(), "\\", ";")?;
    let own = if cfg!(windows) {
        flavour(context, &functions::<MIXED>(), "/", ";")?
    } else {
        posix.clone()
    };
    for path in [&posix, &win32, &own] {
        path.set(js_string!("posix"), posix.clone(), false, context)?;
        path.set(js_string!("win32"), win32.clone(), false, context)?;
    }
    Ok(own.into())
}

pub(crate) fn posix_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let path = crate::modules::node_module(context, "path")?;
    get(&path, "posix", context)
}

pub(crate) fn win32_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let path = crate::modules::node_module(context, "path")?;
    get(&path, "win32", context)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn posix_as_node() {
        assert_eq!(posix_normalize("a/b/../c/./d"), "a/c/d");
        assert_eq!(posix_normalize("/a//b/"), "/a/b/");
        assert_eq!(posix_normalize("../x"), "../x");
        assert_eq!(posix_normalize("./"), "./");
        assert_eq!(posix_normalize(""), ".");
        assert_eq!(posix_normalize("/.."), "/");
        assert_eq!(posix_normalize("a/../../b"), "../b");
        assert_eq!(posix_join(&v(&["/a", "b", "../c"])), "/a/c");
        assert_eq!(posix_join(&v(&["", ""])), ".");
        assert_eq!(
            posix_resolve(&v(&["/foo/bar", "./baz"]), "/cwd"),
            "/foo/bar/baz"
        );
        assert_eq!(
            posix_resolve(&v(&["/foo/bar", "/tmp/file/"]), "/cwd"),
            "/tmp/file"
        );
        assert_eq!(posix_resolve(&v(&["a", "../b"]), "/cwd"), "/cwd/b");
        assert_eq!(
            posix_relative_resolved("/data/orandea/test/aaa", "/data/orandea/impl/bbb"),
            "../../impl/bbb"
        );
        assert_eq!(posix_relative_resolved("/a/b", "/a/b/c/d"), "c/d");
        assert_eq!(posix_relative_resolved("/a/b/c", "/a"), "../..");
        assert_eq!(posix_dirname("/a/b/"), "/a");
        assert_eq!(posix_dirname("a"), ".");
        assert_eq!(posix_dirname("/"), "/");
        assert_eq!(
            basename_with("/a/b.html", Some(".html"), 0, is_posix_sep),
            "b"
        );
        assert_eq!(basename_with("/a/b/", None, 0, is_posix_sep), "b");
        assert_eq!(basename_with("aaa", Some("a"), 0, is_posix_sep), "aa");
        assert_eq!(extname_with("index.coffee.md", 0, is_posix_sep), ".md");
        assert_eq!(extname_with("index.", 0, is_posix_sep), ".");
        assert_eq!(extname_with(".index", 0, is_posix_sep), "");
        assert_eq!(extname_with("..", 0, is_posix_sep), "");
        let p = posix_parse("/home/user/dir/file.txt");
        assert_eq!(
            (
                p.root.as_str(),
                p.dir.as_str(),
                p.base.as_str(),
                p.ext.as_str(),
                p.name.as_str()
            ),
            ("/", "/home/user/dir", "file.txt", ".txt", "file")
        );
        let p = posix_parse("/file");
        assert_eq!(
            (p.root.as_str(), p.dir.as_str(), p.base.as_str()),
            ("/", "/", "file")
        );
        let p = posix_parse("a/b");
        assert_eq!(
            (p.root.as_str(), p.dir.as_str(), p.base.as_str()),
            ("", "a", "b")
        );
    }

    #[test]
    fn win32_as_node() {
        assert_eq!(
            win32_normalize("C:\\temp\\\\foo\\bar\\..\\"),
            "C:\\temp\\foo\\"
        );
        assert_eq!(
            win32_normalize("C:////temp\\\\/\\/\\/foo/bar"),
            "C:\\temp\\foo\\bar"
        );
        assert_eq!(win32_normalize("\\\\server\\share"), "\\\\server\\share\\");
        assert_eq!(win32_normalize("C:"), "C:.");
        assert_eq!(
            win32_join(&v(&["//server", "share"])),
            "\\\\server\\share\\"
        );
        assert_eq!(win32_join(&v(&["\\\\\\x", "y"])), "\\x\\y");
        assert_eq!(
            win32_join(&v(&["\\\\server\\share", "x"])),
            "\\\\server\\share\\x"
        );
        assert_eq!(win32_join(&v(&["a", "b"])), "a\\b");
        assert_eq!(
            win32_resolve(&v(&["C:\\foo", "bar"]), "D:\\cwd"),
            "C:\\foo\\bar"
        );
        assert_eq!(win32_resolve(&v(&["/foo"]), "D:\\cwd"), "D:\\foo");
        assert_eq!(win32_resolve(&v(&["a"]), "D:\\cwd"), "D:\\cwd\\a");
        assert_eq!(
            win32_relative("C:\\orandea\\test\\aaa", "C:\\orandea\\impl\\bbb", "C:\\"),
            "..\\..\\impl\\bbb"
        );
        assert_eq!(win32_relative("C:\\a", "D:\\b", "C:\\"), "D:\\b");
        assert_eq!(win32_dirname("C:\\a\\b"), "C:\\a");
        assert_eq!(win32_dirname("C:\\"), "C:\\");
        assert_eq!(win32_dirname("\\\\server\\share\\x"), "\\\\server\\share\\");
        assert!(win32_is_absolute("C:/x") && win32_is_absolute("\\x") && !win32_is_absolute("C:x"));
        let p = win32_parse("C:\\path\\dir\\file.txt");
        assert_eq!(
            (
                p.root.as_str(),
                p.dir.as_str(),
                p.base.as_str(),
                p.name.as_str()
            ),
            ("C:\\", "C:\\path\\dir", "file.txt", "file")
        );
        assert_eq!(win32_to_namespaced("C:\\x", "C:\\"), "\\\\?\\C:\\x");
    }

    #[test]
    fn mixed_reads_both_and_writes_slashes() {
        assert_eq!(
            mixed_normalize("C:\\Users\\me\\..\\vault"),
            "C:/Users/vault"
        );
        assert_eq!(mixed_join(&v(&["a", "b/../c", "d.md"])), "a/c/d.md");
        assert_eq!(
            mixed_resolve(&v(&["/vault", "notes", "../x.md"]), "C:/cwd"),
            "/vault/x.md"
        );
        assert_eq!(mixed_resolve(&v(&["notes"]), "C:/cwd"), "C:/cwd/notes");
        assert_eq!(mixed_resolve(&v(&["C:\\"]), "D:/cwd"), "C:/");
        assert_eq!(mixed_relative("C:/a/b", "C:/a/c/d", "C:/"), "../c/d");
        assert_eq!(mixed_dirname("C:\\a\\b.md"), "C:/a");
        assert!(mixed_is_absolute("C:\\x"));
        assert!(
            glob(b"**/*.md", b"a/b/c.md") && glob(b"*.md", b"c.md") && !glob(b"*.md", b"a/c.md")
        );
    }
}
