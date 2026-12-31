//! 页面右键菜单。根据页面派发结束后的上下文生成项目，鼠标和键盘共用选中状态。
//! 宿主负责在显示和执行时检查页面代次、焦点和其他弹层，再调用对应的页面操作。

pub use verve_page::ContextMenuParams;

use std::borrow::Cow;

use super::keys::KeyInput;
use crate::page_guest::Opening;
use crate::url_bar::{SearchEngine, is_allowed_navigation};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Back,
    Forward,
    Reload,
    CopyPageScreenshot,
    #[cfg(feature = "renderer-process")]
    CopyRendererPid(u32),
    OpenLink,
    Peek,
    SaveLink,
    CopyLink,
    OpenMedia,
    SaveMedia,
    CopyMedia,
    /// 用默认搜索引擎查找所选文字，或打开选中的网址。
    Search(SearchEngine),
    Undo,
    Redo,
    Delete,
    Copy,
    Cut,
    Paste,
    SelectAll,
    /// 在 Boosts 中调整菜单所指的元素。
    StyleElement,
    #[cfg(feature = "devtools")]
    Console,
}

impl Action {
    /// 本项打开、复制或存储的地址。其余操作没有地址。
    pub fn address(self, params: &ContextMenuParams) -> Option<String> {
        match self {
            Self::OpenLink | Self::Peek | Self::SaveLink | Self::CopyLink => {
                Some(params.link_url.clone())
            }
            Self::OpenMedia | Self::SaveMedia | Self::CopyMedia => Some(params.src_url.clone()),
            Self::Search(engine) => {
                let text = selected_words(&params.selection_text);
                Some(web_address(&text).unwrap_or_else(|| engine.search(&text)))
            }
            _ => None,
        }
    }

    /// 打开或存储 [`Self::address`] 时的发起方。搜索与在地址栏输入相同，不透露来自哪个网页。
    pub fn opening(self, params: &ContextMenuParams) -> Opening {
        match self {
            Self::OpenLink | Self::Peek | Self::SaveLink => params.link_source.clone().into(),
            Self::OpenMedia | Self::SaveMedia => params.src_source.clone().into(),
            _ => Opening::direct(true),
        }
    }
}

/// 交给搜索引擎的文字上限。更长的选区只取开头，避免生成服务器拒绝的地址。
const MAX_SEARCH: usize = 1000;

/// 把选区中的换行和连续空白合并成一个空格。
fn selected_words(selection: &str) -> String {
    let mut words = String::new();
    for word in selection.split_whitespace() {
        if !words.is_empty() {
            words.push(' ');
        }
        words.extend(word.chars().take(MAX_SEARCH));
        if words.chars().count() >= MAX_SEARCH {
            return words.chars().take(MAX_SEARCH).collect();
        }
    }
    words
}

/// 选中的文字写明了协议或以 `www.` 开头时才视为网址。`main.rs` 这类文字仍用来搜索。
fn web_address(text: &str) -> Option<String> {
    let prefixed = |prefix: &str| {
        text.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    let address = if prefixed("https://") || prefixed("http://") {
        text.to_owned()
    } else if prefixed("www.") {
        format!("https://{text}")
    } else {
        return None;
    };
    (!text.contains(' ') && url::Url::parse(&address).is_ok()).then_some(address)
}

/// 菜单宽度有限，长文字只显示开头。汉字等宽字符按两格计算。
fn excerpt(text: &str) -> String {
    const CELLS: usize = 18;
    let mut used = 0;
    let mut shown = String::new();
    for c in text.chars() {
        used += if c.is_ascii() { 1 } else { 2 };
        if used > CELLS {
            shown.truncate(shown.trim_end().len());
            shown.push('…');
            break;
        }
        shown.push(c);
    }
    shown
}

/// 可以交给下载列表的地址。
fn savable(url: &str) -> bool {
    ["http://", "https://", "data:", "blob:"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub action: Action,
    pub label: Cow<'static, str>,
    pub enabled: bool,
    /// 在本项之前绘制分组线。
    pub separator: bool,
}

impl Item {
    pub fn caption(&self) -> Cow<'static, str> {
        #[cfg(feature = "renderer-process")]
        if let Action::CopyRendererPid(pid) = self.action {
            return format!("{} {pid}", self.label).into();
        }
        self.label.clone()
    }
}

/// Release builds hide diagnostic renderer PIDs from the page context menu unless explicitly
/// opted in via `VERVE_SHOW_RENDERER_PID`.
#[cfg(feature = "renderer-process")]
pub fn show_renderer_pid() -> bool {
    cfg!(debug_assertions)
        || std::env::var_os("VERVE_SHOW_RENDERER_PID").is_some_and(|v| !v.is_empty() && v != "0")
}

/// 菜单弹出时的浏览器状态。页面本身提供的内容由 `ContextMenuParams` 携带。
#[derive(Clone, Copy, Debug, Default)]
pub struct MenuContext {
    pub tab: u64,
    pub generation: u64,
    pub little: bool,
    pub preview: bool,
    pub fullscreen: bool,
    pub can_back: bool,
    pub can_forward: bool,
    pub loading: bool,
    /// 当前网页可以使用 Boosts。
    pub boosts: bool,
    pub search: SearchEngine,
    #[cfg(feature = "renderer-process")]
    pub renderer_pid: Option<u32>,
}

/// 可选宿主能力与本次文档的状态分开。未实现的命令不会进入键盘导航序列。
#[derive(Clone, Copy, Debug, Default)]
pub struct MenuCapabilities {
    pub link_preview: bool,
    pub developer_console: bool,
}

/// 菜单打开期间宿主应拦截所有按键，包括没有菜单动作的按键。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOutcome {
    Ignore,
    Refresh,
    Dismiss,
    Choose(usize),
}

pub struct PageMenu {
    tab: u64,
    generation: u64,
    params: Box<ContextMenuParams>,
    items: Vec<Item>,
    selected: Option<usize>,
}

impl PageMenu {
    pub fn new(params: Box<ContextMenuParams>, context: MenuContext) -> Self {
        Self::with_capabilities(
            params,
            context,
            MenuCapabilities {
                link_preview: true,
                developer_console: true,
            },
        )
    }

    pub fn with_capabilities(
        params: Box<ContextMenuParams>,
        context: MenuContext,
        capabilities: MenuCapabilities,
    ) -> Self {
        use Action::*;
        let mut menu = Self {
            tab: context.tab,
            generation: context.generation,
            params,
            items: Vec::new(),
            selected: None,
        };
        let little = context.little;
        menu.link_actions(context, capabilities);
        menu.media_actions(little);
        let selected = !menu.params.selection_text.is_empty();
        if menu.params.is_editable {
            menu.group(&[
                (Undo, "Undo", menu.params.can_undo),
                (Redo, "Redo", menu.params.can_redo),
            ]);
            menu.group(&[
                (Cut, "Cut", selected),
                (Copy, "Copy", selected),
                (Paste, "Paste", true),
                (Delete, "Delete", selected),
                (SelectAll, "Select All", true),
            ]);
            menu.search_action(context.search);
        } else {
            if selected {
                menu.group(&[(Copy, "Copy", true), (SelectAll, "Select All", true)]);
                menu.search_action(context.search);
            }
            menu.group(&[
                (Back, "Back", context.can_back),
                (Forward, "Forward", context.can_forward),
                (
                    Reload,
                    if context.loading { "Stop" } else { "Reload" },
                    true,
                ),
                (CopyPageScreenshot, "Copy Page Screenshot", true),
            ]);
            if !selected {
                menu.group(&[(SelectAll, "Select All", true)]);
            }
        }
        if context.boosts && !little && !context.preview && !context.fullscreen {
            menu.group(&[(StyleElement, "Edit Element Style", true)]);
        }
        #[cfg(feature = "devtools")]
        if capabilities.developer_console && !little && !context.fullscreen {
            menu.group(&[(Console, "Developer Console", true)]);
        }
        #[cfg(feature = "renderer-process")]
        if let Some(pid) = context.renderer_pid {
            // 进程号只取自浏览器持有的子进程句柄，不接受网页提供的标识。
            menu.group(&[(CopyRendererPid(pid), "Copy Renderer PID", true)]);
        }
        if menu.params.keyboard {
            menu.step(true);
        }
        menu
    }

    pub fn belongs_to(&self, tab: u64, generation: u64) -> bool {
        self.tab == tab && self.generation == generation
    }

    pub fn params(&self) -> &ContextMenuParams {
        &self.params
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    /// 只有选中项发生变化时才需要刷新。
    pub fn hover(&mut self, index: usize) -> bool {
        if self.selected == Some(index) || self.items.get(index).is_none_or(|item| !item.enabled) {
            return false;
        }
        self.selected = Some(index);
        true
    }

    /// 宿主确认焦点和文档代次后才能调用。菜单只消费一次，保留原始编辑目标和链接。
    pub fn choose(self, index: usize) -> Option<(Action, Box<ContextMenuParams>)> {
        let item = self.items.get(index).filter(|item| item.enabled)?;
        Some((item.action, self.params))
    }

    pub fn on_key(&mut self, key: KeyInput<'_>) -> KeyOutcome {
        match key.key {
            "escape" | "menu" | "tab" => return KeyOutcome::Dismiss,
            "up" => self.step(false),
            "down" => self.step(true),
            "home" => self.selected = self.items.iter().position(|i| i.enabled),
            "end" => self.selected = self.items.iter().rposition(|i| i.enabled),
            "enter" | "space" => {
                return self.selected.map_or(KeyOutcome::Ignore, KeyOutcome::Choose);
            }
            _ => return KeyOutcome::Ignore,
        }
        KeyOutcome::Refresh
    }

    /// 只有当前组非空，才在它与上一组之间画一条线。
    fn link_actions(&mut self, context: MenuContext, capabilities: MenuCapabilities) {
        use Action::*;
        let little = context.little;
        if !self.params.link_url.is_empty() {
            let link = &self.params.link_url;
            let label = if little {
                "Open Link"
            } else {
                "Open Link in New Tab"
            };
            let open = (OpenLink, label, true);
            let mut items = Vec::with_capacity(4);
            if is_allowed_navigation(link) {
                items.push(open);
                if capabilities.link_preview
                    && !little
                    && !context.preview
                    && link.starts_with("http")
                {
                    items.push((Peek, "Preview Link", true));
                }
            }
            if savable(link) {
                items.push((SaveLink, "Download Linked File", true));
            }
            items.push((CopyLink, "Copy Link Address", true));
            self.group(&items);
        }
    }

    fn media_actions(&mut self, little: bool) {
        use Action::*;
        let source = &self.params.src_url;
        if source.is_empty() {
            return;
        }
        let (open, save, copy) = match self.params.media_type.as_str() {
            "image" => (
                "Open Image in New Tab",
                "Download Image",
                "Copy Image Address",
            ),
            "video" => (
                "Open Video in New Tab",
                "Download Video",
                "Copy Video Address",
            ),
            _ => (
                "Open Audio in New Tab",
                "Download Audio",
                "Copy Audio Address",
            ),
        };
        let mut items = Vec::with_capacity(3);
        if is_allowed_navigation(source) {
            items.push((OpenMedia, if little { "Open Media" } else { open }, true));
        }
        if savable(source) {
            items.push((SaveMedia, save, true));
        }
        items.push((CopyMedia, copy, true));
        self.group(&items);
    }

    /// 密码框的内容不能交给搜索引擎。
    fn search_action(&mut self, engine: SearchEngine) {
        let text = selected_words(&self.params.selection_text);
        if text.is_empty() || self.params.is_password {
            return;
        }
        let label = match web_address(&text) {
            Some(_) => format!("Go to {}", excerpt(&text)),
            None => format!("Search for “{}”", excerpt(&text)),
        };
        self.items.push(Item {
            action: Action::Search(engine),
            label: label.into(),
            enabled: true,
            separator: !self.items.is_empty(),
        });
    }

    fn group(&mut self, items: &[(Action, &'static str, bool)]) {
        for (index, &(action, label, enabled)) in items.iter().enumerate() {
            self.items.push(Item {
                action,
                label: label.into(),
                enabled,
                separator: !self.items.is_empty() && index == 0,
            });
        }
    }

    fn step(&mut self, forward: bool) {
        let n = self.items.len();
        if n == 0 {
            self.selected = None;
            return;
        }
        let start = self.selected.unwrap_or(if forward { n - 1 } else { 0 });
        self.selected = (1..=n)
            .map(|i| {
                if forward {
                    (start + i) % n
                } else {
                    (start + n - i) % n
                }
            })
            .find(|&i| self.items[i].enabled);
    }
}

#[cfg(test)]
mod tests {
    use super::Action::*;
    use super::*;

    #[cfg(feature = "renderer-process")]
    #[test]
    fn renderer_pid_belongs_to_the_current_document() {
        let menu = PageMenu::new(
            Box::default(),
            MenuContext {
                tab: 17,
                generation: 4,
                renderer_pid: Some(3956),
                ..Default::default()
            },
        );
        let last = menu.items().last().expect("renderer item");
        assert_eq!(last.caption(), "Copy Renderer PID 3956");
        assert_eq!(last.action, CopyRendererPid(3956));
        assert!(!menu.belongs_to(17, 5));
        let builtin = PageMenu::new(Box::default(), MenuContext::default());
        assert!(
            !builtin
                .items()
                .iter()
                .any(|item| matches!(item.action, CopyRendererPid(_)))
        );
    }

    fn key(name: &str) -> KeyInput<'_> {
        KeyInput {
            key: name,
            ..Default::default()
        }
    }

    #[test]
    fn element_styles_are_offered_only_where_a_boost_can_open() {
        let offers = |context| {
            let menu = PageMenu::new(Box::default(), context);
            menu.items().iter().any(|item| item.action == StyleElement)
        };
        let page = MenuContext {
            boosts: true,
            ..Default::default()
        };
        assert!(offers(page));
        assert!(!offers(MenuContext::default()));
        assert!(!offers(MenuContext {
            little: true,
            ..page
        }));
        assert!(!offers(MenuContext {
            preview: true,
            ..page
        }));
        assert!(!offers(MenuContext {
            fullscreen: true,
            ..page
        }));
    }

    #[test]
    fn hosts_can_omit_preview_and_console_without_changing_link_behavior() {
        let mut menu = PageMenu::with_capabilities(
            Box::new(ContextMenuParams {
                link_url: "https://example.org/".into(),
                keyboard: true,
                ..Default::default()
            }),
            MenuContext::default(),
            MenuCapabilities::default(),
        );
        assert_eq!(menu.items()[0].label, "Open Link in New Tab");
        assert_eq!(menu.items()[1].action, SaveLink);
        assert_eq!(menu.items()[2].action, CopyLink);
        assert_eq!(menu.selected(), Some(0));
        menu.on_key(key("up"));
        assert_eq!(
            menu.items()[menu.selected().expect("有可用项")].action,
            SelectAll
        );
    }

    #[test]
    fn empty_or_disabled_menu_never_selects_an_item() {
        for count in [0, 2] {
            let mut menu = PageMenu::new(Box::default(), MenuContext::default());
            menu.items.truncate(count);
            assert!(menu.items().iter().all(|item| !item.enabled));
            assert!(!menu.hover(0));
            for name in ["up", "down", "home", "end"] {
                menu.on_key(key(name));
                assert_eq!(menu.selected(), None);
            }
            assert_eq!(menu.on_key(key("enter")), KeyOutcome::Ignore);
            assert!(menu.choose(0).is_none());
        }
    }

    #[test]
    fn edit_menu_skips_disabled_commands_and_wraps_in_both_directions() {
        let params = Box::new(ContextMenuParams {
            keyboard: true,
            is_editable: true,
            can_redo: true,
            ..Default::default()
        });
        let mut menu = PageMenu::new(
            params,
            MenuContext {
                little: true,
                ..Default::default()
            },
        );
        assert_eq!(menu.selected(), Some(1));
        assert_eq!(menu.items()[1].action, Redo);
        assert!(!menu.hover(0));
        assert!(!menu.hover(usize::MAX));
        assert_eq!(menu.on_key(key("up")), KeyOutcome::Refresh);
        assert_eq!(menu.selected(), Some(6));
        menu.on_key(key("down"));
        assert_eq!(menu.selected(), Some(1));
        menu.on_key(key("down"));
        assert_eq!(menu.selected(), Some(4));
        assert_eq!(menu.items()[4].action, Paste);
        menu.on_key(key("end"));
        assert_eq!(menu.on_key(key("space")), KeyOutcome::Choose(6));
        menu.on_key(key("home"));
        assert_eq!(menu.on_key(key("enter")), KeyOutcome::Choose(1));
        assert!(menu.hover(4));
        assert!(!menu.hover(4));
        assert_eq!(menu.on_key(key("enter")), KeyOutcome::Choose(4));
        for name in ["tab", "menu", "escape"] {
            assert_eq!(menu.on_key(key(name)), KeyOutcome::Dismiss);
        }
        let (action, target) = menu.choose(4).expect("可粘贴");
        assert_eq!(action, Paste);
        assert!(target.is_editable && target.can_redo);
    }

    #[test]
    fn linked_media_and_selection_keep_group_boundaries_and_document_identity() {
        let params = Box::new(ContextMenuParams {
            link_url: "https://example.org/item".into(),
            media_type: "image".into(),
            src_url: "https://example.org/photo.png".into(),
            selection_text: "文字".into(),
            ..Default::default()
        });
        let menu = PageMenu::new(
            params,
            MenuContext {
                tab: 8,
                generation: 5,
                fullscreen: true,
                loading: true,
                can_back: true,
                ..Default::default()
            },
        );
        assert!(menu.belongs_to(8, 5));
        assert!(!menu.belongs_to(7, 5));
        assert!(!menu.belongs_to(8, 6));
        assert_eq!(menu.selected(), None);
        assert_eq!(
            menu.items()
                .iter()
                .map(|i| (i.action, i.separator))
                .collect::<Vec<_>>(),
            [
                (OpenLink, false),
                (Peek, false),
                (SaveLink, false),
                (CopyLink, false),
                (OpenMedia, true),
                (SaveMedia, false),
                (CopyMedia, false),
                (Copy, true),
                (SelectAll, false),
                (Search(SearchEngine::DuckDuckGo), true),
                (Back, true),
                (Forward, false),
                (Reload, false),
                (CopyPageScreenshot, false),
            ]
        );
        assert_eq!(menu.items()[9].label, "Search for “文字”");
        assert!(menu.items()[10].enabled && !menu.items()[11].enabled);
        assert_eq!(menu.items()[12].label, "Stop");
        assert_eq!(menu.items()[13].label, "Copy Page Screenshot");
        assert!(menu.choose(11).is_none());
    }

    fn searching(selection: &str, change: impl FnOnce(&mut ContextMenuParams)) -> Option<Item> {
        let mut params = ContextMenuParams {
            selection_text: selection.into(),
            ..Default::default()
        };
        change(&mut params);
        let context = MenuContext {
            search: SearchEngine::Bing,
            ..Default::default()
        };
        let menu = PageMenu::new(Box::new(params), context);
        let found = |item: &&Item| matches!(item.action, Search(_));
        menu.items().iter().find(found).cloned()
    }

    #[test]
    fn selected_words_are_searched_and_selected_addresses_are_opened() {
        let address = |selection: &str| {
            let item = searching(selection, |_| {}).expect("search item");
            let params = ContextMenuParams {
                selection_text: selection.into(),
                ..Default::default()
            };
            (item.label, item.action.address(&params).expect("address"))
        };
        assert_eq!(
            address("  two\n\t words "),
            (
                "Search for “two words”".into(),
                "https://www.bing.com/search?q=two+words".into()
            )
        );
        assert_eq!(
            address("https://example.org/a"),
            (
                "Go to https://example.or…".into(),
                "https://example.org/a".into()
            )
        );
        assert_eq!(address("www.example.org").1, "https://www.example.org");
        // 路径、文件名和带说明的网址都只是文字。
        for text in ["/etc/hosts", "main.rs", "see https://example.org"] {
            let (label, url) = address(text);
            assert!(label.starts_with("Search for"), "{label}");
            assert!(url.starts_with("https://www.bing.com/search?q="), "{url}");
        }
        let (label, url) = address(&"很长的一段文字 ".repeat(500));
        assert_eq!(label, "Search for “很长的一段文字 很…”");
        assert!(url.len() < 10_000, "{}", url.len());
    }

    #[test]
    fn passwords_and_blank_selections_are_never_searched() {
        assert!(searching(" \n ", |_| {}).is_none());
        let field = |password| {
            searching("secret", |params| {
                params.is_editable = true;
                params.is_password = password;
            })
        };
        assert!(field(false).is_some());
        assert!(field(true).is_none());
    }

    #[test]
    fn restricted_navigation_and_window_modes_limit_available_commands() {
        let params = ContextMenuParams {
            link_url: "file:///blocked".into(),
            src_url: "file:///blocked.png".into(),
            ..Default::default()
        };
        let menu = PageMenu::new(Box::new(params), MenuContext::default());
        assert!(
            !menu
                .items()
                .iter()
                .any(|i| matches!(i.action, OpenLink | OpenMedia | Peek | SaveLink | SaveMedia))
        );
        assert_eq!(menu.items()[0].action, CopyLink);
        assert_eq!(menu.items()[1].action, CopyMedia);
        for little in [true, false] {
            let params = Box::new(ContextMenuParams {
                link_url: "https://example.org/".into(),
                ..Default::default()
            });
            let menu = PageMenu::new(
                params,
                MenuContext {
                    little,
                    preview: !little,
                    ..Default::default()
                },
            );
            assert_eq!(menu.items()[0].action, OpenLink);
            assert!(!menu.items().iter().any(|i| i.action == Peek));
            #[cfg(feature = "devtools")]
            assert_eq!(menu.items().iter().any(|i| i.action == Console), !little);
        }
    }
}
