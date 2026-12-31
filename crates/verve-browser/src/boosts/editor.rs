//! 编辑器绑定正在显示的文档。宿主保留输入控件、焦点和覆盖层，模型负责校验、
//! 草稿、确认和预览。页面线程在执行前还会复核源及文档状态。

use super::element::check_selector;
use super::{
    Boost, BoostStore, ElementStyle, Field, Palette, Picked, Property, Target, Typeface, origin,
    picked,
};
use crate::page_guest::TabSession;
use crate::shell::keys::KeyInput;

/// 已交给页面的改动。
pub struct Submission {
    /// 窗口据此等待改动后的画面。文档尚不可用时为 0。
    pub job: u64,
    pub result: async_channel::Receiver<Result<(), String>>,
}

/// 随标签回收。正常帧只比较代次，不重新生成 CSS、解析地址或运行用户脚本。
#[derive(Default)]
pub struct AppliedBoost {
    generation: u64,
    current: bool,
    styled: bool,
    ran: Option<String>,
}

impl AppliedBoost {
    fn update(
        &mut self,
        generation: u64,
        rule: Option<&Boost>,
    ) -> Option<(String, Option<String>)> {
        if self.generation != generation {
            *self = Self {
                generation,
                ..Default::default()
            };
        }
        self.current = true;
        let css = rule.map(Boost::stylesheet).unwrap_or_default();
        let script = rule
            .and_then(Boost::script)
            .filter(|s| Some(*s) != self.ran.as_deref());
        if let Some(script) = script {
            self.ran = Some(script.to_owned());
        }
        let clear = self.styled && css.is_empty();
        self.styled = !css.is_empty();
        (clear || self.styled || script.is_some()).then(|| (css, script.map(str::to_owned)))
    }

    /// 对每个标签保留一份状态。仅在标签可见时调用，返回值由宿主异步接收。
    pub fn apply(
        &mut self,
        session: &TabSession,
        profile: u64,
        store: &BoostStore,
    ) -> Option<Submission> {
        let generation = session.generation();
        if (self.current && self.generation == generation)
            || !session.committed
            || session.is_loading()
            || session.is_frozen()
        {
            return None;
        }
        let Some(site) = origin(session.url()) else {
            *self = Self {
                generation,
                current: true,
                ..Self::default()
            };
            return None;
        };
        let (css, script) = self.update(generation, store.rule(profile, &site))?;
        Some(session.submit_boost(site, css, script))
    }

    /// 重新读取已保存的规则，但保留本代文档已运行的脚本记录。
    pub fn invalidate(&mut self) {
        self.current = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Design,
    Custom(Field),
    /// 已隐藏和已调整的元素列表。
    Elements,
    Element(Part),
    Css,
    Javascript,
    Confirm,
    Picker(Pick),
}

/// 选中元素之后的用途。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Hide,
    Style,
}

/// 元素页一次编辑一项，文本框显示该项的取值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Selector,
    Property(Property),
}

impl Part {
    pub fn label(self) -> &'static str {
        match self {
            Self::Selector => "Selector",
            Self::Property(property) => property.label(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Section(Section),
    Toggle,
    Palette(Palette),
    Font(Typeface),
    Size(i8),
    Undo,
    /// 离开元素页，放弃文本框中未提交的内容。
    Back,
    /// 面包屑中的第几层。
    Target(usize),
    /// 是否连同类元素一起调整。
    Similar(bool),
    Value(u32),
    Step(i8),
    HideElement,
    EditStyle(usize),
    RemoveStyle(usize),
    Restore(usize),
    ClearField,
    Preview,
    RunScript,
    Reset,
    Save,
    Trust,
    Cancel,
}

/// 纯编辑结果。宿主仅在 Saved 时持久化工作区，随后使同账号同源的标签重新应用规则。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Refresh,
    ClearField,
    Preview,
    Section { preview: bool },
    Saved { reload: bool },
    Cancel,
}

/// 正在调整的元素。从列表进入时没有选取结果，只按选择器编辑。
#[derive(Default)]
pub struct Element {
    targets: Vec<Target>,
    at: usize,
    selector: String,
}

impl Element {
    pub fn targets(&self) -> &[Target] {
        &self.targets
    }
    pub fn at(&self) -> usize {
        self.at
    }
    pub fn selector(&self) -> &str {
        &self.selector
    }
    fn target(&self) -> Option<&Target> {
        self.targets.get(self.at)
    }
    /// 当前范围是否为全部同类元素，以及同类元素的数量。没有同类元素时返回空。
    pub fn similar(&self) -> Option<(bool, u32)> {
        let (css, count) = self.target()?.similar.as_ref()?;
        Some((*css == self.selector, *count))
    }
}

pub struct BoostEditor {
    tab: u64,
    generation: u64,
    profile: u64,
    site: String,
    draft: Boost,
    section: Section,
    element: Option<Element>,
    previewed: bool,
    #[cfg(feature = "renderer-process")]
    pending_pick: Option<async_channel::Receiver<Option<Picked>>>,
}

impl BoostEditor {
    fn site_of(session: &TabSession) -> Option<String> {
        (session.committed && !session.is_loading()).then(|| origin(session.url()))?
    }

    /// 右键菜单据此决定是否提供调整元素的入口。
    pub fn available(session: &TabSession) -> bool {
        Self::site_of(session).is_some()
    }

    /// 仅在网页已完成提交并且可编辑时创建。宿主另行判断全屏或其他面板的遮挡。
    pub fn open(session: &TabSession, profile: u64, store: &BoostStore) -> Option<Self> {
        let site = Self::site_of(session)?;
        Some(Self {
            tab: session.id(),
            generation: session.generation(),
            profile,
            draft: store.rule(profile, &site).cloned().unwrap_or_default(),
            site,
            section: Section::Design,
            element: None,
            previewed: false,
            #[cfg(feature = "renderer-process")]
            pending_pick: None,
        })
    }

    pub fn tab(&self) -> u64 {
        self.tab
    }
    pub fn profile(&self) -> u64 {
        self.profile
    }
    pub fn site(&self) -> &str {
        &self.site
    }
    pub fn draft(&self) -> &Boost {
        &self.draft
    }
    pub fn section(&self) -> Section {
        self.section
    }
    pub fn previewed(&self) -> bool {
        self.previewed
    }
    pub fn element(&self) -> Option<&Element> {
        self.element.as_ref()
    }
    pub fn picking(&self) -> bool {
        matches!(self.section, Section::Picker(_))
    }

    /// 当前分区的初始文本，以及是否为单行输入。没有文本框的分区返回空。
    pub fn text(&self) -> Option<(String, bool)> {
        Some(match self.section {
            Section::Custom(field) => (field.value(&self.draft), true),
            Section::Element(Part::Selector) => (self.element.as_ref()?.selector.clone(), true),
            Section::Element(Part::Property(property)) => (
                self.value(property)
                    .map_or_else(String::new, |value| property.format(value)),
                true,
            ),
            Section::Css => (self.draft.css.clone(), false),
            Section::Javascript => (self.draft.javascript.clone(), false),
            _ => return None,
        })
    }

    fn style(&self) -> Option<&ElementStyle> {
        let selector = &self.element.as_ref()?.selector;
        self.draft.styles.iter().find(|s| s.selector == *selector)
    }

    /// 为当前元素指定的取值。
    pub fn value(&self, property: Property) -> Option<u32> {
        self.style()?.values.get(&property).copied()
    }

    /// 选取时页面自己的取值。
    pub fn site_value(&self, property: Property) -> Option<u32> {
        self.element.as_ref()?.target()?.values[property as usize]
    }

    pub fn affects(&self, session: &TabSession, profile: u64) -> bool {
        self.profile == profile && origin(session.url()).as_deref() == Some(&self.site)
    }

    pub fn matches(&self, session: &TabSession, profile: u64) -> bool {
        self.tab == session.id()
            && self.generation == session.generation()
            && session.committed
            && self.affects(session, profile)
    }

    /// 预览只提交 CSS。关闭或取消时，若 previewed() 为真，宿主应令原标签重新应用规则。
    pub fn preview(
        &mut self,
        session: &TabSession,
        profile: u64,
        state: &mut AppliedBoost,
    ) -> Option<Submission> {
        if !self.matches(session, profile) {
            return None;
        }
        let css = self.draft.stylesheet();
        state.styled = !css.is_empty();
        self.previewed = true;
        Some(session.submit_boost(self.site.clone(), css, None))
    }

    /// 本地页面立即完成。进程模式一次只接受一个请求，返回 None 时由宿主轮询。
    pub fn pick(
        &mut self,
        session: &TabSession,
        profile: u64,
        snapshot: &verve_dom::Snapshot,
        node: verve_dom::NodeId,
        _point: [f32; 2],
    ) -> Option<bool> {
        if !self.picking() || !self.matches(session, profile) {
            return Some(false);
        }
        #[cfg(feature = "renderer-process")]
        {
            if self.pending_pick.is_some() {
                return None;
            }
            match session.request_boost_pick(&self.site, node, _point) {
                Ok(Some(rx)) => {
                    self.pending_pick = Some(rx);
                    return None;
                }
                Ok(None) => {}
                Err(()) => return Some(false),
            }
        }
        if origin(&snapshot.url).as_deref() != Some(&self.site) {
            return Some(false);
        }
        Some(self.record_pick(picked(&snapshot.dom, node, |id, name| {
            snapshot.style(id, name)
        })))
    }

    #[cfg(feature = "renderer-process")]
    pub fn poll_pick(&mut self, session: &TabSession, profile: u64) -> Option<bool> {
        let picked = match self.pending_pick.as_ref()?.try_recv() {
            Ok(picked) => picked,
            Err(async_channel::TryRecvError::Empty) => return None,
            Err(async_channel::TryRecvError::Closed) => None,
        };
        self.pending_pick = None;
        if !self.picking() || !self.matches(session, profile) {
            return None;
        }
        Some(self.record_pick(picked))
    }

    fn record_pick(&mut self, picked: Option<Picked>) -> bool {
        let targets = picked.map(Picked::targets).unwrap_or_default();
        let Some(target) = targets.first() else {
            return false;
        };
        if self.section == Section::Picker(Pick::Hide) {
            let selector = target.exact.clone();
            self.hide(selector);
            self.section = Section::Elements;
        } else {
            self.element = Some(Element {
                targets,
                ..Element::default()
            });
            self.aim(0);
            self.section = Section::Element(Part::Property(Property::Color));
        }
        true
    }

    fn hide(&mut self, selector: String) {
        if !self.draft.hidden.contains(&selector) {
            self.draft.hidden.push(selector);
        }
    }

    /// 切换面包屑。已经按同类元素调整过的目标继续使用原来的范围。
    fn aim(&mut self, at: usize) {
        let Some(element) = &mut self.element else {
            return;
        };
        let Some(target) = element.targets.get(at) else {
            return;
        };
        let styled = |css: &str| self.draft.styles.iter().any(|s| s.selector == css);
        let selector = match &target.similar {
            Some((css, _)) if styled(css) && !styled(&target.exact) => css,
            _ => &target.exact,
        };
        element.selector = selector.clone();
        element.at = at;
    }

    /// 更换选择器时带上已经设置的取值，目标已有规则则合并。
    fn rename(&mut self, selector: String) {
        let Some(element) = &mut self.element else {
            return;
        };
        let old = std::mem::replace(&mut element.selector, selector.clone());
        if old == selector {
            return;
        }
        let styles = &mut self.draft.styles;
        let Some(from) = styles.iter().position(|s| s.selector == old) else {
            return;
        };
        if styles.iter().any(|s| s.selector == selector) {
            let moved = styles.remove(from).values;
            if let Some(rule) = styles.iter_mut().find(|s| s.selector == selector) {
                rule.values.extend(moved);
            }
        } else {
            styles[from].selector = selector;
        }
    }

    fn set_value(&mut self, property: Property, value: Option<u32>) {
        let Some(element) = &self.element else {
            return;
        };
        let styles = &mut self.draft.styles;
        let found = styles.iter().position(|s| s.selector == element.selector);
        match (found, value) {
            (Some(at), Some(value)) => {
                styles[at].values.insert(property, property.clamp(value));
            }
            (Some(at), None) => {
                styles[at].values.remove(&property);
                if styles[at].values.is_empty() {
                    styles.remove(at);
                }
            }
            (None, Some(value)) => styles.push(ElementStyle {
                selector: element.selector.clone(),
                values: [(property, property.clamp(value))].into(),
            }),
            (None, None) => {}
        }
    }

    fn element_action(&mut self, action: Action, text: Option<&str>) {
        let property = match self.section {
            Section::Element(Part::Property(property)) => Some(property),
            _ => None,
        };
        match action {
            Action::Target(at) => self.aim(at),
            Action::Similar(on) => {
                let selector = self.element.as_ref().and_then(|element| {
                    let target = element.target()?;
                    let similar = target.similar.as_ref().filter(|_| on);
                    Some(similar.map_or(&target.exact, |(css, _)| css).clone())
                });
                if let Some(selector) = selector {
                    self.rename(selector);
                }
            }
            Action::Value(value) => {
                if let Some(property) = property {
                    self.set_value(property, Some(value));
                }
            }
            Action::Step(delta) => {
                if let Some(property) = property {
                    // 文本框里刚输入的数值优先于上次提交的取值。
                    let typed = text.and_then(|text| property.parse(text).ok().flatten());
                    let from = typed
                        .or_else(|| self.value(property))
                        .or_else(|| self.site_value(property));
                    if let Some(value) = property.step(from, delta) {
                        self.set_value(property, Some(value));
                    }
                }
            }
            Action::HideElement => {
                if let Some(element) = self.element.take() {
                    self.draft.styles.retain(|s| s.selector != element.selector);
                    self.hide(element.selector);
                    self.section = Section::Elements;
                }
            }
            Action::EditStyle(at) => {
                if let Some(rule) = self.draft.styles.get(at) {
                    self.element = Some(Element {
                        selector: rule.selector.clone(),
                        ..Element::default()
                    });
                    let property = rule.values.keys().next().copied();
                    self.section =
                        Section::Element(Part::Property(property.unwrap_or(Property::Color)));
                }
            }
            Action::RemoveStyle(at) if at < self.draft.styles.len() => {
                self.draft.styles.remove(at);
            }
            Action::Restore(at) if at < self.draft.hidden.len() => {
                self.draft.hidden.remove(at);
            }
            _ => {}
        }
    }

    /// Tab 键依次经过的分区。元素页只在有编辑对象时出现。
    fn neighbour(&self, backward: bool) -> Section {
        let mut order = vec![Section::Design];
        order.extend(Field::ALL.map(Section::Custom));
        order.push(Section::Elements);
        if self.element.is_some() {
            order.push(Section::Element(Part::Selector));
            order.extend(Property::ALL.map(|p| Section::Element(Part::Property(p))));
        }
        order.extend([Section::Css, Section::Javascript]);
        let at = order.iter().position(|s| *s == self.section).unwrap_or(0);
        let next = at + if backward { order.len() - 1 } else { 1 };
        order[next % order.len()]
    }

    /// 组词期间由平台接管。没有对应动作时交给当前文本控件，其他面板按键由宿主拦截。
    pub fn shortcut(&self, key: KeyInput<'_>) -> Option<Action> {
        Some(match key.key {
            "escape" if self.picking() => Action::Section(Section::Elements),
            "escape" if matches!(self.section, Section::Element(_)) => Action::Back,
            "escape" if self.section == Section::Confirm => Action::Section(Section::Javascript),
            "escape" => Action::Cancel,
            _ if matches!(self.section, Section::Confirm | Section::Picker(_)) => {
                return None;
            }
            "s" | "enter" if key.accel() => Action::Save,
            "enter" if matches!(self.section, Section::Custom(_)) => {
                Action::Section(Section::Design)
            }
            // 回车提交当前取值并留在原处，便于连续微调。
            "enter" if matches!(self.section, Section::Element(_)) => Action::Section(self.section),
            "up" | "down" if matches!(self.section, Section::Element(Part::Property(p)) if !p.is_color()) => {
                Action::Step(if key.key == "up" { 1 } else { -1 })
            }
            "tab" => Action::Section(self.neighbour(key.shift)),
            _ => return None,
        })
    }

    /// text 是宿主输入控件的当前值。切换分区或保存前先验证，错误时保持编辑状态。
    pub fn handle(
        &mut self,
        action: Action,
        text: Option<&str>,
        session: &TabSession,
        profile: u64,
        store: &mut BoostStore,
    ) -> Result<Effect, &'static str> {
        if !self.matches(session, profile) {
            return Ok(Effect::Cancel);
        }
        self.apply_action(action, text, store)
    }

    fn ignores_action(&self, action: Action) -> bool {
        // 必须由保存请求进入确认页。确认页只允许审核、明确批准或取消，防止旧控件改动草稿。
        matches!(action, Action::Section(Section::Confirm))
            || (self.section == Section::Confirm
                && !matches!(
                    action,
                    Action::Trust | Action::Cancel | Action::Section(Section::Javascript)
                ))
            || (matches!(action, Action::Trust) && self.section != Section::Confirm)
            || (matches!(action, Action::Section(Section::Element(_))) && self.element.is_none())
    }

    fn apply_pending_text(&mut self, text: &str) -> Result<(), &'static str> {
        match self.section {
            Section::Custom(field) => field.apply(&mut self.draft, text)?,
            Section::Element(Part::Selector) => {
                let selector = check_selector(text)?.to_owned();
                self.rename(selector);
            }
            Section::Element(Part::Property(property)) => {
                let value = property.parse(text)?;
                self.set_value(property, value);
            }
            Section::Css => self.draft.css = text.to_owned(),
            Section::Javascript => {
                self.draft.run_script &= !text.trim().is_empty();
                self.draft.javascript = text.to_owned();
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_action(
        &mut self,
        action: Action,
        text: Option<&str>,
        store: &mut BoostStore,
    ) -> Result<Effect, &'static str> {
        if self.ignores_action(action) {
            return Ok(Effect::Refresh);
        }
        if matches!(
            action,
            Action::Section(_) | Action::Save | Action::Target(_) | Action::Similar(_)
        ) && let Some(text) = text
        {
            self.apply_pending_text(text)?;
        }
        match action {
            Action::Section(section) => {
                #[cfg(feature = "renderer-process")]
                {
                    self.pending_pick = None;
                }
                let preview = matches!(self.section, Section::Custom(_) | Section::Element(_));
                self.section = section;
                return Ok(Effect::Section { preview });
            }
            Action::Save | Action::Trust => return Ok(self.save(store)),
            Action::Cancel => return Ok(Effect::Cancel),
            Action::RunScript => {
                self.draft.run_script = !self.draft.run_script;
                return Ok(Effect::Refresh);
            }
            Action::ClearField => match self.section {
                Section::Element(Part::Property(property)) => {
                    self.set_value(property, None);
                    return Ok(Effect::Section { preview: true });
                }
                _ => return Ok(Effect::ClearField),
            },
            Action::Back => {
                self.section = Section::Elements;
                return Ok(Effect::Section { preview: false });
            }
            Action::Target(_)
            | Action::Similar(_)
            | Action::Value(_)
            | Action::Step(_)
            | Action::HideElement
            | Action::EditStyle(_)
            | Action::RemoveStyle(_)
            | Action::Restore(_) => {
                self.element_action(action, text);
                return Ok(Effect::Section { preview: true });
            }
            Action::Toggle => self.draft.enabled = !self.draft.enabled,
            Action::Reset => {
                self.draft = Boost::default();
                self.element = None;
                self.section = Section::Design;
                return Ok(Effect::Section { preview: true });
            }
            Action::Preview => {
                if self.section == Section::Css
                    && let Some(text) = text
                {
                    self.draft.css = text.to_owned();
                }
            }
            Action::Palette(palette) => {
                self.draft.palette = palette;
                self.draft.custom_colors = [None; 3];
            }
            Action::Font(font) => {
                self.draft.font = font;
                self.draft.custom_font.clear();
            }
            Action::Size(delta) => self.adjust_size(delta),
            Action::Undo => {
                self.draft.hidden.pop();
            }
        }
        Ok(Effect::Preview)
    }

    fn adjust_size(&mut self, delta: i8) {
        self.draft.size = (delta != 0).then(|| {
            self.draft
                .size
                .unwrap_or(16)
                .saturating_add_signed(delta)
                .clamp(10, 40)
        });
    }

    fn save(&mut self, store: &mut BoostStore) -> Effect {
        let saved = store.rule(self.profile, &self.site);
        if self.draft.needs_approval(saved) && self.section != Section::Confirm {
            self.section = Section::Confirm;
            return Effect::Section { preview: false };
        }
        let reload = saved.and_then(Boost::script).is_some()
            && saved.and_then(Boost::script) != self.draft.script();
        store.set(self.profile, &self.site, std::mem::take(&mut self.draft));
        self.section = Section::Design;
        Effect::Saved { reload }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    impl BoostEditor {
        pub(in crate::boosts) fn select_for_test(&mut self, selector: &str) {
            self.element = Some(Element {
                selector: selector.to_owned(),
                ..Element::default()
            });
        }

        pub(in crate::boosts) fn toggle_for_test(&mut self) {
            self.draft.enabled = !self.draft.enabled;
        }
    }

    pub(in crate::boosts) fn editor(section: Section) -> BoostEditor {
        BoostEditor {
            tab: 7,
            generation: 1,
            profile: 3,
            site: "https://example.test".into(),
            section,
            draft: Boost::default(),
            element: None,
            previewed: false,
            #[cfg(feature = "renderer-process")]
            pending_pick: None,
        }
    }

    fn discarded_session() -> TabSession {
        use crate::{cookies::BrowserCookies, page_guest::TabInit};
        use std::sync::Arc;
        use verve_layout::HeadlessMeasurer;

        TabSession::new_discarded(TabInit {
            id: 7,
            url: "https://example.test/page".into(),
            viewport: (640., 480., 1.),
            dark: false,
            visible: false,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: BrowserCookies::new(),
            remote_fonts: false,
            wake: Arc::new(|| {}),
        })
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn renderer_pick_drops_cancelled_and_stale_replies() {
        let mut session = discarded_session();
        session.committed = true;
        let mut store = BoostStore::default();
        let mut edit = BoostEditor::open(&session, 3, &store).unwrap();
        let mut dom = verve_dom::Dom::new();
        let ad = dom.create_element("aside");
        dom.set_attr(ad, "id", "ad");
        dom.append(dom.body, ad);
        let path = || picked(&dom, ad, |_, _| None);
        let (tx, rx) = async_channel::bounded(1);
        edit.section = Section::Picker(Pick::Hide);
        edit.pending_pick = Some(rx);
        assert_eq!(edit.poll_pick(&session, 3), None);
        edit.apply_action(Action::Section(Section::Design), None, &mut store)
            .unwrap();
        assert!(tx.is_closed());
        edit.section = Section::Picker(Pick::Hide);
        let (tx, rx) = async_channel::bounded(1);
        edit.pending_pick = Some(rx);
        assert!(tx.try_send(path()).is_ok());
        assert_eq!(edit.poll_pick(&session, 4), None);
        assert!(edit.draft.hidden.is_empty());
        let (tx, rx) = async_channel::bounded(1);
        edit.pending_pick = Some(rx);
        assert!(tx.try_send(path()).is_ok());
        assert_eq!(edit.poll_pick(&session, 3), Some(true));
        assert_eq!(edit.section, Section::Elements);
        assert_eq!(edit.draft.hidden, ["#ad"]);
    }

    #[test]
    fn editing_is_bound_to_the_committed_document_and_profile() -> Result<(), &'static str> {
        let mut session = discarded_session();
        let mut store = BoostStore::default();
        assert!(BoostEditor::open(&session, 3, &store).is_none());
        // 模拟提交后的元数据，不启动页面线程或网络请求。
        session.committed = true;
        let mut edit = BoostEditor::open(&session, 3, &store).expect("committed page");
        edit.handle(
            Action::Palette(Palette::Paper),
            None,
            &session,
            3,
            &mut store,
        )?;
        assert_eq!(
            edit.handle(Action::Save, None, &session, 4, &mut store)?,
            Effect::Cancel
        );
        edit.generation += 1;
        assert_eq!(
            edit.handle(Action::Save, None, &session, 3, &mut store)?,
            Effect::Cancel
        );
        assert!(
            edit.preview(&session, 3, &mut AppliedBoost::default())
                .is_none()
        );
        assert_eq!(store, BoostStore::default());
        Ok(())
    }

    #[test]
    fn only_the_confirmed_script_can_be_saved() -> Result<(), &'static str> {
        let mut edit = editor(Section::Javascript);
        let mut store = BoostStore::default();
        edit.apply_action(Action::RunScript, None, &mut store)?;
        edit.apply_action(Action::Section(Section::Confirm), None, &mut store)?;
        edit.apply_action(Action::Trust, None, &mut store)?;
        assert_eq!(edit.section(), Section::Javascript);
        edit.apply_action(Action::Save, Some("first()"), &mut store)?;
        assert_eq!(edit.section(), Section::Confirm);
        assert_eq!(
            edit.shortcut(KeyInput {
                platform: true,
                key: "s",
                ..Default::default()
            }),
            None
        );
        edit.apply_action(Action::Save, Some("changed()"), &mut store)?;
        assert_eq!(store, BoostStore::default());
        assert_eq!(
            edit.apply_action(Action::Trust, Some("changed()"), &mut store)?,
            Effect::Saved { reload: false }
        );
        assert_eq!(
            store.rule(3, edit.site()).and_then(Boost::script),
            Some("first()")
        );
        assert!(store.rule(2, edit.site()).is_none());
        Ok(())
    }

    #[test]
    fn invalid_fields_do_not_advance_or_persist() -> Result<(), &'static str> {
        let field = Section::Custom(Field::Links);
        let mut edit = editor(field);
        let mut store = BoostStore::default();
        assert!(
            edit.apply_action(Action::Save, Some("invalid"), &mut store)
                .is_err()
        );
        assert_eq!(edit.section(), field);
        assert_eq!(store, BoostStore::default());
        let next = edit
            .shortcut(KeyInput {
                key: "tab",
                ..Default::default()
            })
            .expect("next field");
        assert_eq!(next, Action::Section(Section::Custom(Field::Font)));
        assert_eq!(
            edit.apply_action(next, Some("#abc"), &mut store)?,
            Effect::Section { preview: true }
        );
        assert_eq!(edit.draft().colors()[2], Some(0xaabbcc));
        assert_eq!(store, BoostStore::default());
        Ok(())
    }

    #[test]
    fn a_picked_element_is_styled_alone_or_with_its_peers() -> Result<(), &'static str> {
        let mut dom = verve_dom::Dom::new();
        let cards = ["card", "card"].map(|class| {
            let card = dom.create_element("article");
            dom.set_attr(card, "class", class);
            dom.append(dom.body, card);
            card
        });
        let style = |_, name: &str| (name == "font-size").then_some("18px");
        let color = Section::Element(Part::Property(Property::Color));
        let size = Section::Element(Part::Property(Property::Size));
        let mut edit = editor(Section::Picker(Pick::Style));
        let mut store = BoostStore::default();
        assert!(!edit.record_pick(None));
        assert!(edit.record_pick(picked(&dom, cards[1], style)));
        assert_eq!(edit.section(), color);
        assert_eq!(edit.element().unwrap().similar(), Some((false, 2)));
        assert_eq!(edit.text(), Some((String::new(), true)));

        // 文本不合法时不离开当前项，也不改动草稿。
        assert!(
            edit.apply_action(Action::Section(size), Some("red"), &mut store)
                .is_err()
        );
        assert_eq!((edit.section(), edit.draft().styles.len()), (color, 0));
        edit.apply_action(Action::Section(size), Some("#c00"), &mut store)?;
        assert_eq!(edit.value(Property::Color), Some(0xcc0000));

        // 加减从页面当前的字号开始，扩大范围时带上已有的取值。
        edit.apply_action(Action::Step(1), Some(""), &mut store)?;
        assert_eq!(edit.text(), Some(("19px".into(), true)));
        edit.apply_action(Action::Similar(true), Some("24"), &mut store)?;
        assert_eq!(edit.element().unwrap().similar(), Some((true, 2)));
        assert_eq!(edit.draft().styles.len(), 1);
        assert_eq!(
            edit.draft().stylesheet(),
            "article.card { color: #cc0000 !important; font-size: 24px !important; }\n"
        );

        // 再次选取同类中的另一个元素，沿用刚才的范围。
        edit.section = Section::Picker(Pick::Style);
        assert!(edit.record_pick(picked(&dom, cards[0], style)));
        assert_eq!(edit.element().unwrap().selector(), "article.card");
        edit.apply_action(
            Action::Section(Section::Element(Part::Selector)),
            None,
            &mut store,
        )?;
        assert!(
            edit.apply_action(Action::Section(size), Some("a{}body"), &mut store)
                .is_err()
        );
        edit.apply_action(Action::Section(size), Some("article"), &mut store)?;
        assert_eq!(edit.draft().styles[0].selector, "article");
        edit.apply_action(Action::ClearField, Some("24px"), &mut store)?;
        assert_eq!(edit.value(Property::Size), None);

        edit.apply_action(Action::HideElement, None, &mut store)?;
        assert_eq!(edit.section(), Section::Elements);
        assert!(edit.draft().styles.is_empty());
        assert_eq!(edit.draft().hidden, ["article"]);
        edit.apply_action(Action::Restore(0), None, &mut store)?;
        assert_eq!(edit.draft(), &Boost::default());
        // 没有编辑对象时，元素页不会打开，Tab 也会跳过它。
        edit.apply_action(Action::Section(size), None, &mut store)?;
        assert_eq!(edit.section(), Section::Elements);
        assert_eq!(edit.neighbour(false), Section::Css);
        assert_eq!(edit.neighbour(true), Section::Custom(Field::Font));
        Ok(())
    }

    #[test]
    fn css_changes_and_resuming_a_tab_do_not_rerun_its_script() {
        let mut state = AppliedBoost::default();
        let mut rule = Boost {
            javascript: "run()".into(),
            run_script: true,
            ..Default::default()
        };
        assert!(state.update(1, None).is_none());
        assert!(state.update(1, Some(&rule)).expect("script").1.is_some());
        assert!(state.update(1, Some(&rule)).is_none());
        rule.palette = Palette::Paper;
        let (css, script) = state.update(1, Some(&rule)).expect("css");
        assert!(!css.is_empty());
        assert!(script.is_none());
        assert_eq!(state.update(1, None), Some((String::new(), None)));
        assert!(state.update(2, Some(&rule)).expect("new page").1.is_some());
    }
}
