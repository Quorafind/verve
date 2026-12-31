//! 站点外观与用户脚本只属于当前 Profile 和完整 HTTP 源。规则不经过网页脚本拼接。

mod editor;
mod element;
mod fields;
pub mod panel;
mod picker;
mod target;

pub use editor::{
    Action, AppliedBoost, BoostEditor, Effect, Element, Part, Pick, Section, Submission,
};
pub use element::{ElementStyle, Property};
pub use fields::Field;
pub use picker::pick_at;
pub(crate) use target::{Picked, picked};
pub use target::{Target, describe};

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use url::Url;
use verve_dom::{Dom, NodeId};

/// 原点由导航完成后的地址确定，不使用网页可修改的 document.baseURI。
pub(crate) fn origin(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    matches!(url.scheme(), "https" | "http").then(|| url.origin().ascii_serialization())
}

/// 随工作区保存，每个 Profile 下以规范化的源为键。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BoostStore(Arc<BTreeMap<u64, BTreeMap<String, Boost>>>);

impl BoostStore {
    /// 恢复工作区时剔除孤立规则，防止复用 ID 的新账号继承旧脚本授权。
    pub(crate) fn retain_profiles(&mut self, mut keep: impl FnMut(u64) -> bool) {
        Arc::make_mut(&mut self.0).retain(|&profile, _| keep(profile));
    }

    pub(crate) fn for_profile(&self, profile: u64) -> Self {
        match self.0.get(&profile) {
            Some(sites) => Self(Arc::new(BTreeMap::from([(profile, sites.clone())]))),
            None => Self::default(),
        }
    }

    pub(crate) fn rule(&self, profile: u64, site: &str) -> Option<&Boost> {
        self.0.get(&profile)?.get(site)
    }

    pub(crate) fn set(&mut self, profile: u64, site: &str, rule: Boost) {
        let profiles = Arc::make_mut(&mut self.0);
        if rule == Boost::default() {
            if let Some(sites) = profiles.get_mut(&profile) {
                sites.remove(site);
                if sites.is_empty() {
                    profiles.remove(&profile);
                }
            }
        } else {
            profiles
                .entry(profile)
                .or_default()
                .insert(site.to_owned(), rule);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Palette {
    #[default]
    Site,
    Paper,
    Mist,
    Moss,
    Plum,
    Ink,
}

impl Palette {
    pub const ALL: [Self; 6] = [
        Self::Site,
        Self::Paper,
        Self::Mist,
        Self::Moss,
        Self::Plum,
        Self::Ink,
    ];

    /// 背景、正文、链接颜色。
    pub fn colors(self) -> Option<(u32, u32, u32)> {
        Some(match self {
            Self::Site => return None,
            Self::Paper => (0xfff6e5, 0x423428, 0x934525),
            Self::Mist => (0xeaf2ff, 0x253551, 0x2051a7),
            Self::Moss => (0xe2efe5, 0x213c31, 0x155e48),
            Self::Plum => (0x30253e, 0xf7e9ff, 0xf5bafa),
            Self::Ink => (0x1b2028, 0xe2e9f4, 0x9dc4ff),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Typeface {
    #[default]
    Site,
    Sans,
    Serif,
    Mono,
}

impl Typeface {
    pub const ALL: [Self; 4] = [Self::Site, Self::Sans, Self::Serif, Self::Mono];

    fn family(self) -> Option<&'static str> {
        Some(match self {
            Self::Site => return None,
            Self::Sans => "system-ui, sans-serif",
            Self::Serif => "Georgia, serif",
            Self::Mono => "ui-monospace, monospace",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Boost {
    pub enabled: bool,
    pub palette: Palette,
    pub custom_colors: [Option<u32>; 3],
    pub font: Typeface,
    pub custom_font: String,
    pub size: Option<u8>,
    pub styles: Vec<ElementStyle>,
    pub hidden: Vec<String>,
    pub css: String,
    pub javascript: String,
    pub run_script: bool,
}

impl Default for Boost {
    fn default() -> Self {
        Self {
            enabled: true,
            palette: Palette::Site,
            custom_colors: [None; 3],
            font: Typeface::Site,
            custom_font: String::new(),
            size: None,
            styles: Vec::new(),
            hidden: Vec::new(),
            css: String::new(),
            javascript: String::new(),
            run_script: false,
        }
    }
}

impl Boost {
    /// 未单独指定的色值沿用当前预设；站点原配不强设任何颜色。
    pub fn colors(&self) -> [Option<u32>; 3] {
        let preset = self.palette.colors().map(|(bg, ink, link)| [bg, ink, link]);
        std::array::from_fn(|i| self.custom_colors[i].or_else(|| preset.map(|colors| colors[i])))
    }

    pub(crate) fn script(&self) -> Option<&str> {
        (self.enabled && self.run_script && !self.javascript.trim().is_empty())
            .then_some(&self.javascript)
    }

    /// 修改已获信任的代码、重新开启已关闭的脚本时必须再次确认。
    pub(crate) fn needs_approval(&self, saved: Option<&Self>) -> bool {
        self.script()
            .is_some_and(|js| saved.and_then(Self::script) != Some(js))
    }

    pub(crate) fn stylesheet(&self) -> String {
        if !self.enabled {
            return String::new();
        }
        let mut css = String::new();
        let [paper, ink, link] = self.colors();
        if let Some(paper) = paper {
            let _ = writeln!(
                css,
                "html, body, input, textarea, button, select {{ background-color: #{paper:06x} !important; }}\n\
                 main, section, aside, article, header, footer, nav, div, p, table, td, th, pre, code \
                 {{ background-color: transparent !important; }}"
            );
        }
        if let Some(ink) = ink {
            let _ = writeln!(css, "body, body * {{ color: #{ink:06x} !important; }}");
        }
        if let Some(link) = link {
            let _ = writeln!(css, "body a, body a * {{ color: #{link:06x} !important; }}");
        }
        if !self.custom_font.is_empty() {
            let family = self.custom_font.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(
                css,
                "body, body * {{ font-family: \"{family}\" !important; }}"
            );
        } else if let Some(family) = self.font.family() {
            let _ = writeln!(css, "body, body * {{ font-family: {family} !important; }}");
        }
        if let Some(size) = self.size {
            let _ = writeln!(
                css,
                "html, body, p, li, input, textarea, button, select, td, th \
                 {{ font-size: {size}px !important; }}"
            );
        }
        for style in &self.styles {
            style.write(&mut css);
        }
        for selector in &self.hidden {
            let _ = writeln!(css, "{selector} {{ display: none !important; }}");
        }
        css.push_str(&self.css);
        css
    }
}

/// 标签和 ID 均来自不受信任的页面。只接受无需转义的简单标识符。
fn simple_ident(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// 点击文本时选中其容器，拒绝顶层容器、子文档与不在主树的对象。
pub fn pick_element(dom: &Dom, mut node: NodeId) -> Option<NodeId> {
    while !dom.get(node)?.is_element() {
        node = dom.parent(node)?;
    }
    if node == dom.body {
        return None;
    }
    let mut ancestor = node;
    while ancestor != dom.body {
        ancestor = dom.parent(ancestor)?;
    }
    Some(node)
}

/// 进程边界仅传递结构，不接收可直接写入用户样式表的 CSS。
#[cfg_attr(feature = "renderer-process", derive(Serialize, Deserialize))]
pub(crate) struct PickPath {
    anchor: Option<String>,
    #[cfg_attr(
        feature = "renderer-process",
        serde(deserialize_with = "verve_dom::bounded_vec::<_, _, 64>")
    )]
    steps: Vec<(Option<String>, u32)>,
}

impl PickPath {
    fn css(&self) -> Option<String> {
        self.css_of(&self.steps)
    }

    /// 直接父元素的选择器。以 ID 定位的元素不记录父级，此时返回空。
    fn parent(&self) -> Option<String> {
        let (_, parents) = self.steps.split_last()?;
        if parents.is_empty() && self.anchor.is_none() {
            return Some("body".to_owned());
        }
        self.css_of(parents)
    }

    fn css_of(&self, steps: &[(Option<String>, u32)]) -> Option<String> {
        if steps.len() > 64 {
            return None;
        }
        let mut css = match &self.anchor {
            Some(id) if simple_ident(id) => format!("#{id}"),
            None if !steps.is_empty() => "body".to_owned(),
            _ => return None,
        };
        for (tag, nth) in steps {
            if *nth == 0 || *nth as usize > verve_dom::dom::DEFAULT_MAX_NODES {
                return None;
            }
            match tag {
                Some(name) if simple_ident(name) => write!(css, " > {name}:nth-of-type({nth})"),
                None => write!(css, " > :nth-child({nth})"),
                _ => return None,
            }
            .ok()?;
        }
        Some(css)
    }
}

#[cfg(test)]
fn selector(dom: &Dom, node: NodeId) -> Option<String> {
    pick_path(dom, node).map(|(_, css)| css)
}

/// 唯一 ID 和兄弟序号必须在原始文档中计算，宿主的投影会省略不可见兄弟。
pub(crate) fn pick_path(dom: &Dom, node: NodeId) -> Option<(PickPath, String)> {
    let target = pick_element(dom, node)?;
    let mut path = Vec::new();
    let mut anchor = None;
    let mut node = target;
    while node != dom.body {
        let item = dom.get(node)?;
        if let Some(id) = item.attr("id").filter(|id| simple_ident(id)) {
            let candidate = format!("#{id}");
            if dom.query_all(dom.document, &candidate) == [node] {
                anchor = Some(id.to_owned());
                break;
            }
        }
        if path.len() >= 64 {
            return None;
        }
        let tag = item.tag()?;
        let parent = item.parent()?;
        let by_type = simple_ident(tag);
        let nth = dom
            .children(parent)
            .iter()
            .take_while(|sibling| **sibling != node)
            .filter_map(|id| dom.get(*id)?.tag())
            .filter(|name| !by_type || *name == tag)
            .count()
            + 1;
        path.push((by_type.then(|| tag.to_owned()), u32::try_from(nth).ok()?));
        node = parent;
    }
    path.reverse();
    let path = PickPath {
        anchor,
        steps: path,
    };
    let selector = path.css()?;
    (dom.query_all(dom.document, &selector) == [target]).then_some((path, selector))
}

#[test]
fn retaining_profiles_drops_orphaned_script_permissions() {
    let mut store = BoostStore::default();
    let site = "https://boost.test";
    let rule = Boost {
        javascript: "window.count = 1".into(),
        run_script: true,
        ..Boost::default()
    };
    store.set(1, site, rule.clone());
    store.set(2, site, rule.clone());
    let saved = store.clone();
    assert!(Arc::ptr_eq(&store.0, &saved.0));
    store.retain_profiles(|id| id == 1);
    assert_eq!(store.rule(1, site), Some(&rule));
    assert_eq!(store.rule(2, site), None);
    assert_eq!(saved.rule(2, site), Some(&rule));
    let mut edited = saved.clone();
    edited.set(1, site, Boost::default());
    assert_eq!(edited.rule(1, site), None);
    assert_eq!(saved.rule(1, site), Some(&rule));
}

#[cfg(test)]
mod tests;
