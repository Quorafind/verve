//! macOS 的系统剪贴板，浏览器与 Electron 共用。
//!
//! 一次写入是一组格式：同一份内容的纯文本、HTML、图像等，粘贴方自己挑最合适的。
//! 写法与 Chromium 一致，其他程序（和真正的 Electron 应用）读到的格式才会相同。
//! 这里只搬运数据，不决定网页能不能读写。

use std::path::PathBuf;

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardItem, NSPasteboardNameFind,
    NSPasteboardType, NSPasteboardTypeFileURL, NSPasteboardTypeHTML, NSPasteboardTypePNG,
    NSPasteboardTypeRTF, NSPasteboardTypeString, NSPasteboardTypeTIFF, NSPasteboardTypeURL,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString, NSURL, ns_string};

/// HTML 不带编码声明时，系统按 Latin-1 解读，中文会变成乱码。Chromium 也加这一句。
const CHARSET: &str = "<meta charset='utf-8'>";

/// 网址的标题，Safari 与 Chromium 都用这个名字。
fn url_name() -> &'static NSPasteboardType {
    ns_string!("public.url-name")
}

/// 写入的一种格式。
#[derive(Clone, Copy, Debug)]
pub enum Item<'a> {
    Text(&'a str),
    Html(&'a str),
    Rtf(&'a str),
    Png(&'a [u8]),
    /// 网址与它的标题。
    Url {
        url: &'a str,
        title: &'a str,
    },
    /// 应用自己命名的格式。
    Data {
        kind: &'a str,
        bytes: &'a [u8],
    },
}

/// 一个剪贴板。
pub struct Pasteboard(Retained<NSPasteboard>);

impl Pasteboard {
    /// 复制、粘贴用的那个。
    pub fn general() -> Self {
        Self(NSPasteboard::generalPasteboard())
    }

    /// 各程序共享的查找内容（⌘E、⌘G）。
    pub fn find() -> Self {
        // SAFETY: 系统框架里的常量字符串。
        Self(NSPasteboard::pasteboardWithName(unsafe {
            NSPasteboardNameFind
        }))
    }

    /// 只有调用方知道名字的剪贴板：测试用它，不影响用户复制的内容。用完要 [`Self::discard`]。
    pub fn unique() -> Self {
        Self(NSPasteboard::pasteboardWithUniqueName())
    }

    /// 让系统丢掉 [`Self::unique`] 建的剪贴板，否则它会一直留到注销。
    pub fn discard(self) {
        // SAFETY: 方法没有参数和返回值，之后不再使用这个对象。
        unsafe { msg_send![&self.0, releaseGlobally] }
    }

    /// 用 `items` 换掉原有内容。空列表即清空。系统拒绝任何一种格式时返回 `false`。
    pub fn write(&self, items: &[Item]) -> bool {
        self.0.clearContents();
        if items.is_empty() {
            return true;
        }
        // 全部格式放在同一个条目里，粘贴方才知道它们是同一份内容。
        let entry = NSPasteboardItem::new();
        let stored = items.iter().all(|item| store(&entry, item));
        let entries = NSArray::from_retained_slice(&[ProtocolObject::from_retained(entry)]);
        self.0.writeObjects(&entries) && stored
    }

    pub fn text(&self) -> Option<String> {
        // SAFETY: 系统框架里的常量字符串。
        self.string(unsafe { NSPasteboardTypeString })
    }

    pub fn html(&self) -> Option<String> {
        // SAFETY: 同上。
        self.string(unsafe { NSPasteboardTypeHTML })
    }

    pub fn rtf(&self) -> Option<String> {
        // SAFETY: 同上。
        let bytes = self.bytes(unsafe { NSPasteboardTypeRTF })?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// 图像，统一成 PNG。截图工具和不少程序只放 TIFF。
    pub fn png(&self) -> Option<Vec<u8>> {
        // SAFETY: 同上。
        let (png, tiff) = unsafe { (NSPasteboardTypePNG, NSPasteboardTypeTIFF) };
        self.bytes(png).or_else(|| {
            let image = self.0.dataForType(tiff)?;
            to_png(&image)
        })
    }

    /// 网址与它的标题，标题可以为空。
    pub fn url(&self) -> Option<(String, String)> {
        // SAFETY: 同上。
        let url = self.string(unsafe { NSPasteboardTypeURL })?;
        Some((url, self.string(url_name()).unwrap_or_default()))
    }

    /// 在访达里复制的文件。
    pub fn files(&self) -> Vec<PathBuf> {
        let Some(entries) = self.0.pasteboardItems() else {
            return Vec::new();
        };
        let path = |entry: Retained<NSPasteboardItem>| {
            // SAFETY: 同上。
            let url = entry.stringForType(unsafe { NSPasteboardTypeFileURL })?;
            // 访达给的是按编号指向文件的网址，要由系统换成路径。
            let path = NSURL::URLWithString(&url)?.filePathURL()?.path()?;
            Some(PathBuf::from(path.to_string()))
        };
        entries.iter().filter_map(path).collect()
    }

    /// 名为 `kind` 的格式的原始数据。
    pub fn data(&self, kind: &str) -> Option<Vec<u8>> {
        self.bytes(&NSString::from_str(kind))
    }

    /// 现有的格式，用系统的名字。
    pub fn kinds(&self) -> Vec<String> {
        let kinds = self.0.types();
        kinds.map_or_else(Vec::new, |kinds| {
            kinds.iter().map(|k| k.to_string()).collect()
        })
    }

    /// 现有的格式里网页认识的那些，用 MIME 名。
    pub fn mime_types(&self) -> Vec<&'static str> {
        let kinds = self.kinds();
        // SAFETY: 同上。
        let known = unsafe {
            [
                ("text/plain", vec![NSPasteboardTypeString]),
                ("text/html", vec![NSPasteboardTypeHTML]),
                ("text/rtf", vec![NSPasteboardTypeRTF]),
                ("image/png", vec![NSPasteboardTypePNG, NSPasteboardTypeTIFF]),
                ("text/uri-list", vec![NSPasteboardTypeFileURL]),
            ]
        };
        let held = |names: &[&NSPasteboardType]| {
            names.iter().any(|name| kinds.contains(&name.to_string()))
        };
        let found = known.into_iter().filter(|(_, names)| held(names));
        found.map(|(mime, _)| mime).collect()
    }

    fn string(&self, kind: &NSPasteboardType) -> Option<String> {
        self.0.stringForType(kind).map(|text| text.to_string())
    }

    fn bytes(&self, kind: &NSPasteboardType) -> Option<Vec<u8>> {
        self.0.dataForType(kind).map(|data| data.to_vec())
    }
}

/// 把一种格式放进条目。
fn store(entry: &NSPasteboardItem, item: &Item) -> bool {
    let string = |text: &str, kind| entry.setString_forType(&NSString::from_str(text), kind);
    let data = |bytes: &[u8], kind| entry.setData_forType(&NSData::with_bytes(bytes), kind);
    // SAFETY: 系统框架里的常量字符串。
    unsafe {
        match *item {
            Item::Text(text) => string(text, NSPasteboardTypeString),
            Item::Html(html) => string(&format!("{CHARSET}{html}"), NSPasteboardTypeHTML),
            Item::Rtf(rtf) => data(rtf.as_bytes(), NSPasteboardTypeRTF),
            Item::Png(png) => data(png, NSPasteboardTypePNG),
            Item::Url { url, title } => {
                string(url, NSPasteboardTypeURL) && string(title, url_name())
            }
            Item::Data { kind, bytes } => data(bytes, &NSString::from_str(kind)),
        }
    }
}

fn to_png(image: &NSData) -> Option<Vec<u8>> {
    let bitmap = NSBitmapImageRep::imageRepWithData(image)?;
    // SAFETY: 空的属性表对任何类型都成立。
    let png = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    };
    png.map(|png| png.to_vec())
}

#[cfg(test)]
mod tests;
