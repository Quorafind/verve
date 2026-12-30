use super::{
    Context, JsObject, JsResult, JsValue, arg, classes, construct_request_with_proto, prototype_for,
};

/// 权限只传入当前构造过程，读取 init 时触发的其他构造或请求会独立判定。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestSender {
    Fetch,
    XmlHttpRequest,
    Host,
}

pub(super) fn construct_request(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let proto = classes(context)?.request_proto.to_js_object();
    let proto = prototype_for(this, "Request", proto, context)?;
    Ok(construct_request_with_proto(
        context,
        proto,
        &arg(args, 0),
        &arg(args, 1),
        RequestSender::Fetch,
    )?
    .into())
}

pub(crate) fn make_request_object(
    context: &mut Context,
    input: &JsValue,
    init: &JsValue,
    sender: RequestSender,
) -> JsResult<JsObject> {
    let proto = classes(context)?.request_proto.to_js_object();
    construct_request_with_proto(context, proto, input, init, sender)
}
