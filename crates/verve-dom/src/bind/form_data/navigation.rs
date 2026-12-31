//! 表单提交会执行页面的 formdata 回调。回调可能移除表单或将其移入其他文档。

use super::{Context, JsResult, JsValue, NodeId, entry_list, read_dom};

pub(crate) fn navigation_entries(
    context: &mut Context,
    form: NodeId,
    submitter: Option<NodeId>,
) -> JsResult<Option<Vec<(JsValue, JsValue)>>> {
    let document = read_dom(context, |dom| dom.node_document(form));
    let entries = entry_list(context, form, submitter)?;
    let connected = read_dom(context, |dom| {
        dom.is_connected(form) && dom.node_document(form) == document
    });
    Ok(connected.then_some(entries))
}
