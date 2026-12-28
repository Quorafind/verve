//! 和起始页共用四个本地图标。其它站点使用稳定的域名标记，不增加联网或跟踪请求。

pub struct QuickLink {
    pub(crate) host: &'static str,
    pub(crate) name: &'static str,
    pub(crate) svg: &'static str,
}

impl QuickLink {
    pub const SIDE: u32 = 60;

    pub fn bgra(&self) -> Vec<u8> {
        verve_layout::rasterize_svg(self.svg.as_bytes(), Self::SIDE, Self::SIDE)
            .expect("valid bundled quick link icon")
    }
}

pub const QUICK_LINKS: [QuickLink; 4] = [
    QuickLink {
        host: "github.com",
        name: "GitHub",
        svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="44" height="44" viewBox="0 0 44 44" aria-hidden="true">
    <rect width="44" height="44" rx="13" fill="#34364c"/>
    <path d="M15 13v18m14-18v2c0 9-14 3-14 11" fill="none" stroke="#fff" stroke-width="2.4"/>
    <g fill="#34364c" stroke="#fff" stroke-width="2.4"><circle cx="15" cy="13" r="3"/><circle cx="15" cy="31" r="3"/><circle cx="29" cy="13" r="3"/></g>
</svg>"##,
    },
    QuickLink {
        host: "developer.mozilla.org",
        name: "MDN",
        svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="44" height="44" viewBox="0 0 44 44" aria-hidden="true">
    <rect width="44" height="44" rx="13" fill="#3978da"/>
    <path d="M16 15l-7 7 7 7m12-14 7 7-7 7m-3-18-6 22" stroke="#fff" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" fill="none"/>
</svg>"##,
    },
    QuickLink {
        host: "en.wikipedia.org",
        name: "Wikipedia",
        svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="44" height="44" viewBox="0 0 44 44" aria-hidden="true">
    <rect width="44" height="44" rx="13" fill="#178378"/>
    <path d="M22 15q-5-4-13-2v18q7-2 13 2 6-4 13-2V13q-8-2-13 2v18" stroke="#fff" stroke-width="2.2" stroke-linejoin="round" fill="none"/>
</svg>"##,
    },
    QuickLink {
        host: "news.ycombinator.com",
        name: "Hacker News",
        svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="44" height="44" viewBox="0 0 44 44" aria-hidden="true">
    <rect width="44" height="44" rx="13" fill="#df692e"/>
    <path d="M11 12h18v18a2 2 0 0 0 4 0V18h-4m2 14H13a2 2 0 0 1-2-2zM16 18h8m-8 5h8m-8 5h4" stroke="#fff" stroke-width="2.2" stroke-linejoin="round" stroke-linecap="round" fill="none"/>
</svg>"##,
    },
];

#[derive(Debug, PartialEq, Eq)]
pub enum SiteBadge {
    Artwork(usize),
    Letter(String, u32),
}

pub fn site_badge(url: &str, title: &str, dark: bool) -> SiteBadge {
    const COLORS: [u32; 8] = [
        0x5752bd, 0x286cb2, 0x15745e, 0xb45028, 0x9d417b, 0x3b5069, 0x975321, 0x187184,
    ];
    let parsed = url::Url::parse(url).ok();
    let host = parsed
        .as_ref()
        .and_then(url::Url::host_str)
        .map(|s| s.strip_prefix("www.").unwrap_or(s));
    if let Some(site) = host {
        let site = if site == "wikipedia.org" || site.ends_with(".wikipedia.org") {
            "en.wikipedia.org"
        } else {
            site
        };
        if let Some(index) = QUICK_LINKS.iter().position(|link| link.host == site) {
            return SiteBadge::Artwork(index);
        }
    }
    let name = host.unwrap_or(title);
    let initial = name
        .chars()
        .find(|c| c.is_alphanumeric())
        .unwrap_or('V')
        .to_uppercase()
        .next()
        .unwrap_or('V')
        .to_string();
    let key = name
        .bytes()
        .take(128)
        .fold(0usize, |n, b| n.wrapping_mul(31).wrapping_add(b as usize));
    let color = COLORS[key % COLORS.len()];
    SiteBadge::Letter(
        initial,
        if dark {
            super::super::theme::mix(color, 0xffffff, 9)
        } else {
            color
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_links_use_bundled_pixels_and_match_whole_hosts() {
        for (i, link) in QUICK_LINKS.iter().enumerate() {
            let badge = site_badge(&format!("https://{}/page", link.host), "", false);
            assert!(matches!(badge,SiteBadge::Artwork(index) if index==i));
            let pixels = link.bgra();
            assert_eq!(pixels.len(), (QuickLink::SIDE.pow(2) * 4) as usize);
            assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
        }
        assert!(matches!(
            site_badge("https://zh.wikipedia.org", "", true),
            SiteBadge::Artwork(_)
        ));
        for url in [
            "https://github.com.example.org",
            "https://fakewikipedia.org",
            "about:blank",
        ] {
            assert!(matches!(
                site_badge(url, "github.com", false),
                SiteBadge::Letter(..)
            ));
        }
    }
}
