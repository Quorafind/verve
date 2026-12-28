//! 主进程独占的可选浏览器界面。单个窗口仍只拥有原来的 WebContents。

mod options;

use std::rc::Rc;

use boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, js_text};
use verve_browser_components::Config;

use super::define;
use super::window_methods::{act, record_of};
use super::windows::WindowRecord;
use super::{contents_history, navigation, shared};
use crate::msg::{BrowserAction, BrowserPage, WindowOp};

const DISABLED: &str = "Enable browserComponents on this window first";

pub(super) fn install(context: &mut Context, prototype: &JsObject) -> JsResult<()> {
    native::methods(
        context,
        prototype,
        &[
            ("getBrowserComponents", 0, get_components),
            ("setBrowserComponents", 1, set_components),
            ("setBrowserComponentVisible", 2, set_visible),
            ("setBrowserControlVisible", 2, set_control_visible),
            ("setBrowserCustomizing", 1, set_customizing),
            ("setBrowserTabs", 2, set_tabs),
        ],
    )
}

pub(super) fn initial_config(
    options: &JsObject,
    context: &mut Context,
) -> JsResult<Option<Config>> {
    // 仅主进程在本窗口上显式指定时启用。原型中的同名属性不应改变普通窗口。
    let key = js_string!("browserComponents");
    if !options.has_own_property(key.clone(), context)? {
        return Ok(None);
    }
    let value = options.get(key, context)?;
    if !value.is_boolean() && !options::is_record(&value) {
        return Ok(None);
    }
    options::config(&value, context)
}

fn enabled(record: &WindowRecord) -> JsResult<()> {
    if record.dead.get() {
        return Err(define::destroyed());
    }
    if record.state.borrow().browser_components.is_none() {
        return Err(define::error(DISABLED));
    }
    Ok(())
}

fn config_value(config: &Config, context: &mut Context) -> JsResult<JsValue> {
    let json = serde_json::to_value(config).map_err(|error| define::error(&error.to_string()))?;
    JsValue::from_json(&json, context)
}

fn get_components(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let record = record_of(this, context)?;
    match &record.state.borrow().browser_components {
        Some(config) => config_value(config, context),
        None => Ok(false.into()),
    }
}

fn set_components(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let record = record_of(this, context)?;
    let config = options::config(&arg(args, 0), context)?;
    // 访问 JS 选项的 getter 可能重入并销毁窗口。
    if record.dead.get() {
        return Err(define::destroyed());
    }
    let attaching = config.is_some() && record.state.borrow().browser_components.is_none();
    act(context, &record, WindowOp::SetBrowserComponents(config));
    if attaching {
        publish_page(context, &record);
    }
    Ok(JsValue::undefined())
}

fn set_visible(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    change_visibility(this, args, context, options::component, Config::set_visible)
}

fn set_control_visible(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    change_visibility(
        this,
        args,
        context,
        options::control,
        Config::set_control_visible,
    )
}

fn change_visibility<T>(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    parse: fn(&JsValue) -> JsResult<T>,
    apply: fn(&mut Config, T, bool),
) -> JsResult<JsValue> {
    let record = record_of(this, context)?;
    let item = parse(&arg(args, 0))?;
    let visible = arg(args, 1)
        .as_boolean()
        .ok_or_else(|| native::type_error("Expected a visibility boolean"))?;
    let Some(mut config) = record.state.borrow().browser_components.clone() else {
        return Err(define::error(DISABLED));
    };
    apply(&mut config, item, visible);
    // 整体替换会取消壳层的编辑草稿。比较完整布局，保留重新展开侧栏等实际变化。
    if record.state.borrow().browser_components.as_ref() == Some(&config) {
        return Ok(JsValue::undefined());
    }
    act(
        context,
        &record,
        WindowOp::SetBrowserComponents(Some(config)),
    );
    Ok(JsValue::undefined())
}

fn set_customizing(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let record = record_of(this, context)?;
    enabled(&record)?;
    let editing = arg(args, 0)
        .as_boolean()
        .ok_or_else(|| native::type_error("Expected a customizing boolean"))?;
    shared(context)
        .hub
        .to_window(record.id, WindowOp::SetBrowserCustomizing(editing));
    Ok(JsValue::undefined())
}

fn set_tabs(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let record = record_of(this, context)?;
    let tabs = options::tabs(args, context)?;
    enabled(&record)?;
    shared(context)
        .hub
        .to_window(record.id, WindowOp::SetBrowserTabs(tabs));
    Ok(JsValue::undefined())
}

/// 只在页面提交、标题、加载或可回退状态变化时同步，鼠标移动等事件不复制 URL。
pub(super) fn publish_page(context: &Context, record: &WindowRecord) {
    if record.dead.get() || record.state.borrow().browser_components.is_none() {
        return;
    }
    let page = &record.page_state;
    let history = page.history.borrow();
    let snapshot = BrowserPage {
        url: page.url.borrow().clone(),
        title: page.title.borrow().clone(),
        loading: page.loading.get(),
        can_go_back: history.index_at(-1).is_some(),
        can_go_forward: history.index_at(1).is_some(),
    };
    shared(context)
        .hub
        .to_window(record.id, WindowOp::SetBrowserPage(snapshot));
}

/// 新的 JS 配置已经同步写入，忽略尚在队列中的旧用户操作，避免重新启用已卸载的组件。
fn accepts_input(record: &WindowRecord) -> bool {
    let state = record.state.borrow();
    state.pending_layouts == 0 && state.browser_components.is_some()
}

pub(super) fn committed(context: &mut Context, record: &WindowRecord, mut config: Config) {
    if !accepts_input(record) {
        return;
    }
    config.normalize();
    let value = config_value(&config, context);
    record.state.borrow_mut().browser_components = Some(config);
    if let Some(value) = define::report(context, value) {
        define::emit_reporting(
            context,
            &record.object,
            "browser-components-changed",
            &[value],
        );
    }
}

pub(super) fn action(context: &mut Context, record: &Rc<WindowRecord>, action: BrowserAction) {
    if !accepts_input(record) {
        return;
    }
    // 地址内容、应用标签和工具均交还主进程。不能代替宿主把外部页面加载到有特权的窗口。
    let mut notify = |kind: &str, extra: Option<(&str, String)>| -> JsResult<()> {
        let mut fields = vec![("type", js_text(kind))];
        if let Some((key, value)) = extra {
            fields.push((key, js_text(&value)));
        }
        let details = define::record(context, &fields)?;
        define::emit_reporting(
            context,
            &record.object,
            "browser-component-action",
            &[details.into()],
        );
        Ok(())
    };
    let result = match action {
        BrowserAction::Back => contents_history::go_offset(record, -1, context).map(drop),
        BrowserAction::Forward => contents_history::go_offset(record, 1, context).map(drop),
        BrowserAction::Reload => navigation::reload(context, record),
        BrowserAction::Navigate(url) => notify("navigate", Some(("url", url))),
        BrowserAction::NewTab => notify("new-tab", None),
        BrowserAction::SelectTab(id) => notify("select-tab", Some(("id", id))),
        BrowserAction::CloseTab(id) => notify("close-tab", Some(("id", id))),
        BrowserAction::Command(command) => notify("command", Some(("command", command))),
    };
    define::report(context, result);
}
