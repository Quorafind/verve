//! 编辑器绑定正在显示的文档。宿主保留输入控件、焦点和覆盖层，模型负责校验、
//! 草稿、确认和预览。页面线程在执行前还会复核源及文档状态。

use super::{Boost, BoostStore, Field, Palette, Typeface, origin, selector};
use crate::page_guest::TabSession;
use crate::shell::keys::KeyInput;

pub type Submission = async_channel::Receiver<Result<(), String>>;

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
    Css,
    Javascript,
    Confirm,
    Picker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Section(Section),
    Toggle,
    Palette(Palette),
    Font(Typeface),
    Size(i8),
    Undo,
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

pub struct BoostEditor {
    tab: u64,
    generation: u64,
    profile: u64,
    site: String,
    draft: Boost,
    section: Section,
    previewed: bool,
    #[cfg(feature = "renderer-process")]
    pending_pick: Option<async_channel::Receiver<Option<super::PickPath>>>,
}

impl BoostEditor {
    /// 仅在网页已完成提交并且可编辑时创建。宿主另行判断全屏或其他面板的遮挡。
    pub fn open(session: &TabSession, profile: u64, store: &BoostStore) -> Option<Self> {
        if !session.committed || session.is_loading() {
            return None;
        }
        let site = origin(session.url())?;
        Some(Self {
            tab: session.id(),
            generation: session.generation(),
            profile,
            draft: store.rule(profile, &site).cloned().unwrap_or_default(),
            site,
            section: Section::Design,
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
        if self.section != Section::Picker || !self.matches(session, profile) {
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
        Some(self.record_pick(selector(&snapshot.dom, node)))
    }

    #[cfg(feature = "renderer-process")]
    pub fn poll_pick(&mut self, session: &TabSession, profile: u64) -> Option<bool> {
        let path = match self.pending_pick.as_ref()?.try_recv() {
            Ok(path) => path,
            Err(async_channel::TryRecvError::Empty) => return None,
            Err(async_channel::TryRecvError::Closed) => None,
        };
        self.pending_pick = None;
        if self.section != Section::Picker || !self.matches(session, profile) {
            return None;
        }
        Some(self.record_pick(path.and_then(|path| path.css())))
    }

    fn record_pick(&mut self, path: Option<String>) -> bool {
        let Some(path) = path else {
            return false;
        };
        if !self.draft.hidden.contains(&path) {
            self.draft.hidden.push(path);
        }
        self.section = Section::Design;
        true
    }

    /// 组词期间由平台接管。没有对应动作时交给当前文本控件，其他面板按键由宿主拦截。
    pub fn shortcut(&self, key: KeyInput<'_>) -> Option<Action> {
        Some(match key.key {
            "escape" if self.section == Section::Picker => Action::Section(Section::Design),
            "escape" if self.section == Section::Confirm => Action::Section(Section::Javascript),
            "escape" => Action::Cancel,
            _ if matches!(self.section, Section::Confirm | Section::Picker) => {
                return None;
            }
            "s" | "enter" if key.accel() => Action::Save,
            "enter" if matches!(self.section, Section::Custom(_)) => {
                Action::Section(Section::Design)
            }
            "tab" => Action::Section(match (self.section, key.shift) {
                (Section::Design, false) => Section::Custom(Field::Background),
                (Section::Css, true) => Section::Custom(Field::Font),
                (Section::Custom(field), backward) => match (field, backward) {
                    (Field::Background, true) => Section::Design,
                    (Field::Font, false) => Section::Css,
                    _ => Section::Custom(
                        Field::ALL
                            [(field as usize).saturating_add_signed(if backward { -1 } else { 1 })],
                    ),
                },
                (Section::Javascript, true) => Section::Css,
                (Section::Css, false) | (Section::Design, true) => Section::Javascript,
                _ => Section::Design,
            }),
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

    fn apply_action(
        &mut self,
        action: Action,
        text: Option<&str>,
        store: &mut BoostStore,
    ) -> Result<Effect, &'static str> {
        // 必须由保存请求进入确认页。确认页只允许审核、明确批准或取消，防止旧控件改动草稿。
        if matches!(action, Action::Section(Section::Confirm))
            || (self.section == Section::Confirm
                && !matches!(
                    action,
                    Action::Trust | Action::Cancel | Action::Section(Section::Javascript)
                ))
            || (matches!(action, Action::Trust) && self.section != Section::Confirm)
        {
            return Ok(Effect::Refresh);
        }
        if matches!(action, Action::Section(_) | Action::Save)
            && let Some(text) = text
        {
            match self.section {
                Section::Custom(field) => field.apply(&mut self.draft, text)?,
                Section::Css => self.draft.css = text.to_owned(),
                Section::Javascript => {
                    self.draft.run_script &= !text.trim().is_empty();
                    self.draft.javascript = text.to_owned();
                }
                _ => {}
            }
        }
        match action {
            Action::Section(section) => {
                #[cfg(feature = "renderer-process")]
                {
                    self.pending_pick = None;
                }
                let preview = matches!(self.section, Section::Custom(_));
                self.section = section;
                return Ok(Effect::Section { preview });
            }
            Action::Save | Action::Trust => return Ok(self.save(store)),
            Action::Cancel => return Ok(Effect::Cancel),
            Action::RunScript => {
                self.draft.run_script = !self.draft.run_script;
                return Ok(Effect::Refresh);
            }
            Action::ClearField => return Ok(Effect::ClearField),
            Action::Toggle => self.draft.enabled = !self.draft.enabled,
            Action::Reset => {
                self.draft = Boost::default();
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
mod tests {
    use super::*;

    fn editor(section: Section) -> BoostEditor {
        BoostEditor {
            tab: 7,
            generation: 1,
            profile: 3,
            site: "https://example.test".into(),
            section,
            draft: Boost::default(),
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
        use crate::boosts::PickPath;
        let mut session = discarded_session();
        session.committed = true;
        let mut store = BoostStore::default();
        let mut edit = BoostEditor::open(&session, 3, &store).unwrap();
        let path = || {
            Some(PickPath {
                anchor: Some("ad".into()),
                steps: vec![],
            })
        };
        let (tx, rx) = async_channel::bounded(1);
        edit.section = Section::Picker;
        edit.pending_pick = Some(rx);
        assert_eq!(edit.poll_pick(&session, 3), None);
        edit.apply_action(Action::Section(Section::Design), None, &mut store)
            .unwrap();
        assert!(tx.is_closed());
        edit.section = Section::Picker;
        let (tx, rx) = async_channel::bounded(1);
        edit.pending_pick = Some(rx);
        assert!(tx.try_send(path()).is_ok());
        assert_eq!(edit.poll_pick(&session, 4), None);
        assert!(edit.draft.hidden.is_empty());
        let (tx, rx) = async_channel::bounded(1);
        edit.pending_pick = Some(rx);
        assert!(tx.try_send(path()).is_ok());
        assert_eq!(edit.poll_pick(&session, 3), Some(true));
        assert_eq!(edit.section, Section::Design);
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
                control: true,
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
