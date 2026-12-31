//! 文件名对应的类型，与网页服务器给出的一致。页面加载、`file:` 请求和下载命名共用这一张表。
//! 只列出网页常用的类型，完整注册表会增加约 100 KB。其余均为 `application/octet-stream`。

use std::path::Path;

const TYPES: &[(&str, &str)] = &[
    ("html", "text/html"),
    ("htm", "text/html"),
    ("xhtml", "application/xhtml+xml"),
    ("js", "text/javascript"),
    ("mjs", "text/javascript"),
    ("cjs", "text/javascript"),
    ("css", "text/css"),
    ("json", "application/json"),
    ("map", "application/json"),
    ("webmanifest", "application/manifest+json"),
    ("xml", "text/xml"),
    ("txt", "text/plain"),
    ("md", "text/markdown"),
    ("csv", "text/csv"),
    ("ics", "text/calendar"),
    ("svg", "image/svg+xml"),
    ("png", "image/png"),
    ("apng", "image/apng"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("bmp", "image/bmp"),
    ("ico", "image/x-icon"),
    ("cur", "image/x-icon"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("woff", "font/woff"),
    ("woff2", "font/woff2"),
    ("ttf", "font/ttf"),
    ("otf", "font/otf"),
    ("eot", "application/vnd.ms-fontobject"),
    ("wasm", "application/wasm"),
    ("pdf", "application/pdf"),
    ("zip", "application/zip"),
    ("gz", "application/gzip"),
    ("tar", "application/x-tar"),
    ("7z", "application/x-7z-compressed"),
    ("rar", "application/vnd.rar"),
    ("bin", "application/octet-stream"),
    ("mp3", "audio/mpeg"),
    ("wav", "audio/wav"),
    ("ogg", "audio/ogg"),
    ("oga", "audio/ogg"),
    ("opus", "audio/ogg"),
    ("flac", "audio/flac"),
    ("m4a", "audio/mp4"),
    ("aac", "audio/aac"),
    ("mid", "audio/midi"),
    ("mp4", "video/mp4"),
    ("m4v", "video/mp4"),
    ("webm", "video/webm"),
    ("ogv", "video/ogg"),
    ("mov", "video/quicktime"),
    ("avi", "video/x-msvideo"),
    ("mpeg", "video/mpeg"),
    ("vtt", "text/vtt"),
    ("rtf", "application/rtf"),
    ("doc", "application/msword"),
    ("xls", "application/vnd.ms-excel"),
    ("ppt", "application/vnd.ms-powerpoint"),
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
];

/// The type a file named like `path` is.
pub fn of_path(path: &Path) -> &'static str {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let lower = extension.to_ascii_lowercase();
    TYPES
        .iter()
        .find(|(known, _)| *known == lower)
        .map_or("application/octet-stream", |(_, mime)| mime)
}

/// An extension a file of type `mime` is usually given, if it has a distinctive one.
pub fn extension_of(mime: &str) -> Option<&'static str> {
    if mime == "application/octet-stream" {
        return None;
    }
    TYPES
        .iter()
        .find(|(_, known)| *known == mime)
        .map(|(extension, _)| *extension)
}

/// The extensions the `accept` attribute of a file input names, without their dots: `.png` is
/// itself, a type is every extension of it, and `image/*` those of all pictures. What this table
/// does not know names nothing.
pub fn accepted(accept: &str) -> Vec<String> {
    let mut extensions: Vec<String> = Vec::new();
    for token in accept.split(',').map(|t| t.trim().to_ascii_lowercase()) {
        let own = token.strip_prefix('.').filter(|own| !own.is_empty());
        let kind = token.strip_suffix('*').filter(|kind| kind.ends_with('/'));
        let named = TYPES.iter().filter(|(_, mime)| match kind {
            Some(kind) => mime.starts_with(kind),
            None => *mime == token,
        });
        for extension in own
            .into_iter()
            .chain(named.map(|(extension, _)| *extension))
        {
            if !extensions.iter().any(|known| known == extension) {
                extensions.push(extension.to_owned());
            }
        }
    }
    extensions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_names_extensions_types_and_whole_kinds() {
        assert_eq!(accepted(".PNG, image/jpeg,.jpg"), ["png", "jpg", "jpeg"]);
        let pictures = accepted("image/*");
        for picture in ["png", "webp", "svg", "avif"] {
            assert!(pictures.iter().any(|known| known == picture), "{picture}");
        }
        assert!(!pictures.iter().any(|known| known == "mp4"));
        for nothing in ["", " , ", ".", "*/*", "application/x-unknown", "*"] {
            assert!(accepted(nothing).is_empty(), "{nothing}");
        }
    }

    #[test]
    fn a_file_is_the_type_its_extension_says_whatever_the_case() {
        for (name, mime) in [
            ("index.HTML", "text/html"),
            ("a/b/app.mjs", "text/javascript"),
            ("font.woff2", "font/woff2"),
            ("x.wasm", "application/wasm"),
            ("noextension", "application/octet-stream"),
            ("archive.unknown", "application/octet-stream"),
        ] {
            assert_eq!(of_path(Path::new(name)), mime, "{name}");
        }
    }
}
