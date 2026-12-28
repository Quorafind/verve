use crate::workspace::SpaceColor;

#[derive(Clone, Copy)]
pub struct BrowserTheme {
    space_color: SpaceColor,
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

pub(super) fn mix(base: u32, color: u32, amount: u32) -> u32 {
    let channel = |shift: u32| {
        let a = (color >> shift) & 255;
        let b = (base >> shift) & 255;
        ((a * amount + b * (100 - amount)) / 100) << shift
    };
    channel(16) | channel(8) | channel(0)
}

impl BrowserTheme {
    pub fn brand(self) -> super::brand::BrandPalette {
        let palette = super::brand::BrandPalette::new(self.chrome, self.accent);
        if self.space_color == SpaceColor::Iris {
            palette.with_original_icon()
        } else {
            palette
        }
    }

    /// 空间色用于浏览器外框和品牌标识，页面与正文保持系统明暗模式下的对比度。
    pub fn tinted(mut self, color: SpaceColor, dark: bool) -> Self {
        let accent = color.accent(dark);
        let tint = |base, amount| mix(base, accent, amount);
        self.space_color = color;
        self.accent = accent;
        self.chrome = tint(
            if dark { 0x17181d } else { 0xffffff },
            if dark { 10 } else { 11 },
        );
        self.tab_inactive = self.chrome;
        self.tab_hover = tint(self.chrome, 9);
        self.border = tint(if dark { 0x31333a } else { 0xf4f4f6 }, 17);
        self.toolbar = tint(if dark { 0x1c1e23 } else { 0xffffff }, 3);
        self.address = tint(self.chrome, 6);
        if dark {
            self.tab_active = tint(self.chrome, 16);
            self.muted = 0xb0b4c0;
        } else {
            self.muted = 0x565e70;
        }
        self
    }

    pub fn new(dark: bool) -> Self {
        if dark {
            Self {
                space_color: SpaceColor::Iris,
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
                space_color: SpaceColor::Iris,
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
