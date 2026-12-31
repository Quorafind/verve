use verve::browser_net::RequestSource;

use crate::dom::NodeId;
use crate::{FileRequest, FontFaceId, ScrollRequest};

pub(crate) type LinkPreviewFilter = Box<dyn Fn(&url::Url, &url::Url, crate::Modifiers) -> bool>;

/// 来源在发起时随请求入队。分流图片、字体或丢弃失效表单时，两者始终一起移动。
#[derive(Default)]
pub(crate) struct Requests(Vec<(Request, RequestSource)>);

impl Requests {
    pub(crate) fn push(&mut self, request: Request) {
        self.push_from(request, RequestSource::default());
    }

    pub(crate) fn push_from(&mut self, request: Request, source: RequestSource) {
        self.0.push((request, source));
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Request> {
        self.0.iter().map(|(request, _)| request)
    }

    pub(crate) fn contains(&self, request: &Request) -> bool {
        self.iter().any(|queued| queued == request)
    }

    pub(crate) fn extract_if(
        &mut self,
        take: impl Fn(&Request) -> bool,
    ) -> impl Iterator<Item = (Request, RequestSource)> {
        self.0.extract_if(.., move |(request, _)| take(request))
    }
}

impl crate::Document {
    /// 顶层表单提交时生成导航请求。默认仍向宿主报告表单节点。
    pub fn enable_form_navigation(&self) {
        self.state.borrow_mut().form_navigation = true;
    }

    /// 判定用户激活的链接是否交给宿主预览。参数依次为顶层页面、解析后的目标和修饰键。
    /// 不安装策略时保留标准链接行为。过滤器在默认操作中调用，不能重入文档。
    pub fn set_link_preview_filter(
        &self,
        filter: impl Fn(&url::Url, &url::Url, crate::Modifiers) -> bool + 'static,
    ) {
        self.state.borrow_mut().link_preview_filter = Some(Box::new(filter));
    }
}

/// UTF-8 表单编码的请求体。可能包含登录凭据，不写入调试日志。
#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FormPost(pub(crate) String);

impl std::fmt::Debug for FormPost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FormPost(<redacted>)")
    }
}

/// What a script asked of the window that only the embedder can do.
///
/// 地址和剪贴板内容来自不可信脚本；即使地址限于 HTTP(S)，宿主仍须检查网络权限和用户授权。
/// Submit 保留稳定的节点 API，宿主执行时须重新校验当时的 action，不能把它当作网络授权。
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum Request {
    /// Go to another page (`location.href = …`, a link pressed); in-page fragments are the
    /// document's own and never asked for.
    Navigate {
        url: String,
        replace: bool,
    },
    /// A trusted link accepted by [`crate::Document::set_link_preview_filter`].
    Preview {
        url: String,
    },
    /// `location.reload()`.
    Reload,
    /// Save what is at `url` instead of showing it: a link with a `download` attribute was
    /// pressed (`filename` is the attribute's value, if it has one), or a document came with
    /// `Content-Disposition: attachment`, in which case the load failed with `ERR_FAILED`.
    Download {
        url: String,
        filename: Option<String>,
    },
    /// `window.open(url, name, features)`, the address resolved.
    Open {
        url: String,
        name: String,
        features: String,
    },
    /// The clipboard is to hold this: `navigator.clipboard.writeText`/`write`, a copy or a cut.
    /// `custom` is every other format, by MIME type (`image/png`, a page's own).
    WriteClipboard {
        text: Option<String>,
        html: Option<String>,
        #[cfg_attr(
            feature = "renderer-process",
            serde(deserialize_with = "crate::bounded_vec::<_, _, 1024>")
        )]
        custom: Vec<(String, Vec<u8>)>,
    },
    /// `navigator.clipboard.readText`/`read` (the permission was granted): answer with
    /// [`crate::Document::settle_clipboard`] for this `call`.
    ReadClipboard {
        call: u64,
    },
    /// `alert`, `confirm` and `prompt`'s message (they answer as a browser that blocked them).
    Alert(String),
    /// `document.title` set.
    Title(String),
    Scroll(ScrollRequest),
    /// `requestFullscreen` (`Some`) or `exitFullscreen` (`None`).
    Fullscreen(Option<NodeId>),
    /// A form submitted (its `submit` event not prevented, or `form.submit()`).
    Submit(NodeId),
    /// An animation frame is wanted, on [`crate::FrameClock::Host`]: call [`crate::Document::frame`].
    Frame,
    /// A `FontFace` was asked to load (`face.load()`, `document.fonts.load`): fetch `url`, then
    /// call [`crate::Document::settle_font`].
    LoadFont {
        face: FontFaceId,
        url: String,
    },
    /// An `<img src>` needs its bytes: the embedder fetches them and calls
    /// [`crate::Document::set_image_bytes`] — or [`crate::Document::fail_image`] when there are none.
    Image(String),
    /// A person pressed a file input: answer with [`crate::Document::choose_files`] or [`crate::Document::cancel_files`].
    ChooseFiles(FileRequest),
    /// 同窗口提交的 application/x-www-form-urlencoded 表单，地址和正文都在提交时确定。
    PostForm {
        url: String,
        body: FormPost,
    },
}
