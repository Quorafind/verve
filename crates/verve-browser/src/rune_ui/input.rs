//! Rune 事件到浏览器外壳和网页的边界。坐标均为页面元素内的逻辑像素。

use rune::{Drag, Ime, Key, KeyEvent, Mods, Phase, PointerButton, PointerEvent, Tx, WheelEvent};
use verve_browser::shell::keys::KeyInput;
use verve_dom::{Modifiers, NodeId, Pointer, keys};
use verve_page::{CompositionEvent, PageInput, PointerKind};

fn modifiers(m: Mods) -> Modifiers {
    Modifiers {
        ctrl: m.ctrl,
        meta: m.logo,
        shift: m.shift,
        alt: m.alt,
    }
}

/// DOM 的 button 编号和 buttons 位掩码对中键、右键的排列不同。
fn button(b: PointerButton) -> Option<(i16, u16)> {
    Some(match b {
        PointerButton::Primary => (0, 1),
        PointerButton::Middle => (1, 4),
        PointerButton::Secondary => (2, 2),
        PointerButton::Back => (3, 8),
        PointerButton::Forward => (4, 16),
        _ => return None,
    })
}

#[derive(Default)]
pub(super) struct Mouse {
    buttons: u16,
    hovering: bool,
}

impl Mouse {
    /// 视口失效时向文档释放所有按键，不对旧坐标重新命中。
    pub(super) fn cancel(&mut self, document: Option<NodeId>) -> Vec<PageInput> {
        let mut events = Vec::new();
        for b in [
            PointerButton::Primary,
            PointerButton::Middle,
            PointerButton::Secondary,
            PointerButton::Back,
            PointerButton::Forward,
        ] {
            let Some((number, mask)) = button(b) else {
                continue;
            };
            if self.phase(Phase::Up, mask).is_some() {
                events.push(PageInput::Pointer {
                    kind: PointerKind::Up,
                    pointer: Pointer {
                        x: -1.,
                        y: -1.,
                        button: number,
                        buttons: self.buttons,
                        ..Default::default()
                    },
                    target: document,
                });
            }
        }
        events.extend(self.leave());
        events
    }

    /// 同一个页面必须看到按下才能收到后续移动和释放。
    fn phase(&mut self, phase: Phase, mask: u16) -> Option<PointerKind> {
        match phase {
            Phase::Down => {
                self.buttons |= mask;
                Some(PointerKind::Down)
            }
            _ if self.buttons & mask == 0 => None,
            Phase::Move => Some(PointerKind::Move),
            Phase::Up => {
                self.buttons &= !mask;
                Some(PointerKind::Up)
            }
        }
    }

    /// 命中测试应将越界点指向文档节点。取消时也要释放按键，但不能点击原目标。
    pub(super) fn drag(
        &mut self,
        d: &Drag,
        tx: &Tx,
        hit: impl FnOnce(f32, f32) -> Option<NodeId>,
    ) -> Option<PageInput> {
        let (number, mask) = button(tx.button())?;
        let kind = self.phase(d.phase, mask)?;
        let (x, y) = if d.cancelled() {
            (-1., -1.)
        } else {
            (d.x, d.y)
        };
        self.hovering = x >= 0. && y >= 0. && x < d.w && y < d.h;
        let mut pointer = Pointer {
            x,
            y,
            buttons: self.buttons,
            modifiers: modifiers(tx.mods()),
            ..Default::default()
        };
        if kind != PointerKind::Move {
            pointer.button = number;
            pointer.count = d.clicks;
        }
        Some(PageInput::Pointer {
            kind,
            pointer,
            target: hit(x, y),
        })
    }

    pub(super) fn moved(
        &mut self,
        p: PointerEvent,
        tx: &Tx,
        hit: impl FnOnce(f32, f32) -> Option<NodeId>,
    ) -> Option<PageInput> {
        // 按下期间的移动只从捕获拖动的 on_drag 进入。
        if p.pressing || self.buttons != 0 {
            return None;
        }
        self.hovering = true;
        Some(PageInput::Pointer {
            kind: PointerKind::Move,
            pointer: Pointer {
                x: p.x,
                y: p.y,
                modifiers: modifiers(tx.mods()),
                ..Default::default()
            },
            target: hit(p.x, p.y),
        })
    }

    pub(super) fn leave(&mut self) -> Option<PageInput> {
        if self.buttons != 0 || !std::mem::take(&mut self.hovering) {
            return None;
        }
        Some(PageInput::Pointer {
            kind: PointerKind::Leave,
            pointer: Pointer::default(),
            target: None,
        })
    }

    pub(super) fn wheel(
        &mut self,
        e: WheelEvent,
        hit: impl FnOnce(f32, f32) -> Option<NodeId>,
    ) -> PageInput {
        self.hovering = true;
        PageInput::Wheel {
            pointer: Pointer {
                x: e.x,
                y: e.y,
                buttons: self.buttons,
                modifiers: modifiers(e.mods),
                ..Default::default()
            },
            // Rune 报告内容移动的方向，DOM 报告视口移动的方向。
            dx: -e.dx,
            dy: -e.dy,
            target: hit(e.x, e.y),
            smooth: e.notch.then(std::time::Instant::now),
        }
    }
}

/// 快捷键使用规范化的逻辑键名，实际写入编辑器的文本保留大小写和键盘布局。
pub(super) struct ShellKey<'a> {
    name: String,
    text: Option<&'a str>,
    mods: Mods,
    held: bool,
}

impl ShellKey<'_> {
    pub(super) fn as_input(&self) -> KeyInput<'_> {
        KeyInput {
            key: &self.name,
            text: self.text,
            control: self.mods.ctrl,
            platform: self.mods.logo,
            alt: self.mods.alt,
            shift: self.mods.shift,
            held: self.held,
        }
    }
}

fn typed<'a>(e: &'a KeyEvent, tx: &Tx) -> Option<&'a str> {
    match &e.key {
        Key::Text(s)
            if !e.is_command_chord_on(tx.key_platform())
                && !e.mods.logo
                && !s.chars().all(char::is_control) =>
        {
            Some(s)
        }
        _ => None,
    }
}

pub(super) fn shell_key<'a>(e: &'a KeyEvent, tx: &Tx) -> ShellKey<'a> {
    let logical = rune::dom_key(&e.key).unwrap_or_default();
    let name = match logical.as_ref() {
        " " => "space",
        "BrowserBack" => "back",
        "BrowserForward" => "forward",
        "ContextMenu" => "menu",
        s => s.strip_prefix("Arrow").unwrap_or(s),
    }
    .to_ascii_lowercase();
    let text = typed(e, tx);
    let mut mods = e.mods;
    // AltGr 或 macOS Option 生成的文字必须能通过编辑器的快捷键检查。
    if text.is_some() {
        mods.ctrl = false;
        mods.alt = false;
    }
    ShellKey {
        name,
        text,
        mods,
        held: tx.key_repeat(),
    }
}

/// Rune 的窗口级释放捕获不区分按下事件由哪个控件消费。
/// 只记录实际发往网页的按键，优先使用物理 code，避免松开 Shift 后无法配对。
#[derive(Default)]
pub(super) struct PressedKeys(std::collections::HashMap<String, (u64, u64, u64)>);

impl PressedKeys {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) fn send(
        &mut self,
        target: (u64, u64, u64),
        event: PageInput,
        send: impl FnOnce(PageInput) -> bool,
    ) -> bool {
        let PageInput::Key { down, key } = &event else {
            return send(event);
        };
        let id = if key.code.is_empty() {
            &key.key
        } else {
            &key.code
        };
        if !down {
            return self.0.remove(id) != Some(target) || send(event);
        }
        let id = id.clone();
        if !send(event) {
            self.0.remove(&id);
            return false;
        }
        self.0.insert(id, target);
        true
    }
}

pub(super) fn page_key(e: &KeyEvent, tx: &Tx, down: bool) -> Option<PageInput> {
    // 普通单字符已由页面的 keydown 默认行为写入。多字符和带修饰键的
    // 布局文本走一次文本通道，不再为它们合成额外的按键。
    if let Some(s) = typed(e, tx)
        && (e.mods.ctrl || e.mods.alt || s.chars().nth(1).is_some())
    {
        return down.then(|| text(s));
    }
    let mut key = rune::dom_key(&e.key)?.into_owned();
    if let Key::Command(c) = e.key
        && e.mods.shift
    {
        key = keys::shifted(c).to_string();
    }
    let code = match tx.physical_key().and_then(rune::dom_code) {
        Some(code) => code,
        None if key == " " => "Space",
        None if matches!(e.key, Key::Command(_) | Key::Text(_)) => {
            key.chars().next().map_or("", keys::code_of)
        }
        None => key.as_str(),
    }
    .to_owned();
    Some(PageInput::Key {
        down,
        key: verve_dom::Key {
            key,
            code,
            modifiers: modifiers(e.mods),
            repeat: down && tx.key_repeat(),
        },
    })
}

pub(super) fn text(s: &str) -> PageInput {
    PageInput::Text(s.to_owned())
}

pub(super) fn ime(event: &Ime) -> Option<CompositionEvent> {
    match event {
        Ime::Preedit(s, ..) if s.is_empty() => Some(CompositionEvent::Cancel),
        Ime::Preedit(s, cursor, _) => {
            // Rune 给出 UTF-8 字节位置。无效的光标不应丢掉整段预编辑文字。
            let offset = |i: usize| s.get(..i).map(|prefix| prefix.encode_utf16().count());
            let selection = cursor.and_then(|(a, b)| Some(offset(a.min(b))?..offset(a.max(b))?));
            Some(CompositionEvent::Update {
                text: s.clone(),
                selection,
            })
        }
        Ime::Commit(s) => Some(CompositionEvent::Commit(s.clone())),
        Ime::Disabled => Some(CompositionEvent::Cancel),
        Ime::Enabled | Ime::Select(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_viewport_releases_drag_once_outside_the_page() {
        let mut mouse = Mouse {
            buttons: 1,
            hovering: true,
        };
        let events = mouse.cancel(Some(8));
        assert!(
            matches!(&events[0], PageInput::Pointer { kind: PointerKind::Up,
            pointer, target: Some(8) } if pointer.buttons == 0 && pointer.x < 0.)
        );
        assert!(matches!(
            &events[1],
            PageInput::Pointer {
                kind: PointerKind::Leave,
                ..
            }
        ));
        assert!(mouse.cancel(Some(8)).is_empty());
    }

    #[test]
    fn key_release_only_reaches_the_document_that_received_the_press() {
        let mut keys = PressedKeys::default();
        let tab = |down| PageInput::Key {
            down,
            key: verve_dom::Key::named("Tab"),
        };
        let old = (1, 3, 0);
        assert!(keys.send(old, tab(false), |_| panic!("shell shortcut")));
        assert!(!keys.send(old, tab(true), |_| false));
        assert!(keys.send(old, tab(false), |_| panic!("failed press")));
        for other in [(2, 3, 0), (1, 4, 0), (1, 3, 1)] {
            assert!(keys.send(old, tab(true), |_| true));
            assert!(keys.send(other, tab(false), |_| panic!("stale target")));
        }
        assert!(keys.send(old, tab(true), |_| true));
        keys.clear();
        assert!(keys.send(old, tab(false), |_| panic!("lost focus")));
        let mut sent = 0;
        for down in [true, true, false, false] {
            keys.send(old, tab(down), |_| {
                sent += 1;
                true
            });
        }
        assert_eq!(sent, 3);
    }

    #[test]
    fn release_requires_matching_press_and_clears_only_its_bit() {
        let mut m = Mouse::default();
        let (number, middle) = button(PointerButton::Middle).unwrap();
        assert_eq!((number, middle), (1, 4));
        assert_eq!(button(PointerButton::Secondary), Some((2, 2)));
        assert_eq!(m.phase(Phase::Up, middle), None);
        assert_eq!(m.phase(Phase::Down, middle), Some(PointerKind::Down));
        assert_eq!(m.phase(Phase::Down, 1), Some(PointerKind::Down));
        assert_eq!(m.buttons, 5);
        assert_eq!(m.phase(Phase::Up, middle), Some(PointerKind::Up));
        assert_eq!(m.buttons, 1);
    }

    #[test]
    fn wheel_uses_local_hit_and_viewport_direction_then_leaves_once() {
        let mut m = Mouse::default();
        let e = WheelEvent::new(2., -4.).at(9., 6.).notch(true);
        let PageInput::Wheel {
            dx,
            dy,
            target,
            smooth,
            ..
        } = m.wheel(e, |x, y| ((x, y) == (9., 6.)).then_some(7))
        else {
            panic!()
        };
        assert_eq!((dx, dy, target), (-2., 4., Some(7)));
        assert!(smooth.is_some());
        assert!(matches!(
            m.leave(),
            Some(PageInput::Pointer {
                kind: PointerKind::Leave,
                ..
            })
        ));
        assert!(m.leave().is_none());
    }

    #[test]
    fn shortcuts_use_logical_names_and_repeat_only_on_keydown() {
        let tx = Tx {
            key_repeat: true,
            ..Tx::default()
        };
        let mut e = KeyEvent {
            key: Key::Left,
            mods: Mods::NONE,
        };
        assert_eq!(shell_key(&e, &tx).as_input().key, "left");
        e.key = Key::Command('l');
        e.mods.ctrl = true;
        e.mods.cmd = true;
        let shell = shell_key(&e, &tx);
        let k = shell.as_input();
        assert!(k.control && k.held && !k.platform && k.text.is_none());
        assert_eq!(k.key, "l");
        for down in [true, false] {
            let Some(PageInput::Key { key, .. }) = page_key(&e, &tx, down) else {
                panic!()
            };
            assert_eq!(key.code, "KeyL");
            assert_eq!(key.repeat, down);
        }
    }

    #[test]
    fn text_uses_exactly_one_input_path() {
        let tx = Tx::default();
        let mut e = KeyEvent {
            key: Key::Text("A".into()),
            mods: Mods::SHIFT,
        };
        assert_eq!(shell_key(&e, &tx).as_input().text, Some("A"));
        assert!(matches!(
            page_key(&e, &tx, true),
            Some(PageInput::Key { .. })
        ));
        e.key = Key::Text("´x".into());
        assert!(matches!(page_key(&e,&tx,true), Some(PageInput::Text(s)) if s == "´x"));
        assert!(page_key(&e, &tx, false).is_none());
    }

    #[test]
    fn preedit_selection_is_utf16_and_invalid_offsets_are_ignored() {
        for (cursor, selection) in [((3, 7), Some(1..3)), ((4, 7), None)] {
            let s = "文🦀".to_owned();
            let event = Ime::Preedit(s.clone(), Some(cursor), vec![]);
            assert_eq!(
                ime(&event),
                Some(CompositionEvent::Update { text: s, selection })
            );
        }
        assert_eq!(
            ime(&Ime::Preedit(String::new(), None, vec![])),
            Some(CompositionEvent::Cancel)
        );
        assert_eq!(
            ime(&Ime::Commit("字".into())),
            Some(CompositionEvent::Commit("字".into()))
        );
    }
}
