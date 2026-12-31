//! 窗口和网页跟随系统的深浅色，或使用设置里选定的外观。

use rune::{ColorScheme, Tx};
use verve_browser::appearance::Appearance;

use super::browser::Browser;

impl Browser {
    pub fn toggle_dark(&mut self) {
        self.workspace.appearance = Appearance::opposite(self.dark.get());
        self.persist_workspace();
    }

    /// 视图每次绘制前调用，返回后 `dark` 即为本帧的外观。
    pub fn follow_appearance(&self, system: bool) {
        if self.interactive {
            self.system_dark.set(system);
        }
        let dark = self.workspace.appearance.is_dark(self.system_dark.get());
        if self.dark.replace(dark) != dark {
            (self.wake)();
        }
    }

    /// 让网页和原生窗口使用当前的外观。
    pub fn sync_appearance(&mut self, tx: &mut Tx) -> bool {
        let choice = self.workspace.appearance;
        let mut changed = false;
        if self.native_appearance != choice {
            self.native_appearance = choice;
            tx.set_color_scheme(match choice {
                Appearance::System => ColorScheme::System,
                Appearance::Light => ColorScheme::Light,
                Appearance::Dark => ColorScheme::Dark,
            });
            changed = true;
        }
        let dark = choice.is_dark(self.system_dark.get());
        if self.pages_dark != dark {
            self.pages_dark = dark;
            self.dark.set(dark);
            for tab in &mut self.tabs {
                tab.session.set_dark(dark);
                tab.paint_needed = tab.hidden_since.is_none();
            }
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};
    use verve_browser::workspace::Tier;

    fn window(interactive: bool) -> Runtime<Browser> {
        let mut browser = Browser::new(None, false, None).expect("test browser");
        browser.interactive = interactive;
        browser.push_deferred("verve://settings".into(), Tier::Today);
        let size = browser.window_size;
        let mut rt = Runtime::new(
            browser,
            crate::rune_ui::view::window,
            size,
            Env::new(true, 1.),
        );
        rt.frame(0.);
        rt
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn switching_to_gpu_keeps_an_opaque_background_without_desktop_material() {
        let mut rt = window(true);
        for kind in [rune::RendererKind::Cpu, rune::RendererKind::Gpu] {
            rt.set_renderer_kind(kind);
            rt.frame(1. / 60.);
            assert_eq!(rt.state.gpu.get(), kind.is_gpu());
            assert!(rt.system_materials().is_empty());
            assert_eq!(rt.clear_color()[3], 1.);
        }
    }

    #[test]
    fn the_first_frame_follows_a_dark_system_until_the_user_chooses() {
        let mut rt = window(true);
        rt.update(|b, tx| {
            assert!(b.dark.get() && !b.pages_dark);
            assert!(b.sync_appearance(tx) && b.pages_dark);
            assert!(!b.sync_appearance(tx));
            b.toggle_dark();
            assert_eq!(b.workspace.appearance, Appearance::Light);
            assert!(b.sync_appearance(tx) && !b.pages_dark && !b.dark.get());
        });
        rt.frame(1. / 60.);
        rt.update(|b, _| {
            assert!(!b.dark.get(), "the system does not override the choice");
            b.workspace.appearance = Appearance::System;
        });
        rt.frame(2. / 60.);
        rt.update(|b, _| assert!(b.dark.get()));
    }

    #[test]
    fn captures_do_not_depend_on_the_system_they_run_on() {
        window(false).update(|b, _| {
            assert!(!b.dark.get());
            b.workspace.appearance = Appearance::Dark;
            b.follow_appearance(false);
            assert!(b.dark.get());
        });
    }
}
