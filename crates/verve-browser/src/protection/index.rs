//! 域名哈希表 + 压缩路径前缀树。查询只沿请求地址走，不遍历插件或规则集合。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use verve::browser_net::ResourceType;

use super::plugin::KINDS;
use super::{PageSite, Settings};

const ADS: u32 = 1 << 31;
const TRACKERS: u32 = 1 << 30;
pub(super) const MAX_PLUGINS: usize = 30;

// 内置规则仅限第三方，避免一刀切拦截常用网站、登录服务和通用静态资源域名。
const AD_HOSTS: &[&str] = &[
    "adform.net",
    "adnxs.com",
    "ads.linkedin.com",
    "ads.twitter.com",
    "ads.yahoo.com",
    "ads.youtube.com",
    "adsystem.amazon.com",
    "advertising.com",
    "amazon-adsystem.com",
    "bidr.io",
    "carbonads.net",
    "casalemedia.com",
    "criteo.com",
    "criteo.net",
    "cpro.baidu.com",
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "googletagservices.com",
    "gdt.qq.com",
    "moatads.com",
    "openx.net",
    "outbrain.com",
    "pubmatic.com",
    "rubiconproject.com",
    "taboola.com",
    "union.baidu.com",
    "yieldmo.com",
];

const TRACKER_HOSTS: &[&str] = &[
    "adobedtm.com",
    "analytics.google.com",
    "analytics.tiktok.com",
    "api.amplitude.com",
    "api.mixpanel.com",
    "api.segment.io",
    "bat.bing.com",
    "beacon.krxd.net",
    "cdn.segment.com",
    "clarity.ms",
    "clicky.com",
    "cnzz.com",
    "demdex.net",
    "events.reddit.com",
    "fullstory.com",
    "google-analytics.com",
    "hm.baidu.com",
    "hotjar.com",
    "hotjar.io",
    "log.optimizely.com",
    "mc.yandex.ru",
    "mouseflow.com",
    "omtrdc.net",
    "piwik.pro",
    "pixel.facebook.com",
    "pixel.quantserve.com",
    "plausible.io",
    "px.ads.linkedin.com",
    "sb.scorecardresearch.com",
    "stats.wp.com",
    "track.hubspot.com",
    "tracking.intl.miui.com",
    "umeng.com",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub(crate) enum BlockedBy {
    Ads,
    Trackers,
    Plugin,
}

#[derive(Debug, Default)]
pub(super) struct Index {
    domains: HashMap<Arc<str>, Node>,
    paused: HashSet<String>,
}

impl Index {
    pub(super) fn shared(settings: &Settings) -> Arc<Self> {
        // 默认策略由所有 Profile 共用，只共享不可变的索引，不共享统计和设置。
        static BASE: std::sync::OnceLock<Arc<Index>> = std::sync::OnceLock::new();
        if *settings == Settings::default() {
            return Arc::clone(BASE.get_or_init(|| Arc::new(Self::compile(settings))));
        }
        Arc::new(Self::compile(settings))
    }

    fn compile(settings: &Settings) -> Self {
        let mut index = Self {
            paused: settings.paused.iter().cloned().collect(),
            ..Default::default()
        };
        if settings.ads {
            index.builtin(AD_HOSTS, ADS);
        }
        if settings.trackers {
            index.builtin(TRACKER_HOSTS, TRACKERS);
        }
        for (i, plugin) in settings.plugins.iter().filter(|p| p.enabled).enumerate() {
            for rule in &*plugin.rules {
                let node = index
                    .domains
                    .entry(rule.domain.clone())
                    .or_default()
                    .at(rule.path_prefix.as_deref().unwrap_or_default());
                let mask = Mask::new(1 << i, rule.third_party, rule.allow);
                if rule.types == 0 {
                    node.mask.combine(mask);
                } else {
                    let typed = node
                        .extra
                        .get_or_insert_default()
                        .typed
                        .get_or_insert_default();
                    for (i, entry) in typed.iter_mut().enumerate() {
                        if rule.types & (1 << i) != 0 {
                            entry.combine(mask);
                        }
                    }
                }
            }
        }
        index
    }

    fn builtin(&mut self, hosts: &[&str], bit: u32) {
        for &host in hosts {
            self.domains
                .entry(host.into())
                .or_default()
                .mask
                .combine(Mask::new(bit, true, false));
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.domains.is_empty()
    }

    pub(super) fn lookup(
        &self,
        site: &PageSite,
        host: &str,
        path: &str,
        kind: ResourceType,
    ) -> Option<BlockedBy> {
        if !self.paused.is_empty() && self.paused.contains(&*site.host) {
            return None;
        }
        let mut result = Mask::default();
        // DNS 域名最长 253 个字节。异常长的输入也只访问可能命中的域名后缀。
        let mut suffix = if host.len() > 253 {
            host.get(host.len() - 254..)?.split_once('.')?.1
        } else {
            host
        };
        // 不按子串匹配：notexample.test 不应命中 example.test。
        while let Some((_, parent)) = suffix.split_once('.') {
            if let Some(root) = self.domains.get(suffix) {
                root.visit(path, kind, &mut result);
            }
            suffix = parent;
        }
        // 用户最常访问未被列出的普通资源，只有找到候选规则才需比较站点。
        if result.block == 0 {
            return None;
        }
        let blocked = result.decision(site.third_party(host));
        if blocked & ADS != 0 {
            Some(BlockedBy::Ads)
        } else if blocked & TRACKERS != 0 {
            Some(BlockedBy::Trackers)
        } else if blocked != 0 {
            Some(BlockedBy::Plugin)
        } else {
            None
        }
    }
}

/// 低 32 位存普通规则，高 32 位存第三方限定规则。每个插件各占一位，
/// 因此一个不可信列表里的例外无法取消内置防护或其它列表的拦截。
#[derive(Clone, Copy, Debug, Default)]
struct Mask {
    block: u64,
    allow: u64,
}

impl Mask {
    fn new(bit: u32, third_party: bool, allow: bool) -> Self {
        let flag = u64::from(bit) << if third_party { 32 } else { 0 };
        if allow {
            Self {
                block: 0,
                allow: flag,
            }
        } else {
            Self {
                block: flag,
                allow: 0,
            }
        }
    }

    fn combine(&mut self, other: Self) {
        self.block |= other.block;
        self.allow |= other.allow;
    }

    fn decision(self, third_party: bool) -> u32 {
        let bits = |value: u64| {
            if third_party {
                (value | value >> 32) as u32
            } else {
                value as u32
            }
        };
        bits(self.block) & !bits(self.allow)
    }
}

/// 常见的整域规则仅需两个掩码。只有使用类型或路径条件时才分配扩展。
#[derive(Debug, Default)]
struct Node {
    mask: Mask,
    extra: Option<Box<Extra>>,
}

#[derive(Debug, Default)]
struct Extra {
    typed: Option<Box<[Mask; KINDS.len()]>>,
    edges: Vec<(Box<str>, Node)>,
}

impl Node {
    fn at(&mut self, path: &str) -> &mut Self {
        let Some(&first) = path.as_bytes().first() else {
            return self;
        };
        let edges = &mut self.extra.get_or_insert_default().edges;
        let i = match edges.binary_search_by_key(&first, |(label, _)| label.as_bytes()[0]) {
            Ok(i) => i,
            Err(i) => {
                edges.insert(i, (path.into(), Node::default()));
                return &mut edges[i].1;
            }
        };
        // 前缀已在输入边界校验为 ASCII，任意字节边界都可安全切分。
        let (label, child) = &mut edges[i];
        let common = label
            .bytes()
            .zip(path.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        if common < label.len() {
            let tail = label[common..].into();
            *label = label[..common].into();
            let old = std::mem::take(child);
            child.extra.get_or_insert_default().edges.push((tail, old));
        }
        child.at(&path[common..])
    }

    fn visit(&self, mut path: &str, kind: ResourceType, result: &mut Mask) {
        let mut current = self;
        loop {
            result.combine(current.mask);
            let Some(extra) = &current.extra else { break };
            if let Some(typed) = &extra.typed
                && let Some(i) = KINDS.iter().position(|&k| k == kind)
            {
                result.combine(typed[i]);
            }
            let Some(&first) = path.as_bytes().first() else {
                break;
            };
            let Ok(i) = extra
                .edges
                .binary_search_by_key(&first, |(label, _)| label.as_bytes()[0])
            else {
                break;
            };
            let (label, node) = &extra.edges[i];
            let Some(tail) = path.strip_prefix(&**label) else {
                break;
            };
            path = tail;
            current = node;
        }
    }
}
