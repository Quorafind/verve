//! Declarative logical-pixel layout and hit testing for the Verve Setup window.

use std::path::PathBuf;

use crate::cli::Edition;
use crate::install::Stage;
use crate::payload::EmbeddedPayload;
use crate::windows_sys_ext::ExistingInstall;

pub const WINDOW_WIDTH: f32 = 460.0;
pub const HEIGHT_COMPACT: f32 = 508.0;
pub const HEIGHT_EXPANDED: f32 = 684.0;
pub const TITLEBAR_HEIGHT: f32 = 44.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlId {
    Minimize,
    Close,
    PrimaryAction,
    ToggleOptions,
    EditionGpui,
    EditionRune,
    BrowseDir,
    CheckDesktop,
    CheckDefaultBrowser,
    CheckLaunchAfter,
    CheckRemoveData,
    CancelInstall,
    SetDefaultBrowser,
    OpenFolder,
    RetryInstall,
    ChooseOfflineZip,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitRegion {
    pub id: ControlId,
    pub rect: Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Screen {
    Ready,
    Installing {
        stage: Stage,
        fraction: f32,
        detail: String,
    },
    Done {
        version: String,
        edition: Edition,
        exe_path: PathBuf,
        registered_default_browser: bool,
    },
    Failed {
        message: String,
    },
    UninstallConfirm,
    Uninstalling {
        fraction: f32,
        detail: String,
    },
    UninstallDone {
        needs_self_delete: bool,
    },
}

pub struct Model {
    pub screen: Screen,
    pub edition: Edition,
    pub install_dir: PathBuf,
    pub version_override: Option<String>,
    pub offline_zip: Option<PathBuf>,
    pub embedded: Option<EmbeddedPayload>,
    pub existing: Option<ExistingInstall>,
    pub api_base: String,
    pub desktop_shortcut: bool,
    pub register_default_browser: bool,
    pub launch_after: bool,
    pub remove_user_data: bool,
    pub skip_system_integration: bool,
    pub options_expanded: bool,
    pub hovered: Option<ControlId>,
    pub pressed: Option<ControlId>,
    /// Elapsed seconds since window opened (drives the 1.5s intro animation & entrance reveal).
    pub intro_elapsed: f32,
    /// Elapsed seconds in active work phase (drives the 1.2s loading loop).
    pub work_elapsed: f32,
    pub reduce_motion: bool,
}

impl Model {
    pub fn logical_height(&self) -> f32 {
        if matches!(self.screen, Screen::Ready) && self.options_expanded {
            HEIGHT_EXPANDED
        } else {
            HEIGHT_COMPACT
        }
    }

    pub fn is_offline(&self) -> bool {
        self.offline_zip.is_some() || self.embedded.is_some()
    }

    pub fn display_version(&self) -> Option<String> {
        if let Some(v) = &self.version_override {
            return Some(format!("v{v}"));
        }
        if let Some(emb) = &self.embedded {
            return Some(format!("v{}", emb.meta.version));
        }
        if let Screen::Done { version, .. } = &self.screen {
            return Some(format!("v{version}"));
        }
        None
    }

    pub fn needs_animation_timer(&self) -> bool {
        if self.reduce_motion {
            return false;
        }
        let in_intro = self.intro_elapsed < crate::anim::INTRO_DURATION_SECS;
        let in_work = matches!(
            self.screen,
            Screen::Installing { .. } | Screen::Uninstalling { .. }
        );
        in_intro || in_work
    }

    fn push_ready_regions(&self, out: &mut Vec<HitRegion>, pad: f32, content_w: f32) {
        let w = WINDOW_WIDTH;
        out.push(HitRegion {
            id: ControlId::PrimaryAction,
            rect: Rect::new(pad, 314.0, content_w, 46.0),
        });
        out.push(HitRegion {
            id: ControlId::ToggleOptions,
            rect: Rect::new((w - 172.0) * 0.5, 376.0, 172.0, 30.0),
        });
        if !self.options_expanded {
            return;
        }
        let card_y = 414.0;
        let inner_x = pad + 16.0;
        let inner_w = content_w - 32.0;
        if self.embedded.is_none() {
            let half = (inner_w - 8.0) * 0.5;
            out.push(HitRegion {
                id: ControlId::EditionGpui,
                rect: Rect::new(inner_x, card_y + 34.0, half, 32.0),
            });
            out.push(HitRegion {
                id: ControlId::EditionRune,
                rect: Rect::new(inner_x + half + 8.0, card_y + 34.0, half, 32.0),
            });
        }
        out.push(HitRegion {
            id: ControlId::BrowseDir,
            rect: Rect::new(inner_x + inner_w - 64.0, card_y + 92.0, 64.0, 30.0),
        });
        out.push(HitRegion {
            id: ControlId::CheckDesktop,
            rect: Rect::new(inner_x, card_y + 134.0, inner_w, 26.0),
        });
        out.push(HitRegion {
            id: ControlId::CheckDefaultBrowser,
            rect: Rect::new(inner_x, card_y + 164.0, inner_w, 26.0),
        });
        out.push(HitRegion {
            id: ControlId::CheckLaunchAfter,
            rect: Rect::new(inner_x, card_y + 194.0, inner_w, 26.0),
        });
    }

    /// Computes every interactive hit rectangle for the current screen state.
    pub fn hit_regions(&self) -> Vec<HitRegion> {
        let w = WINDOW_WIDTH;
        let mut out = Vec::with_capacity(12);
        out.push(HitRegion {
            id: ControlId::Close,
            rect: Rect::new(w - 42.0, 10.0, 30.0, 28.0),
        });
        out.push(HitRegion {
            id: ControlId::Minimize,
            rect: Rect::new(w - 76.0, 10.0, 30.0, 28.0),
        });

        let pad = 36.0;
        let content_w = w - pad * 2.0;

        match &self.screen {
            Screen::Ready => self.push_ready_regions(&mut out, pad, content_w),
            Screen::Installing { .. } => {
                out.push(HitRegion {
                    id: ControlId::CancelInstall,
                    rect: Rect::new((w - 128.0) * 0.5, 422.0, 128.0, 34.0),
                });
            }
            Screen::Done { .. } => {
                out.push(HitRegion {
                    id: ControlId::PrimaryAction,
                    rect: Rect::new(pad, 314.0, content_w, 46.0),
                });
                out.push(HitRegion {
                    id: ControlId::SetDefaultBrowser,
                    rect: Rect::new(pad, 372.0, content_w, 40.0),
                });
                out.push(HitRegion {
                    id: ControlId::OpenFolder,
                    rect: Rect::new((w - 160.0) * 0.5, 426.0, 160.0, 28.0),
                });
            }
            Screen::Failed { .. } => {
                out.push(HitRegion {
                    id: ControlId::RetryInstall,
                    rect: Rect::new(pad, 354.0, content_w, 44.0),
                });
                out.push(HitRegion {
                    id: ControlId::ChooseOfflineZip,
                    rect: Rect::new(pad, 408.0, content_w, 38.0),
                });
            }
            Screen::UninstallConfirm => {
                out.push(HitRegion {
                    id: ControlId::CheckRemoveData,
                    rect: Rect::new(pad + 16.0, 300.0, content_w - 32.0, 28.0),
                });
                out.push(HitRegion {
                    id: ControlId::PrimaryAction,
                    rect: Rect::new(pad, 352.0, content_w, 46.0),
                });
            }
            Screen::Uninstalling { .. } => {}
            Screen::UninstallDone { .. } => {
                out.push(HitRegion {
                    id: ControlId::PrimaryAction,
                    rect: Rect::new(pad, 342.0, content_w, 46.0),
                });
            }
        }
        out
    }

    pub fn hit_test(&self, x: f32, y: f32) -> Option<ControlId> {
        self.hit_regions()
            .into_iter()
            .find(|r| r.rect.contains(x, y))
            .map(|r| r.id)
    }
}
