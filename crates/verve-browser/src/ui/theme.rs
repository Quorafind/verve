use gpui::WindowAppearance;

pub use crate::shell::theme::BrowserTheme;

impl BrowserTheme {
    pub fn from_appearance(appearance: WindowAppearance) -> Self {
        Self::new(matches!(
            appearance,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ))
    }
}
