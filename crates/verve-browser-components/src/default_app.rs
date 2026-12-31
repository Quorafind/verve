//! macOS 上负责打开某种链接的应用，例如默认浏览器。
//!
//! 只有应用包能成为默认应用，直接运行的可执行文件不行。查询不改变任何系统设置。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSBundle, NSError, NSString, NSURL};

/// 打开某种链接的应用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handler {
    /// 应用包的文件名，不带 `.app`。
    pub name: String,
    pub path: PathBuf,
    /// 就是当前应用。同一应用的另一份拷贝也算。
    pub ours: bool,
}

/// 当前应用包的标识。直接运行可执行文件时没有。
pub fn bundle_id() -> Option<String> {
    let bundle = NSBundle::mainBundle();
    let path = path_of(&bundle.bundleURL())?;
    (path.extension()? == "app").then(|| id_of(&bundle))?
}

/// `url` 会交给哪个应用打开。`url` 只需要协议正确，例如 `https://example.com`。
pub fn handler(url: &str) -> Option<Handler> {
    let url = NSURL::URLWithString(&NSString::from_str(url))?;
    let app = NSWorkspace::sharedWorkspace().URLForApplicationToOpenURL(&url)?;
    let path = path_of(&app)?;
    let id = NSBundle::bundleWithURL(&app).and_then(|bundle| id_of(&bundle));
    Some(Handler {
        name: path.file_stem()?.to_string_lossy().into_owned(),
        ours: id.is_some() && id == bundle_id(),
        path,
    })
}

/// 请系统让当前应用打开 `scheme` 链接。更换默认浏览器时，系统会先询问用户。
/// `done` 在用户作答后调用，可能在其他线程。返回 `false` 表示没有应用包，或上次询问还没有结束。
pub fn take_over(scheme: &str, done: impl Fn() + Send + Sync + 'static) -> bool {
    static ASKING: AtomicBool = AtomicBool::new(false);
    if bundle_id().is_none() || ASKING.swap(true, Ordering::AcqRel) {
        return false;
    }
    let answered = RcBlock::new(move |_: *mut NSError| {
        ASKING.store(false, Ordering::Release);
        done();
    });
    NSWorkspace::sharedWorkspace()
        .setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(
            &NSBundle::mainBundle().bundleURL(),
            &NSString::from_str(scheme),
            Some(&answered),
        );
    true
}

/// 让当前应用打开它自己的 `scheme` 链接，例如登录后跳回应用的地址。立即生效，不询问用户。
pub fn register(scheme: &str) -> bool {
    bundle_id().is_some_and(|id| set_handler(scheme, &id))
}

/// 把 `scheme` 交还给其他能打开它的应用。没有这样的应用时不再指定默认应用。
pub fn unregister(scheme: &str) -> bool {
    let address = format!("{scheme}://");
    let Some(ours) = bundle_id().filter(|_| handler(&address).is_some_and(|app| app.ours)) else {
        return false;
    };
    let other = NSURL::URLWithString(&NSString::from_str(&address)).and_then(|url| {
        NSWorkspace::sharedWorkspace()
            .URLsForApplicationsToOpenURL(&url)
            .iter()
            .filter_map(|app| id_of(&*NSBundle::bundleWithURL(&app)?))
            .find(|id| *id != ours)
    });
    set_handler(scheme, other.as_deref().unwrap_or("None"))
}

fn set_handler(scheme: &str, bundle: &str) -> bool {
    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn LSSetDefaultHandlerForURLScheme(scheme: *const NSString, bundle: *const NSString)
        -> i32;
    }
    let (scheme, bundle) = (NSString::from_str(scheme), NSString::from_str(bundle));
    // SAFETY: NSString 与函数要求的 CFString 可以直接互换，两者在调用期间都有效。
    unsafe { LSSetDefaultHandlerForURLScheme(&*scheme, &*bundle) == 0 }
}

fn path_of(url: &NSURL) -> Option<PathBuf> {
    let path: Retained<NSString> = url.path()?;
    Some(Path::new(&path.to_string()).to_owned())
}

fn id_of(bundle: &NSBundle) -> Option<String> {
    bundle.bundleIdentifier().map(|id| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_program_can_look_but_not_take_over() {
        assert_eq!(bundle_id(), None);
        // 只读查询。没有登录会话的机器上可能没有答案。
        if let Some(browser) = handler("https://example.com") {
            assert!(!browser.ours);
            assert!(!browser.name.is_empty() && browser.path.extension().is_some());
        }
        assert_eq!(handler("verve-no-such-scheme://x"), None);
        assert!(!take_over("verve-no-such-scheme", || {}));
        assert!(!register("verve-no-such-scheme") && !unregister("verve-no-such-scheme"));
    }
}
