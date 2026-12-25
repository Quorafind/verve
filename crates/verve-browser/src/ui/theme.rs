use gpui::WindowAppearance;

#[derive(Clone, Copy)]
pub struct BrowserTheme {
    pub chrome: u32,
    pub toolbar: u32,
    pub page: u32,
    pub tab_active: u32,
    pub tab_inactive: u32,
    pub tab_hover: u32,
    pub address: u32,
    pub address_focus: u32,
    pub border: u32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub positive: u32,
    pub negative: u32,
}

impl BrowserTheme {
    pub fn from_appearance(appearance: WindowAppearance) -> Self {
        let dark = matches!(
            appearance,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        if dark {
            Self {
                chrome: 0x001a_1b22,
                toolbar: 0x0020_222b,
                page: 0x0014_151b,
                tab_active: 0x002d_303b,
                tab_inactive: 0x001a_1b22,
                tab_hover: 0x0024_2630,
                address: 0x0025_2731,
                address_focus: 0x0030_3340,
                border: 0x0036_3946,
                text: 0x00f0_f1f5,
                muted: 0x0092_96a4,
                accent: 0x00a7_9cff,
                positive: 0x0073_d7a0,
                negative: 0x00ff_6b72,
            }
        } else {
            Self {
                chrome: 0x00ee_eef4,
                toolbar: 0x00f6_f6fa,
                page: 0x00ff_ffff,
                tab_active: 0x00ff_ffff,
                tab_inactive: 0x00ee_eef4,
                tab_hover: 0x00e3_e3ec,
                address: 0x00e4_e5ee,
                address_focus: 0x00ff_ffff,
                border: 0x00dc_dce4,
                text: 0x0023_252c,
                muted: 0x0072_7682,
                accent: 0x006d_5dfc,
                positive: 0x0016_9366,
                negative: 0x00d9_3548,
            }
        }
    }
}
