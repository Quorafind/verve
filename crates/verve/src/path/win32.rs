//! Node's `path.win32` flavour algorithms.

use super::{
    Parsed, PathBytes, find_ext, is_drive_letter, is_posix_sep, is_sep, no_ext,
    normalize_string_into, text,
};

pub(super) enum WinDevice {
    None,
    Drive([u8; 2]),
    Unc(Vec<u8>),
}

impl WinDevice {
    #[inline]
    pub(super) fn as_slice(&self) -> &[u8] {
        match self {
            Self::None => &[],
            Self::Drive(d) => d.as_slice(),
            Self::Unc(u) => u.as_slice(),
        }
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        matches!(self, Self::None)
    }
}

/// The root of a Windows path: a UNC share (`\\server\share`), a drive (`C:`, `C:\`), or a lone
/// separator. Answers the device (`C:`, `\\server\share`, or empty), where the root ends, and
/// whether it is absolute.
pub(super) fn win32_root(path: &[u8]) -> (WinDevice, usize, bool, bool) {
    let len = path.len();
    let mut device = WinDevice::None;
    let mut root_end = 0;
    let mut absolute = false;
    let mut whole_unc = false;
    if len == 0 {
        return (device, root_end, absolute, whole_unc);
    }
    let code = path[0];
    if len == 1 {
        if is_sep(code) {
            return (device, 1, true, false);
        }
        return (device, 0, false, false);
    }
    if is_sep(code) {
        absolute = true;
        if is_sep(path[1]) {
            let mut j = 2;
            let mut last = j;
            while j < len && !is_sep(path[j]) {
                j += 1;
            }
            if j < len && j != last {
                let first = &path[last..j];
                last = j;
                while j < len && is_sep(path[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_sep(path[j]) {
                        j += 1;
                    }
                    if j == len || j != last {
                        whole_unc = j == len;
                        let mut unc = Vec::with_capacity(3 + first.len() + (j - last));
                        unc.extend_from_slice(b"\\\\");
                        unc.extend_from_slice(first);
                        unc.push(b'\\');
                        unc.extend_from_slice(&path[last..j]);
                        device = WinDevice::Unc(unc);
                        root_end = j;
                    }
                }
            }
        } else {
            root_end = 1;
        }
    } else if is_drive_letter(code) && path[1] == b':' {
        device = WinDevice::Drive([code, b':']);
        root_end = 2;
        if len > 2 && is_sep(path[2]) {
            absolute = true;
            root_end = 3;
        }
    }
    (device, root_end, absolute, whole_unc)
}

pub(super) fn win32_normalize_bytes(bytes: &[u8]) -> PathBytes {
    let len = bytes.len();
    if len == 0 {
        return PathBytes::from_slice(b".");
    }
    if len == 1 {
        return if is_posix_sep(bytes[0]) {
            PathBytes::from_slice(b"\\")
        } else {
            PathBytes::from_slice(bytes)
        };
    }
    let (device, root_end, absolute, whole_unc) = win32_root(bytes);
    let dev = device.as_slice();
    if whole_unc {
        let mut out = PathBytes::with_capacity(dev.len() + 1);
        out.extend_from_slice(dev);
        out.push(b'\\');
        return out;
    }
    let mut out = PathBytes::with_capacity(len + 2);
    out.extend_from_slice(dev);
    if absolute {
        out.push(b'\\');
    }
    let base = out.len();
    if root_end < len {
        normalize_string_into(&bytes[root_end..], !absolute, b'\\', is_sep, &mut out);
    }
    if out.len() == base && !absolute {
        out.push(b'.');
    }
    if out.len() > base && is_sep(bytes[len - 1]) {
        out.push(b'\\');
    }
    out
}

#[cfg(test)]
pub(super) fn win32_normalize(path: &str) -> String {
    win32_normalize_bytes(path.as_bytes()).into_string()
}

pub(super) fn win32_is_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    match b.len() {
        0 => false,
        _ if is_sep(b[0]) => true,
        n => n > 2 && is_drive_letter(b[0]) && b[1] == b':' && is_sep(b[2]),
    }
}

pub(super) fn win32_join_bytes(paths: &[&str]) -> PathBytes {
    let mut total = 0usize;
    let mut non_empty = 0usize;
    let mut first: Option<&[u8]> = None;
    for &p in paths {
        if !p.is_empty() {
            if first.is_none() {
                first = Some(p.as_bytes());
            }
            total += p.len();
            non_empty += 1;
        }
    }
    let Some(first) = first else {
        return PathBytes::from_slice(b".");
    };
    let mut joined = PathBytes::with_capacity(total + non_empty);
    for &p in paths {
        if !p.is_empty() {
            if !joined.is_empty() {
                joined.push(b'\\');
            }
            joined.extend_from_slice(p.as_bytes());
        }
    }
    // A UNC root is kept only when the first part was one; `\\\\x` from joining is collapsed.
    let mut needs_replace = true;
    let mut slash_count = 0;
    if is_sep(first[0]) {
        slash_count += 1;
        if first.len() > 1 && is_sep(first[1]) {
            slash_count += 1;
            if first.len() > 2 {
                if is_sep(first[2]) {
                    slash_count += 1;
                } else {
                    needs_replace = false;
                }
            }
        }
    }
    if needs_replace {
        let jslice = joined.as_slice();
        while slash_count < jslice.len() && is_sep(jslice[slash_count]) {
            slash_count += 1;
        }
        if slash_count >= 2 {
            // Replace the leading `slash_count` separators with a single `\\`.
            joined.as_mut_slice()[slash_count - 1] = b'\\';
            return win32_normalize_bytes(&joined.as_slice()[slash_count - 1..]);
        }
    }
    win32_normalize_bytes(joined.as_slice())
}

#[cfg(test)]
pub(super) fn win32_join(paths: &[String]) -> String {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    win32_join_bytes(&refs).into_string()
}

pub(super) fn win32_resolve_bytes(
    paths: &[&str],
    get_cwd: impl FnOnce() -> PathBytes,
) -> PathBytes {
    let mut resolved_device = WinDevice::None;
    let mut resolved_absolute = false;
    // Collected in reverse (right-to-left) order: `(index_into_paths, root_end)`.
    let mut picked_stack = [(0usize, 0usize); 8];
    let mut picked_len = 0usize;
    let mut picked_heap: Vec<(usize, usize)> = Vec::new();
    for idx in (0..paths.len()).rev() {
        let p = paths[idx].as_bytes();
        if p.is_empty() {
            continue;
        }
        let (device, root_end, absolute, _) = win32_root(p);
        if !device.is_empty() {
            if !resolved_device.is_empty() {
                if !device
                    .as_slice()
                    .eq_ignore_ascii_case(resolved_device.as_slice())
                {
                    continue;
                }
            } else {
                resolved_device = device;
            }
        }
        if resolved_absolute {
            if !resolved_device.is_empty() {
                break;
            }
        } else {
            if picked_heap.is_empty() && picked_len < picked_stack.len() {
                picked_stack[picked_len] = (idx, root_end);
                picked_len += 1;
            } else {
                if picked_heap.is_empty() {
                    picked_heap.extend_from_slice(&picked_stack[..picked_len]);
                }
                picked_heap.push((idx, root_end));
            }
            resolved_absolute = absolute;
            if absolute && !resolved_device.is_empty() {
                break;
            }
        }
    }
    let picked: &[(usize, usize)] = if picked_heap.is_empty() {
        &picked_stack[..picked_len]
    } else {
        &picked_heap
    };
    let mut cwd_tail: Option<(PathBytes, usize)> = None;
    if !resolved_absolute || resolved_device.is_empty() {
        let cwd = get_cwd();
        let use_cwd = if resolved_device.is_empty() {
            true
        } else {
            let c = cwd.as_slice();
            c.len() >= 3 && c[..2].eq_ignore_ascii_case(resolved_device.as_slice()) && c[2] == b'\\'
        };
        if use_cwd {
            let (device, root_end, absolute, _) = win32_root(cwd.as_slice());
            let use_entry = if !device.is_empty() {
                if !resolved_device.is_empty() {
                    device
                        .as_slice()
                        .eq_ignore_ascii_case(resolved_device.as_slice())
                } else {
                    resolved_device = device;
                    true
                }
            } else {
                true
            };
            if use_entry && !resolved_absolute {
                resolved_absolute = absolute;
                cwd_tail = Some((cwd, root_end));
            }
        } else {
            // Fallback `[resolved_device, "\\"]`: same device, `root_end == dev.len() + 1`, empty tail, absolute = true.
            if !resolved_absolute {
                resolved_absolute = true;
            }
        }
    }
    let mut tail_cap = cwd_tail
        .as_ref()
        .map_or(0, |(s, re)| s.len().saturating_sub(*re) + 1);
    for &(idx, root_end) in picked {
        tail_cap += paths[idx].len().saturating_sub(root_end) + 1;
    }
    let mut resolved_tail = PathBytes::with_capacity(tail_cap);
    if let Some((ref c, root_end)) = cwd_tail {
        resolved_tail.extend_from_slice(&c.as_slice()[root_end..]);
        resolved_tail.push(b'\\');
    }
    for &(idx, root_end) in picked.iter().rev() {
        resolved_tail.extend_from_slice(&paths[idx].as_bytes()[root_end..]);
        resolved_tail.push(b'\\');
    }
    let dev = resolved_device.as_slice();
    let mut out = PathBytes::with_capacity(dev.len() + 1 + resolved_tail.len());
    out.extend_from_slice(dev);
    if resolved_absolute {
        out.push(b'\\');
    }
    normalize_string_into(
        resolved_tail.as_slice(),
        !resolved_absolute,
        b'\\',
        is_sep,
        &mut out,
    );
    if out.is_empty() {
        out.push(b'.');
    }
    out
}

pub(crate) fn win32_resolve(paths: &[String], cwd: &str) -> String {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    win32_resolve_bytes(&refs, || PathBytes::from_slice(cwd.as_bytes())).into_string()
}

pub(super) fn win32_relative(from: &str, to: &str, cwd: &str) -> String {
    if from == to {
        return String::new();
    }
    let from_orig = win32_resolve(&[from.to_owned()], cwd);
    let to_orig = win32_resolve(&[to.to_owned()], cwd);
    if from_orig == to_orig {
        return String::new();
    }
    let from = from_orig.to_ascii_lowercase();
    let to = to_orig.to_ascii_lowercase();
    if from == to {
        return String::new();
    }
    let (fb, tb, to_orig_b) = (from.as_bytes(), to.as_bytes(), to_orig.as_bytes());
    let mut from_start = 0;
    while from_start < fb.len() && fb[from_start] == b'\\' {
        from_start += 1;
    }
    let mut from_end = fb.len();
    while from_end - 1 > from_start && fb[from_end - 1] == b'\\' {
        from_end -= 1;
    }
    let from_len = from_end - from_start;
    let mut to_start = 0;
    while to_start < tb.len() && tb[to_start] == b'\\' {
        to_start += 1;
    }
    let mut to_end = tb.len();
    while to_end - 1 > to_start && tb[to_end - 1] == b'\\' {
        to_end -= 1;
    }
    let to_len = to_end - to_start;
    let length = from_len.min(to_len);
    let mut last_common: isize = -1;
    let mut i = 0;
    while i < length {
        let c = fb[from_start + i];
        if c != tb[to_start + i] {
            break;
        } else if c == b'\\' {
            last_common = i as isize;
        }
        i += 1;
    }
    if i != length {
        if last_common == -1 {
            return to_orig;
        }
    } else {
        if to_len > length {
            if tb[to_start + i] == b'\\' {
                return text(&to_orig_b[to_start + i + 1..]);
            }
            if i == 2 {
                return text(&to_orig_b[to_start + i..]);
            }
        }
        if from_len > length {
            if fb[from_start + i] == b'\\' {
                last_common = i as isize;
            } else if i == 2 {
                last_common = 3;
            }
        }
        if last_common == -1 {
            last_common = 0;
        }
    }
    let mut out = String::new();
    let mut j = (from_start as isize + last_common + 1) as usize;
    while j <= from_end {
        if j == from_end || fb[j] == b'\\' {
            out.push_str(if out.is_empty() { ".." } else { "\\.." });
        }
        j += 1;
    }
    let mut to_start = (to_start as isize + last_common) as usize;
    if !out.is_empty() {
        return format!("{out}{}", text(&to_orig_b[to_start.min(to_end)..to_end]));
    }
    if to_orig_b.get(to_start) == Some(&b'\\') {
        to_start += 1;
    }
    text(&to_orig_b[to_start.min(to_end)..to_end])
}

pub(super) fn win32_to_namespaced(path: &str, cwd: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let resolved = win32_resolve(&[path.to_owned()], cwd);
    let r = resolved.as_bytes();
    if r.len() <= 2 {
        return path.to_owned();
    }
    if r[0] == b'\\' {
        if r[1] == b'\\' && r[2] != b'?' && r[2] != b'.' {
            return format!("\\\\?\\UNC\\{}", &resolved[2..]);
        }
    } else if is_drive_letter(r[0]) && r[1] == b':' && r[2] == b'\\' {
        return format!("\\\\?\\{resolved}");
    }
    path.to_owned()
}

pub(super) fn win32_dirname(path: &str) -> String {
    let b = path.as_bytes();
    let len = b.len();
    if len == 0 {
        return ".".into();
    }
    if len == 1 {
        return if is_sep(b[0]) {
            path.to_owned()
        } else {
            ".".into()
        };
    }
    let mut root_end: isize = -1;
    let mut offset = 0;
    if is_sep(b[0]) {
        root_end = 1;
        offset = 1;
        if is_sep(b[1]) {
            let mut j = 2;
            let mut last = j;
            while j < len && !is_sep(b[j]) {
                j += 1;
            }
            if j < len && j != last {
                last = j;
                while j < len && is_sep(b[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_sep(b[j]) {
                        j += 1;
                    }
                    if j == len {
                        return path.to_owned();
                    }
                    if j != last {
                        root_end = j as isize + 1;
                        offset = j + 1;
                    }
                }
            }
        }
    } else if is_drive_letter(b[0]) && b[1] == b':' {
        root_end = if len > 2 && is_sep(b[2]) { 3 } else { 2 };
        offset = root_end as usize;
    }
    let mut end: isize = -1;
    let mut matched_slash = true;
    let mut i = len as isize - 1;
    while i >= offset as isize {
        if is_sep(b[i as usize]) {
            if !matched_slash {
                end = i;
                break;
            }
        } else {
            matched_slash = false;
        }
        i -= 1;
    }
    if end == -1 {
        if root_end == -1 {
            return ".".into();
        }
        end = root_end;
    }
    text(&b[..end as usize])
}

pub(super) fn drive_start(path: &str) -> usize {
    let b = path.as_bytes();
    if b.len() >= 2 && is_drive_letter(b[0]) && b[1] == b':' {
        2
    } else {
        0
    }
}

pub(super) fn win32_parse(path: &str) -> Parsed {
    let mut out = Parsed::default();
    let b = path.as_bytes();
    let len = b.len();
    if len == 0 {
        return out;
    }
    if len == 1 {
        if is_sep(b[0]) {
            out.root = path.to_owned();
            out.dir = path.to_owned();
        } else {
            out.base = path.to_owned();
            out.name = path.to_owned();
        }
        return out;
    }
    let mut root_end = 0;
    if is_sep(b[0]) {
        root_end = 1;
        if is_sep(b[1]) {
            let mut j = 2;
            let mut last = j;
            while j < len && !is_sep(b[j]) {
                j += 1;
            }
            if j < len && j != last {
                last = j;
                while j < len && is_sep(b[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_sep(b[j]) {
                        j += 1;
                    }
                    if j == len {
                        root_end = j;
                    } else if j != last {
                        root_end = j + 1;
                    }
                }
            }
        }
    } else if is_drive_letter(b[0]) && b[1] == b':' {
        if len <= 2 {
            out.root = path.to_owned();
            out.dir = path.to_owned();
            return out;
        }
        root_end = 2;
        if is_sep(b[2]) {
            if len == 3 {
                out.root = path.to_owned();
                out.dir = path.to_owned();
                return out;
            }
            root_end = 3;
        }
    }
    if root_end > 0 {
        out.root = text(&b[..root_end]);
    }
    let (start_part, start_dot, end, pre) = find_ext(b, root_end, is_sep);
    if end != -1 {
        let end = end as usize;
        if no_ext(start_part, start_dot, end as isize, pre) {
            out.base = text(&b[start_part..end]);
            out.name = out.base.clone();
        } else {
            let dot = start_dot as usize;
            out.name = text(&b[start_part..dot]);
            out.base = text(&b[start_part..end]);
            out.ext = text(&b[dot..end]);
        }
    }
    if start_part > 0 && start_part != root_end {
        out.dir = text(&b[..start_part - 1]);
    } else {
        out.dir = out.root.clone();
    }
    out
}
