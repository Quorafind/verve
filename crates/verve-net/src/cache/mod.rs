//! The HTTP cache (RFC 9111) of the service: a private cache, as a browser's is, in memory and,
//! when the embedder names a folder, on disk.
//!
//! Entries are kept by the top-level site of the page that asked (`Request::partition`), whether
//! the request carried credentials, and the URL without its fragment, as Chromium keys its cache:
//! one site cannot learn from timing what another has loaded. A stored response is matched by the
//! headers it varies on, is used while it is fresh, is validated with `If-None-Match` and
//! `If-Modified-Since` when it is stale, and has its headers freshened by a `304`. The request's
//! cache mode is followed as the Fetch standard's HTTP-network-or-cache fetch says, headers it adds
//! to the request included. A request with an unsafe method that succeeds drops what is stored
//! for its URL.

mod disk;
pub(crate) mod rules;

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use url::Position;

use crate::{CacheMode, Request};
use disk::Disk;
use rules::{Asks, Times, header};

/// The headers that make a request conditional: one a page made so is not answered from the
/// cache (it may want the `304`).
const CONDITIONAL: [&str; 5] = [
    "if-modified-since",
    "if-none-match",
    "if-unmodified-since",
    "if-match",
    "if-range",
];

/// How big the cache may grow.
#[derive(Clone, Debug)]
pub struct CacheConfig {
    /// The bytes of bodies kept in memory: 64 MB. `0` turns the cache off.
    pub memory: usize,
    /// The folder the disk cache keeps its entries in; none keeps them in memory only.
    pub folder: Option<PathBuf>,
    /// The bytes the disk cache may hold: 512 MB.
    pub disk: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            memory: 64 * 1024 * 1024,
            folder: None,
            disk: 512 * 1024 * 1024,
        }
    }
}

/// What an entry is stored under.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub partition: String,
    pub credentials: bool,
    /// Without its fragment.
    pub url: String,
}

impl Key {
    pub(crate) fn of(request: &Request) -> Self {
        Self {
            partition: request.partition.clone(),
            credentials: request.credentials,
            url: request.url[..Position::AfterQuery].to_owned(),
        }
    }
}

/// A stored response.
#[derive(Debug)]
pub(crate) struct Entry {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The request's values of the headers the response varies on.
    pub vary: Vec<(String, Option<String>)>,
    pub times: Times,
}

impl Entry {
    /// The `504` that answers a request for `only-if-cached` when nothing it can use is stored.
    pub(crate) fn unavailable() -> Self {
        let now = SystemTime::now();
        Self {
            status: 504,
            reason: "Gateway Timeout".to_owned(),
            headers: vec![("Content-Length".to_owned(), "0".to_owned())],
            body: Vec::new(),
            vary: Vec::new(),
            times: Times {
                requested: now,
                received: now,
            },
        }
    }

    /// Whether a request with `headers` is one this entry answers.
    fn matches(&self, headers: &[(String, String)]) -> bool {
        let names: Vec<String> = self.vary.iter().map(|(name, _)| name.clone()).collect();
        rules::vary_values(&names, headers) == self.vary
    }

    fn size(&self) -> usize {
        self.body.len()
            + self
                .headers
                .iter()
                .map(|(name, value)| name.len() + value.len())
                .sum::<usize>()
    }
}

/// What the cache does with a request.
pub(crate) enum Lookup {
    /// It is answered with what is stored, as it is.
    Use(Arc<Entry>),
    /// It asks the server whether what is stored is still good: it carries the validators, and
    /// a `304` is answered with what is stored.
    Validate(Arc<Entry>),
    /// It goes to the network, and the answer is stored if it may be (`store`).
    Network { store: bool },
    /// `only-if-cached` with nothing stored: it fails.
    Miss,
    /// The request's own `Cache-Control: only-if-cached` with nothing it can use stored: it is
    /// answered `504`.
    Unavailable,
}

/// The service's cache.
pub(crate) struct Cache {
    memory: Mutex<Memory>,
    disk: Option<Arc<Disk>>,
    memory_only_vary: &'static [&'static str],
    limit: usize,
    purge: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct Memory {
    entries: HashMap<Key, Kept>,
    size: usize,
    /// Counts uses, to tell the least recently used.
    clock: u64,
}

struct Kept {
    entry: Arc<Entry>,
    used: u64,
}

impl Cache {
    pub(crate) fn new(
        config: &CacheConfig,
        purge: Option<Arc<dyn Fn() + Send + Sync>>,
        memory_only_vary: &'static [&'static str],
    ) -> Self {
        Self {
            memory: Mutex::default(),
            disk: config
                .folder
                .clone()
                .filter(|_| config.memory > 0)
                .map(|folder| Arc::new(Disk::new(folder, config.disk, purge.clone()))),
            limit: config.memory,
            memory_only_vary,
            purge,
        }
    }

    /// Reclaims idle allocator pages on the current `verve-net` worker thread (rate-limited).
    pub(crate) fn purge_worker_thread(&self) {
        let Some(purge) = &self.purge else {
            return;
        };
        thread_local! {
            static LAST_PURGE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
        }
        let due = LAST_PURGE.with(|cell| {
            let now = std::time::Instant::now();
            match cell.get() {
                Some(prev) if now.duration_since(prev) < std::time::Duration::from_secs(2) => false,
                _ => {
                    cell.set(Some(now));
                    true
                }
            }
        });
        if due {
            purge();
        }
    }

    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The most a body may be to be kept.
    pub(crate) fn entry_limit(&self) -> usize {
        let memory = self.limit / 8;
        match &self.disk {
            Some(disk) => memory.max(disk.entry_limit()),
            None => memory,
        }
    }

    /// Decides what to do with `request`, and adds to its headers what the decision sends: the
    /// headers its cache mode asks for, whether or not there is a cache, and the validators of a
    /// stored response to validate.
    /// `asked` is its headers as the page gave them, which it is matched by.
    pub(crate) async fn consult(
        &self,
        request: &mut Request,
        asked: &[(String, String)],
        key: &Key,
    ) -> Lookup {
        let mut mode = request.cache;
        let has = |name: &str| header(asked, name).is_some();
        // A page's own conditional request wants the server's answer (Fetch's HTTP-network-or-cache
        // fetch, as are the headers below).
        if mode == CacheMode::Default && CONDITIONAL.iter().any(|name| has(name)) {
            mode = CacheMode::NoStore;
        }
        if mode == CacheMode::NoCache && !has("cache-control") {
            add(request, "Cache-Control", "max-age=0");
        }
        if matches!(mode, CacheMode::NoStore | CacheMode::Reload) {
            if !has("pragma") {
                add(request, "Pragma", "no-cache");
            }
            if !has("cache-control") {
                add(request, "Cache-Control", "no-cache");
            }
        }
        // Only a `GET` is answered from the cache or stored; a range is never.
        let gets = request.method == "GET" && !has("range");
        let asks = Asks::of(asked);
        if self.limit == 0 || !gets || asks.no_store || mode == CacheMode::NoStore {
            return Lookup::Network { store: false };
        }
        if mode == CacheMode::Reload {
            return Lookup::Network { store: true };
        }
        let Some(entry) = self.find(key, asked).await else {
            return if mode == CacheMode::OnlyIfCached {
                Lookup::Miss
            } else if asks.only_if_cached {
                Lookup::Unavailable
            } else {
                Lookup::Network { store: true }
            };
        };
        let fresh = match mode {
            CacheMode::ForceCache | CacheMode::OnlyIfCached => true,
            CacheMode::NoCache => false,
            _ => rules::is_fresh_for(
                &asks,
                entry.status,
                &entry.headers,
                entry.times,
                SystemTime::now(),
            ),
        };
        if fresh {
            return Lookup::Use(entry);
        }
        if asks.only_if_cached {
            return Lookup::Unavailable;
        }
        if !rules::has_validator(&entry.headers) {
            return Lookup::Network { store: true };
        }
        if let Some(tag) = header(&entry.headers, "etag") {
            add(request, "If-None-Match", tag);
        }
        if let Some(modified) = header(&entry.headers, "last-modified") {
            add(request, "If-Modified-Since", modified);
        }
        Lookup::Validate(entry)
    }

    /// The stored response for `key` that a request with `asked` headers matches: from memory, or
    /// from disk into memory.
    async fn find(&self, key: &Key, asked: &[(String, String)]) -> Option<Arc<Entry>> {
        let found = {
            let mut memory = self.memory();
            memory.clock += 1;
            let clock = memory.clock;
            memory.entries.get_mut(key).map(|kept| {
                kept.used = clock;
                Arc::clone(&kept.entry)
            })
        };
        let entry = match found {
            Some(entry) => entry,
            None => {
                let disk = self.disk.as_ref()?;
                let entry = Arc::new(disk.read(key.clone()).await?);
                if self.memory_only(&entry) {
                    return None;
                }
                self.remember(key.clone(), Arc::clone(&entry));
                entry
            }
        };
        entry.matches(asked).then_some(entry)
    }

    /// Stores a response that came whole from the network.
    pub(crate) fn store(&self, key: Key, entry: Entry) {
        self.keep(key, Arc::new(entry));
    }

    fn memory_only(&self, entry: &Entry) -> bool {
        if self.memory_only_vary.is_empty() {
            return false;
        }
        let sensitive = |name: &str| {
            self.memory_only_vary
                .iter()
                .any(|field| field.eq_ignore_ascii_case(name))
        };
        // 304 可替换 Vary，匹配记录仍含旧请求值。因此同时判断原始键与最新响应头。
        entry.vary.iter().any(|(name, _)| sensitive(name))
            || rules::vary_names(&entry.headers)
                .is_none_or(|names| names.iter().any(|name| sensitive(name)))
    }

    fn keep(&self, key: Key, entry: Arc<Entry>) {
        if let Some(disk) = &self.disk {
            if self.memory_only(&entry) {
                // 内存条目淘汰后，不能再命中此前同一 URL 下保留的旧变体。
                disk.remove(key.clone());
            } else {
                disk.write(key.clone(), Arc::clone(&entry));
            }
        }
        self.remember(key, entry);
    }

    /// The stored response a `304` validated, its headers freshened by the `304`'s and its times
    /// by this request's, stored again.
    pub(crate) fn freshen(
        &self,
        key: Key,
        stored: &Entry,
        validated: &[(String, String)],
        times: Times,
    ) -> Arc<Entry> {
        let entry = Entry {
            status: stored.status,
            reason: stored.reason.clone(),
            headers: rules::freshened(&stored.headers, validated),
            body: stored.body.clone(),
            vary: stored.vary.clone(),
            times,
        };
        let entry = Arc::new(entry);
        self.keep(key, Arc::clone(&entry));
        entry
    }

    /// Drops what is stored for `key`'s URL in its partition, with and without credentials: a
    /// request with an unsafe method changed it, or named it in its `Location` or
    /// `Content-Location` (RFC 9111 §4.4).
    pub(crate) fn invalidate(&self, key: &Key) {
        for credentials in [false, true] {
            let key = Key {
                credentials,
                ..key.clone()
            };
            let mut memory = self.memory();
            if let Some(kept) = memory.entries.remove(&key) {
                memory.size -= kept.entry.size();
            }
            drop(memory);
            if let Some(disk) = &self.disk {
                disk.remove(key);
            }
        }
    }

    /// Forgets every stored response, in memory and on disk.
    pub(crate) fn clear(&self) -> io::Result<()> {
        let disk = self.disk.as_ref().map_or(Ok(()), |disk| disk.clear());
        let mut memory = self.memory();
        memory.entries.clear();
        memory.size = 0;
        disk
    }

    /// Keeps `entry` in memory, if it fits, and lets the least recently used go past the limit.
    fn remember(&self, key: Key, entry: Arc<Entry>) {
        let size = entry.size();
        let mut memory = self.memory();
        if let Some(old) = memory.entries.remove(&key) {
            memory.size -= old.entry.size();
        }
        if size > self.limit / 8 {
            return;
        }
        memory.clock += 1;
        let used = memory.clock;
        memory.entries.insert(key, Kept { entry, used });
        memory.size += size;
        while memory.size > self.limit {
            let oldest = memory
                .entries
                .iter()
                .min_by_key(|(_, kept)| kept.used)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else { break };
            if let Some(kept) = memory.entries.remove(&oldest) {
                memory.size -= kept.entry.size();
            }
        }
    }
}

fn add(request: &mut Request, name: &str, value: &str) {
    request.headers.push((name.to_owned(), value.to_owned()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_vary_policy_covers_old_and_freshened_headers_only_when_enabled() {
        let config = CacheConfig::default();
        let normal = Cache::new(&config, None, &[]);
        let browser = Cache::new(&config, None, &["cookie", "authorization"]);
        let mut entry = Entry::unavailable();
        entry.vary = vec![("accept".into(), Some("text/html".into()))];
        assert!(!browser.memory_only(&entry));
        entry.headers = vec![("Vary".into(), "Accept, CoOkIe".into())];
        assert!(browser.memory_only(&entry));
        assert!(!normal.memory_only(&entry));
        entry.headers.clear();
        entry
            .vary
            .push(("Authorization".into(), Some("test".into())));
        assert!(browser.memory_only(&entry));
        assert!(!normal.memory_only(&entry));
    }
}
