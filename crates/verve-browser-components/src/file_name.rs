//! 下载文件的命名。响应头、网页和地址都不可信，这里得到的名称只含一个安全的路径分量。

use crate::mime;

/// 常见文件系统的单个名称上限是 255 字节。为重名编号和未完成文件的后缀留出余量。
const MAX_BYTES: usize = 200;
const FALLBACK: &str = "download";

/// 依次采用响应的 `filename`、网页的 `download` 和地址的最后一段。
/// 名称没有扩展名时按类型补上，`octet-stream` 不提供信息。
pub fn suggest(
    disposition: &str,
    suggested: Option<&str>,
    from_url: Option<&str>,
    mime: &str,
) -> String {
    let given = |name: &str| (!name.trim().is_empty()).then(|| name.to_owned());
    let name = from_disposition(disposition)
        .and_then(|name| given(&name))
        .or_else(|| suggested.and_then(given))
        .or_else(|| from_url.map(decode).and_then(|name| given(&name)))
        .unwrap_or_else(|| FALLBACK.to_owned());
    let name = clean(&name);
    if name.contains('.') {
        return name;
    }
    match mime::extension_of(mime) {
        Some(extension) => format!("{name}.{extension}"),
        None => name,
    }
}

/// `Content-Disposition` 给出的名称。`filename*`（RFC 5987）优先于 `filename`。
pub fn from_disposition(value: &str) -> Option<String> {
    let mut plain = None;
    for part in parameters(value).skip(1) {
        let Some((key, text)) = part.split_once('=') else {
            continue;
        };
        let (key, text) = (key.trim(), text.trim());
        if key.eq_ignore_ascii_case("filename*") {
            // 字符集和语言标签后才是名称，其中的单引号已被编码。
            return Some(decode(text.trim_matches('"').rsplit('\'').next()?));
        }
        if key.eq_ignore_ascii_case("filename") && plain.is_none() {
            plain = Some(unquote(text));
        }
    }
    plain
}

/// 按分号拆分参数，引号中的分号属于名称。
fn parameters(value: &str) -> impl Iterator<Item = &str> {
    let (mut quoted, mut escaped) = (false, false);
    value.split(move |c: char| {
        let inside = quoted;
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ => {}
        }
        c == ';' && !inside
    })
}

fn unquote(text: &str) -> String {
    let Some(inner) = text.strip_prefix('"') else {
        return text.to_owned();
    };
    let mut name = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            // 旧服务器会写未转义的 Windows 路径，只还原协议规定的两种转义。
            '\\' => match chars.next() {
                Some(next @ ('"' | '\\')) => name.push(next),
                Some(next) => name.extend(['\\', next]),
                None => {}
            },
            c => name.push(c),
        }
    }
    name
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    let digit = |at: usize| bytes.get(at).and_then(|b| char::from(*b).to_digit(16));
    while at < bytes.len() {
        if bytes[at] == b'%'
            && let (Some(high), Some(low)) = (digit(at + 1), digit(at + 2))
        {
            out.push((high * 16 + low) as u8);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 去掉目录、文件系统拒绝的字符，以及会让名称看起来像另一种文件的不可见字符。
pub fn clean(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut cleaned: String = last
        .chars()
        .filter(|c| !invisible(*c))
        .map(|c| {
            if c.is_control() || "<>:\"|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    // Windows 会忽略结尾的点和空格。开头的点会让文件在 macOS 和 Linux 上隐藏。
    cleaned.truncate(cleaned.trim_end_matches(['.', ' ']).len());
    let start = cleaned.len() - cleaned.trim_start_matches(['.', ' ']).len();
    cleaned.drain(..start);
    if cleaned.is_empty() {
        return FALLBACK.to_owned();
    }
    if reserved(&cleaned) {
        cleaned.insert(0, '_');
    }
    shorten(cleaned)
}

/// 方向控制符可以把 `exe` 显示在文件名中间，零宽字符能藏住真正的扩展名。
fn invisible(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// Windows 的设备名，带扩展名时同样无法创建。
fn reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let numbered = |prefix: &str| {
        stem.len() == 4
            && stem
                .get(..3)
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            && stem.as_bytes()[3].is_ascii_digit()
    };
    ["con", "prn", "aux", "nul"]
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
        || numbered("com")
        || numbered("lpt")
}

fn shorten(name: String) -> String {
    if name.len() <= MAX_BYTES {
        return name;
    }
    let (stem, extension) = split(&name);
    // 过长的“扩展名”只是名称的一部分，不值得保留。
    let extension = if extension.len() <= 32 { extension } else { "" };
    let end = stem.floor_char_boundary(MAX_BYTES - extension.len());
    format!("{}{extension}", stem[..end].trim_end())
}

/// 名称和带点的扩展名。`archive.tar.gz` 的编号要加在 `.tar.gz` 之前。
pub fn split(name: &str) -> (&str, &str) {
    let Some(dot) = name.rfind('.').filter(|dot| *dot > 0) else {
        return (name, "");
    };
    let at = name[..dot]
        .rfind('.')
        .filter(|inner| *inner > 0 && name[*inner..dot].eq_ignore_ascii_case(".tar"))
        .unwrap_or(dot);
    name.split_at(at)
}

/// 同名文件已存在时的第 `number` 个候选，例如 `report (2).pdf`。
pub fn numbered(name: &str, number: u32) -> String {
    if number == 0 {
        return name.to_owned();
    }
    let (stem, extension) = split(name);
    format!("{stem} ({number}){extension}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_response_names_the_file_before_the_page_and_the_address() {
        let name = |disposition, suggested, url, mime| suggest(disposition, suggested, url, mime);
        assert_eq!(
            name(
                "attachment; filename=\"a;b.txt\"",
                Some("page.txt"),
                None,
                ""
            ),
            "a;b.txt"
        );
        assert_eq!(
            name(
                "attachment; filename=x.txt; filename*=UTF-8''%E6%8A%A5%E5%91%8A.pdf",
                None,
                None,
                ""
            ),
            "报告.pdf"
        );
        assert_eq!(
            name("attachment", Some("page.txt"), Some("u.bin"), ""),
            "page.txt"
        );
        assert_eq!(name("", None, Some("a%20b.zip"), ""), "a b.zip");
        assert_eq!(name("", None, Some("nosave"), "text/plain"), "nosave.txt");
        assert_eq!(
            name("", None, Some("raw"), "application/octet-stream"),
            "raw"
        );
        assert_eq!(name("", Some(" "), None, "application/pdf"), "download.pdf");
        assert_eq!(
            name("attachment; filename=\"a\\\"b.txt\"", None, None, ""),
            "a_b.txt"
        );
    }

    #[test]
    fn a_name_can_not_leave_the_folder_or_disguise_its_type() {
        for (given, kept) in [
            ("../../.ssh/authorized_keys", "authorized_keys"),
            ("C:\\Windows\\evil.dll", "evil.dll"),
            ("..", "download"),
            (".bashrc", "bashrc"),
            ("trailing. . ", "trailing"),
            ("nul.txt", "_nul.txt"),
            ("COM1", "_COM1"),
            ("common.txt", "common.txt"),
            ("invoice\u{202e}fdp.exe", "invoicefdp.exe"),
            ("a\nb:c?.txt", "a_b_c_.txt"),
        ] {
            assert_eq!(clean(given), kept, "{given}");
        }
        let long = clean(&format!("{}.tar.gz", "长".repeat(400)));
        assert!(long.len() <= MAX_BYTES && long.ends_with("长.tar.gz"));
    }

    #[test]
    fn copies_are_numbered_before_the_extension() {
        assert_eq!(numbered("report.pdf", 0), "report.pdf");
        assert_eq!(numbered("report.pdf", 2), "report (2).pdf");
        assert_eq!(numbered("site.tar.gz", 1), "site (1).tar.gz");
        assert_eq!(numbered("LICENSE", 1), "LICENSE (1)");
    }
}
