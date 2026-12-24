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
                chrome: 0x001e_2027,
                toolbar: 0x0023_252d,
                page: 0x0017_191f,
                tab_active: 0x0032_343d,
                tab_inactive: 0x0026_282f,
                tab_hover: 0x0030_323b,
                address: 0x002d_3039,
                address_focus: 0x0034_3741,
                border: 0x003d_404a,
                text: 0x00f0_f1f5,
                muted: 0x0098_9ca8,
                accent: 0x00a7_9cff,
                positive: 0x0073_d7a0,
                negative: 0x00ff_6b72,
            }
        } else {
            Self {
                chrome: 0x00f3_f3f5,
                toolbar: 0x00f8_f8fa,
                page: 0x00ff_ffff,
                tab_active: 0x00ff_ffff,
                tab_inactive: 0x00e9_e9ed,
                tab_hover: 0x00e2_e2e8,
                address: 0x00ee_eff2,
                address_focus: 0x00ff_ffff,
                border: 0x00dc_dce2,
                text: 0x0023_252c,
                muted: 0x0076_7983,
                accent: 0x006d_5dfc,
                positive: 0x0016_9366,
                negative: 0x00d9_3548,
            }
        }
    }
}
