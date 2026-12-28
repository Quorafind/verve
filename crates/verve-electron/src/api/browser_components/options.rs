//! 只读取声明过的字段。先完整校验，再将拥有所有权的值传给窗口，不跨线程保留 JS 对象。

use std::collections::HashSet;

use boa_engine::object::builtins::JsArray;
use boa_engine::{Context, JsObject, JsResult, JsValue};
use verve::native::{arg, get, type_error};
use verve_browser_components::{Component, Config, Control};

use crate::api::define::Fields;
use crate::msg::{BrowserTab, BrowserTabs};

pub(super) fn is_record(value: &JsValue) -> bool {
    value
        .as_object()
        .is_some_and(|o| !o.is_array() && !o.is_callable())
}

pub(super) fn component(value: &JsValue) -> JsResult<Component> {
    value
        .as_string()
        .and_then(|v| Component::parse(&v.to_std_string_escaped()))
        .ok_or_else(|| type_error("Unknown browser component"))
}

pub(super) fn control(value: &JsValue) -> JsResult<Control> {
    value
        .as_string()
        .and_then(|v| Control::parse(&v.to_std_string_escaped()))
        .ok_or_else(|| type_error("Unknown browser control"))
}

fn components(
    fields: &Fields,
    name: &str,
    context: &mut Context,
) -> JsResult<Option<Vec<Component>>> {
    fields
        .object(name, context)?
        .map(|list| ids(list, name, Component::ALL.len(), component, context))
        .transpose()
}

fn ids<T: Eq>(
    list: JsObject,
    name: &str,
    limit: usize,
    parse: fn(&JsValue) -> JsResult<T>,
    context: &mut Context,
) -> JsResult<Vec<T>> {
    let list = JsArray::from_object(list)?;
    let count = list.length(context)?;
    if count > limit as u64 {
        return Err(type_error(format!("Too many ids in {name}")));
    }
    let mut items = Vec::new();
    for i in 0..count {
        let item = parse(&list.get(i, context)?)?;
        if items.contains(&item) {
            return Err(type_error(format!("Duplicate id in {name}")));
        }
        items.push(item);
    }
    Ok(items)
}

pub(super) fn config(value: &JsValue, context: &mut Context) -> JsResult<Option<Config>> {
    if let Some(on) = value.as_boolean() {
        return Ok(on.then(Config::default));
    }
    if !is_record(value) {
        return Err(type_error("Expected a browserComponents object or boolean"));
    }
    let obj = value.as_object();
    let fields = Fields::strict(obj.as_ref(), "browserComponents");
    let left = components(&fields, "left", context)?;
    let right = components(&fields, "right", context)?;
    let top = components(&fields, "top", context)?;
    let mut config = Config::default();
    if left.is_some() || right.is_some() || top.is_some() {
        // 一旦指定区域，只展示应用列出的组件。normalize 将缺项放回原位并标为隐藏。
        config.left = left.unwrap_or_default();
        config.right = right.unwrap_or_default();
        config.top = top.unwrap_or_default();
        config.hidden.clear();
        if config
            .left
            .iter()
            .any(|c| config.right.contains(c) || config.top.contains(c))
            || config.right.iter().any(|c| config.top.contains(c))
        {
            return Err(type_error("A browser component can only be in one dock"));
        }
    }
    if let Some(hidden) = components(&fields, "hidden", context)? {
        config.hidden = hidden;
    }
    // 按钮只改变父面板内部的内容，不改变面板的停靠、折叠和显隐状态。
    let hidden_controls = get(value, "hiddenControls", context)?;
    if !hidden_controls.is_undefined() {
        let list = hidden_controls
            .as_object()
            .ok_or_else(|| type_error("Expected hiddenControls to be an array"))?;
        config.hidden_controls = ids(list, "hiddenControls", Control::ALL.len(), control, context)?;
    }
    config.left_open = fields.bool("leftOpen", config.left_open, context)?;
    config.right_open = fields.bool("rightOpen", config.right_open, context)?;
    config.left_width = fields.f32("leftWidth", config.left_width, context)?;
    config.right_width = fields.f32("rightWidth", config.right_width, context)?;
    if !config.left_width.is_finite() || !config.right_width.is_finite() {
        return Err(type_error("Expected finite browser component widths"));
    }
    config.normalize();
    Ok(Some(config))
}

pub(super) fn tabs(args: &[JsValue], context: &mut Context) -> JsResult<BrowserTabs> {
    let list = arg(args, 0)
        .as_object()
        .ok_or_else(|| type_error("Expected a browser tab array"))?;
    let list = JsArray::from_object(list)?;
    let mut tabs = Vec::new();
    let mut ids = HashSet::new();
    // 逐项读取，避免稀疏数组按 length 预分配巨量内存。
    for i in 0..list.length(context)? {
        let value = list.get(i, context)?;
        if !is_record(&value) {
            return Err(type_error("Expected a browser tab object"));
        }
        let obj = value.as_object();
        let fields = Fields::strict(obj.as_ref(), "tab");
        let id = fields.string("id", context)?.unwrap_or_default();
        if id.trim().is_empty() || !ids.insert(id.clone()) {
            return Err(type_error("Expected unique non-empty browser tab ids"));
        }
        let url = fields.string("url", context)?.unwrap_or_default();
        let title = fields
            .string("title", context)?
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| {
                if url.is_empty() {
                    id.clone()
                } else {
                    url.clone()
                }
            });
        tabs.push(BrowserTab {
            id,
            title,
            url,
            pinned: fields.bool("pinned", false, context)?,
            favorite: fields.bool("favorite", false, context)?,
        });
    }
    let active = arg(args, 1);
    let active_id = if active.is_null_or_undefined() {
        tabs.first().map(|tab| tab.id.clone())
    } else {
        let id = active
            .as_string()
            .map(|s| s.to_std_string_escaped())
            .filter(|id| ids.contains(id))
            .ok_or_else(|| type_error("Expected activeId to identify a browser tab"))?;
        Some(id)
    };
    Ok(BrowserTabs { tabs, active_id })
}
