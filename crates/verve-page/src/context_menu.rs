//! 网页允许宿主显示菜单后，在页面线程读取一次上下文。两个宿主共用这份结果。

use verve::browser_net::RequestSource;
use verve_dom::{Document, NodeId, Pointer};

#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct ContextMenuParams {
    /// 视口内的 CSS 像素。宿主负责加上页面在窗口中的偏移。
    pub x: f32,
    pub y: f32,
    pub target: Option<NodeId>,
    pub keyboard: bool,
    pub link_url: String,
    pub link_text: String,
    /// 打开或保存链接时的发起方。
    pub link_source: RequestSource,
    pub src_url: String,
    /// 打开或保存图片、媒体时的发起方。
    pub src_source: RequestSource,
    pub media_type: String,
    pub is_editable: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub is_password: bool,
    pub form_control_type: String,
    pub selection_text: String,
    pub title_text: String,
    pub alt_text: String,
}

/// 优先使用实际收到 contextmenu 的节点。监听器可能已改变 href、选区或文档基址。
pub fn context_menu_params(
    document: &Document,
    pointer: &Pointer,
    target: Option<NodeId>,
) -> ContextMenuParams {
    let target = crate::live_node(document, target)
        .or_else(|| document.hit_test(pointer.x, pointer.y))
        .unwrap_or_else(|| document.body());
    let base = document.base_url_for(target);
    let resolve = |s: &str| base.join(s).map_or_else(|_| s.to_owned(), String::from);
    // 读取选区会先更新样式，必须在借出 DOM 之前完成。
    let selection_text = document.context_selection(target);
    let dom = document.dom();
    let mut params = ContextMenuParams {
        x: pointer.x,
        y: pointer.y,
        target: Some(target),
        keyboard: pointer.button == 0,
        media_type: "none".into(),
        form_control_type: "none".into(),
        selection_text,
        is_editable: dom.is_editable(target),
        ..Default::default()
    };
    let mut at = Some(target);
    while let Some(id) = at {
        let Some(node) = dom.get(id) else { break };
        if params.title_text.is_empty()
            && let Some(title) = node.attr("title")
        {
            params.title_text = title.to_owned();
        }
        match node.tag() {
            Some("a" | "area") if params.link_url.is_empty() => {
                if let Some(href) = node.attr("href") {
                    params.link_url = resolve(href);
                    params.link_text = dom.text_content(id);
                    params.link_source = document.request_source(id);
                }
            }
            Some(tag @ ("img" | "video" | "audio" | "canvas")) if params.media_type == "none" => {
                params.media_type = if tag == "img" { "image" } else { tag }.into();
                params.alt_text = node.attr("alt").unwrap_or_default().to_owned();
                params.src_url = document.current_src(id).unwrap_or_default();
                params.src_source = document.request_source(id);
            }
            Some(tag @ ("input" | "textarea")) => {
                params.is_editable = document.is_text_field(id);
                params.form_control_type = if tag == "textarea" {
                    "text-area".into()
                } else {
                    let kind = dom.input_type(id);
                    params.is_password = kind == "password";
                    format!("input-{kind}")
                };
            }
            _ => {}
        }
        at = dom.parent(id);
    }
    if params.is_editable {
        (params.can_undo, params.can_redo) = document.edit_history(target);
    }
    params
}
