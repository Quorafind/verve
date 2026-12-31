use std::rc::Rc;

use boa_engine::{Context, JsResult, JsValue, js_string};
use verve::browser_net::RequestSource;
use verve::native::text_of;

use crate::dom::NodeId;
use crate::state::shared;
use crate::{FileRequest, FontFaceId, ScrollRequest};

pub(crate) type LinkPreviewFilter = Box<dyn Fn(&url::Url, &url::Url, crate::Modifiers) -> bool>;
pub(crate) type DialogHandler = Rc<dyn Fn(DialogRequest) -> DialogAnswer>;

/// Which kind of synchronous modal dialog a script opened.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt { default: String },
}

/// A synchronous modal dialog requested by `window.alert`, `window.confirm` or `window.prompt`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct DialogRequest {
    /// Serialized origin of the calling window (`"https://site.test"`, or `"null"` for opaque).
    pub origin: String,
    pub kind: DialogKind,
    pub message: String,
}

/// The person's answer to a [`DialogRequest`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum DialogAnswer {
    /// The person confirmed (`alert` closed, `confirm` -> `true`, `prompt` -> text).
    Ok(Option<String>),
    /// The person cancelled or the host suppressed the dialog (`confirm` -> `false`, `prompt` -> `null`).
    Cancel,
}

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
    /// 判定用户激活的链接是否交给宿主预览。参数依次为顶层页面、解析后的目标和修饰键。
    /// 不安装策略时保留标准链接行为。过滤器在默认操作中调用，不能重入文档。
    pub fn set_link_preview_filter(
        &self,
        filter: impl Fn(&url::Url, &url::Url, crate::Modifiers) -> bool + 'static,
    ) {
        self.state.borrow_mut().link_preview_filter = Some(Box::new(filter));
    }
}

impl crate::Document {
    /// 顶层导航遇到无法显示的类型（压缩包、安装包、PDF 等）时改为请求下载，与附件的处理相同。
    /// 下载请求同时带上 `blob:` 地址的内容。默认仍按标记读取，供没有下载能力的宿主使用。
    pub fn save_what_is_not_shown(&self) {
        self.state.borrow_mut().save_unshown = true;
    }

    /// Handles `window.alert`, `window.confirm` and `window.prompt` synchronously while the
    /// calling script waits. Without a handler, dialogs queue [`Request::Alert`] and answer as
    /// though blocked (`undefined`, `false`, `null`).
    pub fn set_dialog_handler(&self, handler: impl Fn(DialogRequest) -> DialogAnswer + 'static) {
        self.state.borrow_mut().dialog_handler = Some(Rc::new(handler));
    }
}

fn arg_or_empty(args: &[JsValue], index: usize, context: &mut Context) -> JsResult<String> {
    match args.get(index) {
        Some(value) if !value.is_undefined() => text_of(value, context),
        _ => Ok(String::new()),
    }
}

fn ask_dialog(
    context: &mut Context,
    name: &str,
    kind: DialogKind,
    message: String,
) -> Option<DialogAnswer> {
    let doc = crate::bind::frames::window_document(context);
    let (handler, origin) = {
        let state = shared(context);
        let state = state.borrow();
        if !state.fully_active(doc) {
            return None;
        }
        if state.sandboxed(doc, "allow-modals") {
            drop(state);
            let said = format!(
                "Ignored call to '{name}()'. The document is sandboxed, and the 'allow-modals' \
                 keyword is not set."
            );
            verve::console_line(context, verve::Level::Warn, said);
            return None;
        }
        (state.dialog_handler.clone(), state.document_origin(doc))
    };
    if let Some(handler) = handler {
        return Some(handler(DialogRequest {
            origin,
            kind,
            message,
        }));
    }
    shared(context)
        .borrow_mut()
        .requests
        .push(Request::Alert(message));
    None
}

pub(crate) fn js_alert(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let message = match args.first() {
        Some(value) => text_of(value, cx)?,
        None => String::new(),
    };
    let _ = ask_dialog(cx, "alert", DialogKind::Alert, message);
    Ok(JsValue::undefined())
}

pub(crate) fn js_confirm(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let message = arg_or_empty(args, 0, cx)?;
    let ok = matches!(
        ask_dialog(cx, "confirm", DialogKind::Confirm, message),
        Some(DialogAnswer::Ok(_))
    );
    Ok(ok.into())
}

pub(crate) fn js_prompt(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let message = arg_or_empty(args, 0, cx)?;
    let default = arg_or_empty(args, 1, cx)?;
    match ask_dialog(cx, "prompt", DialogKind::Prompt { default }, message) {
        Some(DialogAnswer::Ok(answer)) => Ok(js_string!(answer.unwrap_or_default()).into()),
        _ => Ok(JsValue::null()),
    }
}

/// What a form sent with `POST` takes along.
#[derive(Clone, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FormBody {
    pub content_type: String,
    #[cfg_attr(feature = "renderer-process", serde(with = "serde_bytes"))]
    pub bytes: Vec<u8>,
}

// 登录表单可能含一次性凭据。诊断只记录大小，不能输出正文。
impl std::fmt::Debug for FormBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FormBody")
            .field("length", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// What a script asked of the window that only the embedder can do.
///
/// 地址和剪贴板内容来自不可信脚本；即使地址限于 HTTP(S)，宿主仍须检查网络权限和用户授权。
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
    /// `Content-Disposition: attachment`, in which case the load failed with `ERR_FAILED`. What a
    /// form sent with `POST` got is in `blob`: asking for it again would send the form twice.
    Download {
        url: String,
        filename: Option<String>,
        /// The answer's `Content-Disposition`, when it is one that came to be shown.
        disposition: Option<String>,
        /// `blob:` 地址的内容和类型，在点击时取出，脚本随后撤销地址也不影响保存。
        /// 这种地址只为调用过 [`crate::Document::save_what_is_not_shown`] 的宿主读取。
        blob: Option<(Vec<u8>, String)>,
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
    /// A form sent with `POST` (its `submit` event not prevented, or `form.submit()`): one sent
    /// with `GET` goes as [`Request::Navigate`] or [`Request::Open`]. `window` is the name of the
    /// window it goes to when that is not this one, as [`Request::Open`] names it.
    Submit {
        url: String,
        window: Option<String>,
        body: FormBody,
    },
    /// A form was not sent: `message` says what is wrong with the field that was focused.
    InvalidField {
        message: String,
    },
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
    /// `window.open(url, name, features)` with a host-allocated cross-process window handle
    /// (for `window.opener` / `postMessage` / `closed` / `close()`).
    OpenLinked {
        url: String,
        name: String,
        features: String,
        handle: u64,
    },
}
