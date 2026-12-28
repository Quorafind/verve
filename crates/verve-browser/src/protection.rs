//! 按 Profile 隔离的声明式请求过滤。网站只能触发查询，不能添加、启用或更改规则。
//! 编译和磁盘操作在设置变更时执行；请求只读取不可变索引和原子计数器。

mod index;
mod plugin;
mod store;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use url::Url;
use verve::browser_net::ResourceType;
use verve::origin::OriginValue;

pub(crate) use index::BlockedBy;
use index::Index;
pub use plugin::Plugin;

/// 设置与计数按 Profile 共享，不记录单个请求的地址或查询参数。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub ads: bool,
    pub trackers: bool,
    pub paused: BTreeSet<String>,
    pub plugins: Vec<Plugin>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ads: true,
            trackers: true,
            paused: BTreeSet::new(),
            plugins: Vec::new(),
        }
    }
}

impl Settings {
    /// 例外仅针对当前顶层网站的精确主机名，不会扩展到它的所有子域。
    pub fn site(raw: &str) -> Option<String> {
        let url = Url::parse(raw).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let host = url.host_str()?.trim_end_matches('.');
        (!host.is_empty()).then(|| host.to_owned())
    }
}

/// 页面提交时以最终网址创建一次。请求期间不进行 URL 解析或公共后缀计算。
#[derive(Clone, Default, Debug)]
pub struct PageSite {
    host: Arc<str>,
    domain: Arc<str>,
}

impl PageSite {
    pub fn from_url(url: &Url) -> Self {
        if !matches!(url.scheme(), "http" | "https") {
            return Self::default();
        }
        let host = url.host_str().unwrap_or_default().trim_end_matches('.');
        // 与浏览器站点缓存分区共用可注册域算法。移除末尾根域点，避免同站点误判。
        let origin = OriginValue::Tuple {
            scheme: url.scheme().into(),
            host: host.into(),
            port: url.port_or_known_default().unwrap_or_default(),
        };
        let site = origin.site().unwrap_or_default();
        Self {
            host: host.into(),
            domain: site.split_once("://").map_or(host, |(_, d)| d).into(),
        }
    }

    fn third_party(&self, host: &str) -> bool {
        self.domain.is_empty()
            || !host
                .strip_suffix(&*self.domain)
                .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('.'))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub ads: u64,
    pub trackers: u64,
    pub plugins: u64,
}

impl Counts {
    pub fn total(self) -> u64 {
        self.ads + self.trackers + self.plugins
    }
}

#[derive(Debug)]
struct Inner {
    index: ArcSwap<Index>,
    enabled: AtomicBool,
    ads: AtomicU64,
    trackers: AtomicU64,
    plugins: AtomicU64,
    #[cfg(feature = "renderer-process")]
    renderers: std::sync::Mutex<Subscribers>,
}

/// 默认规则两端内置。自定义规则在变更时只序列化一次，订阅者共享这份不可变缓冲。
#[cfg(feature = "renderer-process")]
pub(crate) type Rules = Option<Arc<serde_bytes::ByteBuf>>;
#[cfg(feature = "renderer-process")]
pub(crate) type RuleListener = dyn Fn(Rules) + Send + Sync;
#[cfg(feature = "renderer-process")]
#[derive(Debug, Default)]
struct Subscribers {
    current: Rules,
    listeners: Vec<std::sync::Weak<RuleListener>>,
}

#[cfg(feature = "renderer-process")]
impl Settings {
    fn renderer_rules(&self) -> Rules {
        if *self == Self::default() {
            return None;
        }
        // 只下发启用的声明规则。沿用扁平清单编码，不递归序列化编译后的路径树。
        let rules = Self {
            ads: self.ads,
            trackers: self.trackers,
            paused: self.paused.clone(),
            plugins: self
                .plugins
                .iter()
                .filter(|p| p.enabled)
                .enumerate()
                .map(|(i, p)| p.for_renderer(i))
                .collect(),
        };
        let bytes = serde_json::to_vec(&rules).expect("validated rule data");
        Some(Arc::new(serde_bytes::ByteBuf::from(bytes)))
    }
}

/// 克隆只共享同一 Profile 的策略和计数器。
#[derive(Clone, Debug)]
pub struct Protection(Arc<Inner>);

impl Default for Protection {
    fn default() -> Self {
        Self(Arc::new(Inner {
            index: ArcSwap::from(Index::shared(&Settings::default())),
            enabled: AtomicBool::new(true),
            ads: AtomicU64::new(0),
            trackers: AtomicU64::new(0),
            plugins: AtomicU64::new(0),
            #[cfg(feature = "renderer-process")]
            renderers: std::sync::Mutex::default(),
        }))
    }
}

impl Protection {
    /// 首次启用 Profile 时载入。读取时已经完成校验，缺少文件时也要安装默认策略。
    pub fn load_settings(&self, dir: &std::path::Path) -> std::io::Result<Settings> {
        let settings = Settings::load(dir)?;
        self.install_validated(&settings);
        Ok(settings)
    }

    /// 可从后台线程应用，校验失败时继续沿用旧策略。设置写入由 Profile 的所有者串行发起。
    pub fn apply(&self, settings: &Settings) -> Result<(), String> {
        settings.validate()?;
        self.install_validated(settings);
        Ok(())
    }

    fn install_validated(&self, settings: &Settings) {
        let index = Index::shared(settings);
        #[cfg(feature = "renderer-process")]
        let rules = settings.renderer_rules();
        #[cfg(feature = "renderer-process")]
        let mut subscribers = self.0.renderers.lock().unwrap_or_else(|e| e.into_inner());
        self.replace_index(index);
        #[cfg(feature = "renderer-process")]
        {
            subscribers.current = rules.clone();
            let mut active = Vec::new();
            subscribers.listeners.retain(|weak| {
                let Some(send) = weak.upgrade() else {
                    return false;
                };
                active.push(send);
                true
            });
            // 入队会编码消息。释放订阅锁后再通知，避免大规则表阻塞新标签握手。
            drop(subscribers);
            for send in active {
                send(rules.clone());
            }
        }
    }

    fn replace_index(&self, index: Arc<Index>) {
        let enabled = !index.is_empty();
        self.0.index.store(index);
        self.0.enabled.store(enabled, Ordering::Release);
    }

    /// 在同一把锁下订阅并读取握手时的初始配置。回调只向 IPC 写线程投递后续变更。
    #[cfg(feature = "renderer-process")]
    pub(crate) fn subscribe(&self, send: &Arc<RuleListener>) -> Rules {
        let mut subscribers = self.0.renderers.lock().unwrap_or_else(|e| e.into_inner());
        subscribers.listeners.retain(|weak| weak.strong_count() > 0);
        subscribers.listeners.push(Arc::downgrade(send));
        subscribers.current.clone()
    }

    /// 页面和 Worker 只查本地索引，不在持有 JS realm 时阻塞等待请求防护 RPC。
    #[cfg(feature = "renderer-process")]
    pub(crate) fn install_renderer_rules(&self, rules: Rules) -> std::io::Result<()> {
        let settings: Settings = match rules {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Settings::default(),
        };
        settings
            .validate()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        self.replace_index(Index::shared(&settings));
        Ok(())
    }

    pub fn enabled(&self) -> bool {
        self.0.enabled.load(Ordering::Acquire)
    }

    pub fn counts(&self) -> Counts {
        Counts {
            ads: self.0.ads.load(Ordering::Relaxed),
            trackers: self.0.trackers.load(Ordering::Relaxed),
            plugins: self.0.plugins.load(Ordering::Relaxed),
        }
    }

    /// 预连接、DNS 预热并不代表一次真实的网络加载，不计入拦截统计。
    pub fn blocks_hint(&self, site: &PageSite, url: &Url) -> bool {
        self.reason(site, url, ResourceType::Other).is_some()
    }

    pub fn blocks(&self, site: &PageSite, url: &Url, kind: ResourceType) -> bool {
        let Some(reason) = self.reason(site, url, kind) else {
            return false;
        };
        self.record(reason);
        true
    }

    pub(crate) fn record(&self, reason: BlockedBy) {
        let counter = match reason {
            BlockedBy::Ads => &self.0.ads,
            BlockedBy::Trackers => &self.0.trackers,
            BlockedBy::Plugin => &self.0.plugins,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn reason(
        &self,
        site: &PageSite,
        url: &Url,
        kind: ResourceType,
    ) -> Option<BlockedBy> {
        if !self.enabled()
            || kind == ResourceType::MainFrame
            || !matches!(url.scheme(), "http" | "https" | "ws" | "wss")
        {
            return None;
        }
        let host = url.host_str()?.trim_end_matches('.');
        self.0.index.load().lookup(site, host, url.path(), kind)
    }
}
