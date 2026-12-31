//! 右键菜单覆盖网页区域。项目、分组与键盘选择由共享模型维护。

use rune::{Color, El, ScrollSpec, TextStyle, Tx, col, el, row, text};
use verve_browser::boosts::BoostEditor;
use verve_browser::page_guest::MenuEdit;
use verve_browser::shell::context_menu::{
    Action, ContextMenuParams, KeyOutcome, MenuCapabilities, MenuContext, PageMenu,
};
use verve_browser::shell::journal::CopyKind;
use verve_browser::shell::keys::KeyInput;
use verve_browser::shell::navigation::Navigation;
use verve_browser::shell::tabs::TabInfo;
use verve_browser::shell::theme::BrowserTheme;
use verve_browser::url_bar::is_allowed_navigation;

use super::browser::Browser;

const PAD: f32 = 6.;
const ROW: f32 = 28.;
const SEPARATOR: f32 = 9.;

impl Browser {
    pub fn open_menu(&mut self, params: Box<ContextMenuParams>) {
        if self.editing || self.basic_interaction_blocked() || self.switcher_open() {
            return;
        }
        let tab = self.current();
        let context = MenuContext {
            tab: tab.meta().id,
            generation: tab.session.generation(),
            fullscreen: self.fullscreen,
            can_back: tab.session.can_back(),
            can_forward: tab.session.can_forward(),
            loading: tab.session.is_loading(),
            boosts: BoostEditor::available(&tab.session),
            search: self.workspace.search_engine,
            #[cfg(feature = "renderer-process")]
            renderer_pid: verve_browser::shell::context_menu::show_renderer_pid()
                .then(|| tab.session.renderer_pid())
                .flatten(),
            little: self.is_little(),
            preview: self.model().peek_parent().is_some(),
        };
        // 小窗中的链接交给独立窗口，主窗可以在当前页面上预览。
        self.page_menu = Some(PageMenu::with_capabilities(
            params,
            context,
            MenuCapabilities {
                link_preview: true,
                developer_console: cfg!(feature = "devtools"),
            },
        ));
    }

    pub fn menu_key(&mut self, key: KeyInput<'_>, tx: &mut Tx) -> bool {
        let Some(menu) = &mut self.page_menu else {
            return false;
        };
        match menu.on_key(key) {
            KeyOutcome::Ignore => {}
            KeyOutcome::Dismiss => self.page_menu = None,
            KeyOutcome::Choose(index) => self.choose_menu_item(index, tx),
            KeyOutcome::Refresh => {
                if let Some(index) = menu.selected() {
                    tx.scroll_into_view(item_key(index));
                }
            }
        }
        true
    }

    fn choose_menu_item(&mut self, index: usize, tx: &mut Tx) {
        use Action::*;
        let Some(menu) = self.page_menu.take() else {
            return;
        };
        let tab = self.current();
        let id = tab.meta().id;
        let generation = tab.session.generation();
        if self.editing || !menu.belongs_to(id, generation) {
            return;
        }
        let Some((action, params)) = menu.choose(index) else {
            return;
        };
        let edit = match action {
            Back => return self.navigate(Navigation::Back),
            Forward => return self.navigate(Navigation::Forward),
            Reload => return self.navigate(Navigation::ReloadOrStop),
            #[cfg(feature = "renderer-process")]
            CopyRendererPid(pid) => return tx.copy(pid.to_string()),
            CopyPageScreenshot => return self.copy_page(CopyKind::Screenshot),
            CopyLink | CopyMedia => {
                if let Some(text) = action.address(&params) {
                    tx.copy(text);
                }
                return;
            }
            SaveLink | SaveMedia => {
                let source = action.opening(&params).source;
                let request = action
                    .address(&params)
                    .and_then(|url| tab.session.save(url, &source));
                if let Some(request) = request {
                    self.page_download(request);
                }
                return;
            }
            OpenLink | OpenMedia | Search(_) => {
                if let Some(url) = action.address(&params).filter(|u| is_allowed_navigation(u)) {
                    if self.is_little() {
                        self.open_little(url);
                    } else {
                        self.open_from(url, action.opening(&params));
                    }
                }
                return;
            }
            Paste => {
                // 关闭菜单的焦点变化先落定，再记录粘贴目标。
                self.sync_focus();
                return self.paste(tx, Some(params));
            }
            Undo => MenuEdit::Undo,
            Redo => MenuEdit::Redo,
            Delete => MenuEdit::Delete,
            Copy => MenuEdit::Copy,
            Cut => MenuEdit::Cut,
            SelectAll => MenuEdit::SelectAll,
            Peek => {
                if is_allowed_navigation(&params.link_url) {
                    let opening = action.opening(&params);
                    self.open_peek(params.link_url, opening);
                }
                return;
            }
            StyleElement => return self.style_element_at([params.x, params.y], tx),
            #[cfg(feature = "devtools")]
            Console => return self.open_console(),
        };
        tab.session.edit_from_menu(params, edit);
    }
}

fn item_key(index: usize) -> String {
    format!("page-menu-item-{index}")
}

/// 菜单在窗口层绘制。按窗口逻辑像素夹紧，超高时允许滚动。
fn fit(anchor: f32, extent: f32, viewport: f32) -> (f32, f32) {
    let margin = PAD.min((viewport - 1.).max(0.) / 2.);
    let size = extent.min((viewport - 2. * margin).max(1.));
    (
        anchor.clamp(margin, (viewport - size - margin).max(margin)),
        size,
    )
}

fn entries(menu: &PageMenu, t: BrowserTheme) -> (El, f32) {
    let mut content = col().w_full().padding(PAD);
    let mut height = 2. * PAD;
    for (index, item) in menu.items().iter().enumerate() {
        if item.separator {
            height += SEPARATOR;
            content = content.child(
                row()
                    .w_full()
                    .h(SEPARATOR)
                    .px(6.)
                    .center_y()
                    .child(el().w_full().h(1.).fill(Color::srgb(t.border))),
            );
        }
        height += ROW;
        let caption = item.caption();
        let mut entry = row()
            .key(item_key(index))
            .role("menuitem")
            .label(caption.clone())
            .w_full()
            .h(ROW)
            .px(10.)
            .center_y()
            .radius(5.)
            .disabled(!item.enabled)
            .child(
                text(caption)
                    .font(TextStyle::new(13., 450.))
                    .truncate()
                    .color(Color::srgb(if item.enabled { t.text } else { t.muted })),
            );
        if menu.selected() == Some(index) {
            entry = entry.fill(Color::srgb(t.tab_hover));
        }
        if item.enabled {
            entry = entry
                .on_hover(move |s: &mut Browser| {
                    if let Some(menu) = &mut s.page_menu {
                        menu.hover(index);
                    }
                })
                .on_background_press(move |s: &mut Browser, tx: &mut Tx| {
                    s.choose_menu_item(index, tx)
                })
                .preserve_focus_on_press(true);
        }
        content = content.child(entry);
    }
    (content, height)
}

pub(super) fn overlay(s: &Browser, t: BrowserTheme, size: (f32, f32)) -> Option<El> {
    let menu = s.page_menu.as_ref()?;
    let tab = s.current();
    if s.editing || !menu.belongs_to(tab.meta().id, tab.session.generation()) {
        return None;
    }
    let (content, height) = entries(menu, t);
    let [left, top] = tab.origin;
    let (x, width) = fit(left + menu.params().x, 236., size.0);
    let (y, height) = fit(top + menu.params().y, height, size.1);
    let panel = col()
        .key("page-context-menu")
        .role("menu")
        .absolute(x, y)
        .size(width, height)
        .radius(10.)
        .fill(if s.dark.get() {
            Color::srgb(t.toolbar)
        } else {
            Color::WHITE
        })
        .border(1., Color::srgb(t.border))
        .shadow(5., 18., Color::BLACK.alpha(0.18))
        .hit()
        .on_background_press(|_: &mut Browser| {})
        .preserve_focus_on_press(true)
        .scroll(ScrollSpec::default())
        .child(content);
    // 遮罩与菜单互为兄弟，菜单内的分隔线和禁用项不会触发外部点击。
    let backdrop = el()
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .hit()
        .on_background_press(|s: &mut Browser| s.page_menu = None)
        .on_secondary_press(|s: &mut Browser, _, _| s.page_menu = None)
        .on_middle_press(|s: &mut Browser| s.page_menu = None)
        .on_wheel(|_: &mut Browser, _, _| true)
        .preserve_focus_on_press(true);
    Some(
        el().key("context-overlay")
            .absolute(0., 0.)
            .w_full()
            .h_full()
            .child(backdrop)
            .child(panel),
    )
}

#[test]
fn menu_fits_page_coordinates_and_small_viewports() {
    assert_eq!(fit(40., 236., 900.), (40., 236.));
    assert_eq!(fit(895., 236., 900.), (658., 236.));
    assert_eq!(fit(-10., 340., 200.), (6., 188.));
    assert_eq!(fit(0., 236., 1.), (0., 1.));
}
