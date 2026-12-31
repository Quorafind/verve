//! macOS 菜单栏。菜单项登记为快捷键绑定，系统据此显示按键。键盘输入仍由窗口原有的
//! 监听处理，只有点击菜单时才派发对应的按键。

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    Action, App, KeyBinding, Keystroke, Menu, MenuItem, OperatingSystem, OsAction, PromptLevel,
};

use crate::shell::app_menu::{Item, MENUS, Role};
use crate::shell::navigation::APP_NAME;

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = verve_browser, no_json)]
struct Press(&'static str);

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = verve_browser, no_json)]
struct System(&'static str);

/// 未被网页消费的组合键会由 AppKit 再次匹配到菜单项，这次触发与刚才的按键是同一次操作。
const SAME_PRESS: Duration = Duration::from_millis(120);

/// `Ctrl` 在共享描述中代表主修饰键，对应 macOS 的 Command。
fn native_keys(keys: &str) -> String {
    let mut parts: Vec<_> = keys.split('+').map(str::to_ascii_lowercase).collect();
    for part in &mut parts {
        if part == "ctrl" {
            "cmd".clone_into(part);
        }
    }
    parts.join("-")
}

fn keystroke(keys: &str) -> Option<Keystroke> {
    Keystroke::parse_with_os(&native_keys(keys), OperatingSystem::Mac).ok()
}

/// 标准编辑命令使用系统选择器，目录选择框等原生控件里的输入框才能响应。
fn os_action(keys: &str) -> Option<OsAction> {
    Some(match keys {
        "Ctrl+Z" => OsAction::Undo,
        "Ctrl+Shift+Z" => OsAction::Redo,
        "Ctrl+X" => OsAction::Cut,
        "Ctrl+C" => OsAction::Copy,
        "Ctrl+V" => OsAction::Paste,
        "Ctrl+A" => OsAction::SelectAll,
        _ => return None,
    })
}

fn item(item: &Item) -> MenuItem {
    match *item {
        Item::Press(title, keys) => match os_action(keys) {
            Some(native) => MenuItem::os_action(title, Press(keys), native),
            None => MenuItem::action(title, Press(keys)),
        },
        Item::Role(title, _, _) => MenuItem::action(title, System(title)),
        Item::Separator => MenuItem::separator(),
    }
}

fn perform(role: Role, cx: &mut App) {
    let active = cx.active_window();
    let with_window = |cx: &mut App, f: fn(&mut gpui::Window)| {
        if let Some(handle) = active {
            let _ = handle.update(cx, |_, window, _| f(window));
        }
    };
    match role {
        Role::About => {
            if let Some(handle) = active {
                let _ = handle.update(cx, |_, window, cx| {
                    // 提示框自行关闭，不等待选择结果。
                    drop(window.prompt(
                        PromptLevel::Info,
                        APP_NAME,
                        Some(concat!("Version ", env!("CARGO_PKG_VERSION"))),
                        &["OK"],
                        cx,
                    ));
                });
            }
        }
        Role::Hide => cx.hide(),
        Role::HideOthers => cx.hide_other_apps(),
        Role::ShowAll => cx.unhide_other_apps(),
        Role::Minimize => with_window(cx, |window| window.minimize_window()),
        Role::Zoom => with_window(cx, |window| window.zoom_window()),
        // 逐个移除窗口，正常析构会保存工作区并结束页面进程。
        Role::Quit => {
            for handle in cx.windows() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            cx.quit();
        }
    }
}

pub(super) fn install(cx: &mut App) {
    let typed: Rc<Cell<Option<Instant>>> = Rc::default();
    let seen = Rc::clone(&typed);
    cx.intercept_keystrokes(move |_, _, _| seen.set(Some(Instant::now())))
        .detach();
    cx.on_action(move |press: &Press, cx| {
        // 冒泡给窗口原有的按键监听。点击菜单没有后续按键事件，需要补发一次。
        cx.propagate();
        if typed.get().is_some_and(|at| at.elapsed() < SAME_PRESS) {
            return;
        }
        let Some(stroke) = keystroke(press.0) else {
            return;
        };
        cx.defer(move |cx| {
            if let Some(handle) = cx.active_window() {
                let _ = handle.update(cx, |_, window, cx| window.dispatch_keystroke(stroke, cx));
            }
        });
    });
    let items = || MENUS.iter().flat_map(|menu| menu.items);
    cx.on_action(|system: &System, cx| {
        let role = MENUS
            .iter()
            .flat_map(|menu| menu.items)
            .find_map(|item| match item {
                Item::Role(title, role, _) if *title == system.0 => Some(*role),
                _ => None,
            });
        if let Some(role) = role {
            // 关闭窗口不能发生在该窗口自己的事件派发中。
            cx.defer(move |cx| perform(role, cx));
        }
    });
    let bindings: Vec<_> = items()
        .filter_map(|item| match *item {
            Item::Press(_, keys) => {
                Some(KeyBinding::new(native_keys(keys).leak(), Press(keys), None))
            }
            Item::Role(title, _, keys) if !keys.is_empty() => Some(KeyBinding::new(
                native_keys(keys).leak(),
                System(title),
                None,
            )),
            _ => None,
        })
        .collect();
    cx.bind_keys(bindings);
    cx.set_menus(
        MENUS
            .iter()
            .map(|menu| Menu::new(menu.title).items(menu.items.iter().map(item))),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_menu_shortcut_parses_as_a_native_keystroke() {
        assert_eq!(native_keys("Ctrl+Shift+N"), "cmd-shift-n");
        for item in MENUS.iter().flat_map(|menu| menu.items) {
            let keys = match item {
                Item::Press(_, keys) | Item::Role(_, _, keys) => keys,
                Item::Separator => continue,
            };
            if !keys.is_empty() {
                let stroke = keystroke(keys).expect(keys);
                assert!(stroke.modifiers.platform, "{keys}");
            }
        }
    }
}
