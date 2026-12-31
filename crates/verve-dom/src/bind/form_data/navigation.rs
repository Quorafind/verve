//! 浏览器表单提交。只有同窗口的顶层导航能交给宿主，正文只存在于 POST 请求中。

use std::borrow::Cow;

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{get, text_of};

use crate::bind::{frames, window};
use crate::dom::NodeId;
use crate::state::{State, shared};
use crate::{FormPost, Request};

pub(crate) fn queue_navigation(
    cx: &mut Context,
    form: NodeId,
    submitter: Option<NodeId>,
) -> JsResult<()> {
    let page = shared(cx);
    let doc = frames::window_document(cx);
    let connected = |state: &State| {
        doc == state.dom.document
            && state.dom.is_connected(form)
            && state.dom.tag_is(form, "form")
            && state.dom.node_document(form) == doc
            && submitter.is_none_or(|button| {
                super::is_submit_button(&state.dom, button)
                    && state.dom.form_owner(button) == Some(form)
            })
    };
    if !connected(&page.borrow()) {
        return Ok(());
    }
    let source = window::navigation_source(cx, doc, false);
    // formdata 可以增删字段、移除表单或改变提交目标。所有 JS 回调结束后再检查目标。
    let entries = super::entry_list(cx, form, submitter)?;
    let encoded = encode(cx, entries)?;
    let mut state = page.borrow_mut();
    if connected(&state)
        && let Some(request) = submission(&state, form, submitter, encoded)
    {
        state.requests.push_from(request, source);
    }
    Ok(())
}

fn submission(
    state: &State,
    form: NodeId,
    submitter: Option<NodeId>,
    encoded: String,
) -> Option<Request> {
    let dom = &state.dom;
    let attr = |name: &str, override_name: &str| {
        submitter
            .and_then(|button| dom.get_attr(button, override_name))
            .or_else(|| dom.get_attr(form, name))
    };
    let target = attr("target", "formtarget").or_else(|| {
        dom.query(dom.document, "base[target]")
            .and_then(|base| dom.get_attr(base, "target"))
    });
    if target.as_deref().is_some_and(window::opens_elsewhere) {
        return None;
    }
    let action = attr("action", "formaction").unwrap_or_default();
    let mut url = if action.is_empty() {
        state.url.clone()
    } else {
        state.parse_url(&action).ok()?
    };
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let method = attr("method", "formmethod").unwrap_or_default();
    if method.eq_ignore_ascii_case("post") {
        let enctype = attr("enctype", "formenctype").unwrap_or_default();
        if !enctype.is_empty() && !enctype.eq_ignore_ascii_case("application/x-www-form-urlencoded")
        {
            return None;
        }
        Some(Request::PostForm {
            url: url.into(),
            body: FormPost(encoded),
        })
    } else if method.is_empty() || method.eq_ignore_ascii_case("get") {
        url.set_query(Some(&encoded));
        Some(Request::Navigate {
            url: url.into(),
            replace: false,
        })
    } else {
        None
    }
}

fn crlf(text: &str) -> Cow<'_, str> {
    if text.contains(['\r', '\n']) {
        Cow::Owned(text.replace("\r\n", "\n").replace(['\r', '\n'], "\r\n"))
    } else {
        Cow::Borrowed(text)
    }
}

fn encode(cx: &mut Context, entries: Vec<(JsValue, JsValue)>) -> JsResult<String> {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in entries {
        let name = text_of(&name, cx)?;
        // URL 编码表单只提交文件名，不能把文件内容拼入地址或正文。
        let value = if value.is_object() {
            get(&value, "name", cx)?
        } else {
            value
        };
        let value = text_of(&value, cx)?;
        serializer.append_pair(&crlf(&name), &crlf(&value));
    }
    Ok(serializer.finish())
}
