//! Per-extension memory accounting, proactive Boa GC compaction, hard per-extension memory cap
//! enforcement, and MV3 idle Service Worker suspension with transparent wake-on-demand.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::id::ExtensionId;
use crate::manager::{ExtensionManager, ManagedExtension};
use crate::manifest::BackgroundConfig;
use crate::sandbox::SandboxError;

/// Memory pressure tier for a single extension relative to its configured hard memory cap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MemoryPressureLevel {
    /// Below the compaction threshold (default `< 70%`).
    #[default]
    Normal,
    /// Between compaction threshold and critical threshold (`70%..85%`): triggers soft GC + pool trim.
    Compact,
    /// Approaching the hard cap (`85%..100%`): triggers aggressive GC + JIT/IC cache flush.
    Critical,
    /// At or above `limit_bytes` (`>= 100%`): compacts once, then terminates runaway background worker.
    Exceeded,
}

/// Point-in-time memory breakdown for one installed extension.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionMemorySnapshot {
    pub extension_id: ExtensionId,
    /// Hard memory cap configured for this extension in bytes (`0` = uncapped).
    pub limit_bytes: u64,
    /// Live worker memory in bytes (OS physical footprint for out-of-process workers, JS live heap
    /// for in-process isolates; `0` when the background worker is suspended or absent).
    pub worker_rss_bytes: u64,
    /// Most recently sampled JS GC live heap bytes (`0` when suspended or not yet sampled).
    pub js_heap_bytes: u64,
    /// Resident host heap bytes held by this extension's compressed DNR index and dynamic rules.
    pub host_dnr_bytes: u64,
    /// Resident host heap bytes held by this extension's `chrome.storage` buckets.
    pub host_storage_bytes: u64,
    /// Combined memory footprint (`worker_rss_bytes + host_dnr_bytes + host_storage_bytes`).
    pub total_bytes: u64,
    pub pressure: MemoryPressureLevel,
    pub worker_suspended: bool,
    pub out_of_process: bool,
    pub js_compactions: u64,
    pub idle_suspensions: u64,
    pub oom_terminations: u64,
}

/// Action taken by [`ExtensionManager::enforce_memory_limits`] or
/// [`ExtensionManager::suspend_idle_workers`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryEnforcementAction {
    Compacted {
        extension_id: ExtensionId,
        aggressive: bool,
        before_bytes: u64,
        after_bytes: u64,
    },
    SuspendedIdle {
        extension_id: ExtensionId,
        reclaimed_bytes: u64,
    },
    TerminatedOom {
        extension_id: ExtensionId,
        observed_bytes: u64,
        limit_bytes: u64,
    },
}

/// Mutable per-extension memory bookkeeping stored inside [`ManagedExtension`].
pub(crate) struct ExtensionMemoryState {
    pub(crate) limit_bytes: AtomicU64,
    /// Monotonic milliseconds since process baseline when this extension last handled work.
    last_activity_ms: AtomicU64,
    last_js_heap_bytes: AtomicU64,
    pub(crate) worker_suspended: bool,
    pub(crate) js_compactions: u64,
    pub(crate) idle_suspensions: u64,
    pub(crate) oom_terminations: u64,
}

impl ExtensionMemoryState {
    pub(crate) fn new(limit_bytes: u64, has_background: bool) -> Self {
        Self {
            limit_bytes: AtomicU64::new(limit_bytes),
            last_activity_ms: AtomicU64::new(monotonic_ms()),
            last_js_heap_bytes: AtomicU64::new(0),
            worker_suspended: !has_background,
            js_compactions: 0,
            idle_suspensions: 0,
            oom_terminations: 0,
        }
    }

    pub(crate) fn touch(&self) {
        self.last_activity_ms
            .store(monotonic_ms(), Ordering::Relaxed);
    }

    pub(crate) fn idle_duration(&self) -> Duration {
        let now = monotonic_ms();
        let last = self.last_activity_ms.load(Ordering::Relaxed);
        Duration::from_millis(now.saturating_sub(last))
    }

    pub(crate) fn limit_bytes(&self) -> u64 {
        self.limit_bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn record_js_heap(&self, bytes: u64) {
        self.last_js_heap_bytes.store(bytes, Ordering::Relaxed);
    }

    pub(crate) fn last_js_heap(&self) -> u64 {
        self.last_js_heap_bytes.load(Ordering::Relaxed)
    }
}

/// Classifies `total_bytes` against `limit_bytes` and `compact_threshold_percent`.
pub fn classify_pressure(
    total_bytes: u64,
    limit_bytes: u64,
    compact_threshold_percent: u8,
) -> MemoryPressureLevel {
    if limit_bytes == 0 {
        return MemoryPressureLevel::Normal;
    }
    if total_bytes >= limit_bytes {
        return MemoryPressureLevel::Exceeded;
    }
    let critical = limit_bytes.saturating_mul(85) / 100;
    if total_bytes >= critical {
        return MemoryPressureLevel::Critical;
    }
    let pct = u64::from(compact_threshold_percent.clamp(10, 84));
    let compact = limit_bytes.saturating_mul(pct) / 100;
    if total_bytes >= compact {
        return MemoryPressureLevel::Compact;
    }
    MemoryPressureLevel::Normal
}

impl ExtensionManager {
    /// Returns a live memory snapshot for `id`.
    pub fn memory_snapshot(&self, id: &ExtensionId) -> Option<ExtensionMemorySnapshot> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.get(id).map(|ext| self.snapshot_for(ext))
    }

    /// Returns live memory snapshots for all installed extensions.
    pub fn memory_snapshots(&self) -> Vec<ExtensionMemorySnapshot> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.values().map(|ext| self.snapshot_for(ext)).collect()
    }

    /// Returns combined host + worker memory bytes across all installed extensions.
    pub fn total_extension_memory_bytes(&self) -> u64 {
        self.memory_snapshots()
            .into_iter()
            .map(|s| s.total_bytes)
            .sum()
    }

    /// Overrides the hard memory ceiling in bytes for a specific installed extension.
    pub fn set_extension_memory_limit(
        &self,
        id: &ExtensionId,
        limit_bytes: u64,
    ) -> Result<(), String> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let Some(ext) = map.get(id) else {
            return Err(format!("Unknown extension '{id}'."));
        };
        ext.memory.limit_bytes.store(limit_bytes, Ordering::Relaxed);
        Ok(())
    }

    /// Triggers GC compaction and free-pool trimming for `id`, returning its post-compaction
    /// memory snapshot.
    pub fn compact_extension(
        &self,
        id: &ExtensionId,
        aggressive: bool,
    ) -> Result<ExtensionMemorySnapshot, SandboxError> {
        let bg = {
            let map = self
                .inner
                .extensions
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let ext = map
                .get(id)
                .ok_or_else(|| SandboxError::Terminated(format!("Unknown extension '{id}'.")))?;
            ext.background.as_ref().map(Arc::clone)
        };
        let compacted = match bg {
            Some(bg) => Some(bg.compact_memory(aggressive)?),
            None => None,
        };
        let mut map = self
            .inner
            .extensions
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let ext = map
            .get_mut(id)
            .ok_or_else(|| SandboxError::Terminated(format!("Unknown extension '{id}'.")))?;
        if let Some((js_after, _)) = compacted {
            ext.memory.record_js_heap(js_after);
            ext.memory.js_compactions += 1;
        }
        Ok(self.snapshot_for(ext))
    }

    /// Suspends idle MV3 Service Workers that have been inactive for at least `idle_timeout`,
    /// dropping their worker RAM to `0` while keeping host DNR rules, storage, and content
    /// scripts active. Workers transparently wake on demand when a message or UI event arrives.
    pub fn suspend_idle_workers(&self, idle_timeout: Duration) -> Vec<MemoryEnforcementAction> {
        let mut actions = Vec::new();
        let mut map = self
            .inner
            .extensions
            .write()
            .unwrap_or_else(|e| e.into_inner());
        for ext in map.values_mut() {
            if !ext.enabled || ext.background.is_none() {
                continue;
            }
            let is_mv3_sw = matches!(
                ext.context.manifest.background,
                Some(BackgroundConfig::ServiceWorker { .. })
            );
            if !is_mv3_sw || ext.memory.idle_duration() < idle_timeout {
                continue;
            }
            let reclaimed = self.snapshot_for(ext).worker_rss_bytes;
            if let Some(bg) = ext.background.take() {
                bg.terminate();
            }
            ext.memory.worker_suspended = true;
            ext.memory.record_js_heap(0);
            ext.memory.idle_suspensions += 1;
            actions.push(MemoryEnforcementAction::SuspendedIdle {
                extension_id: ext.id.clone(),
                reclaimed_bytes: reclaimed,
            });
        }
        actions
    }

    /// Audits every enabled extension against its hard per-extension memory limit:
    /// 1. At `Compact` (`>= 70%`) triggers soft GC + free-pool trim (`trim_idle_memory`).
    /// 2. At `Critical` (`>= 85%`) triggers aggressive GC + JIT/IC cache release.
    /// 3. At `Exceeded` (`>= 100%`) compacts aggressively once, re-measures, and terminates the
    ///    runaway background worker if it still exceeds `limit_bytes` so the browser stays safe.
    /// 4. Suspends idle MV3 service workers when `quota.idle_suspend_after > 0`.
    pub fn enforce_memory_limits(&self) -> Vec<MemoryEnforcementAction> {
        let threshold_pct = self.inner.quota.compact_threshold_percent;
        let candidates: Vec<_> = {
            let map = self
                .inner
                .extensions
                .read()
                .unwrap_or_else(|e| e.into_inner());
            map.values()
                .filter_map(|ext| {
                    if !ext.enabled {
                        return None;
                    }
                    let bg = ext.background.as_ref().map(Arc::clone)?;
                    let before = self.snapshot_for(ext);
                    let pressure =
                        classify_pressure(before.total_bytes, before.limit_bytes, threshold_pct);
                    (pressure != MemoryPressureLevel::Normal)
                        .then(|| (ext.id.clone(), bg, before, pressure))
                })
                .collect()
        };

        let mut actions = Vec::new();
        for (id, bg, before, pressure) in candidates {
            let aggressive = matches!(
                pressure,
                MemoryPressureLevel::Critical | MemoryPressureLevel::Exceeded
            );
            let compact_res = bg.compact_memory(aggressive).ok();
            let mut map = self
                .inner
                .extensions
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let Some(ext) = map.get_mut(&id) else {
                continue;
            };
            if let Some(action) = self.apply_enforcement_result(ext, before, pressure, compact_res)
            {
                actions.push(action);
            }
        }
        if !self.inner.quota.idle_suspend_after.is_zero() {
            actions.extend(self.suspend_idle_workers(self.inner.quota.idle_suspend_after));
        }
        actions
    }

    fn apply_enforcement_result(
        &self,
        ext: &mut ManagedExtension,
        before: ExtensionMemorySnapshot,
        pressure: MemoryPressureLevel,
        compact_res: Option<(u64, Option<u64>)>,
    ) -> Option<MemoryEnforcementAction> {
        if let Some((js_after, _)) = compact_res {
            ext.memory.record_js_heap(js_after);
            ext.memory.js_compactions += 1;
        } else if pressure != MemoryPressureLevel::Exceeded {
            return None;
        }
        let after = self.snapshot_for(ext);
        let aggressive = matches!(
            pressure,
            MemoryPressureLevel::Critical | MemoryPressureLevel::Exceeded
        );
        if pressure == MemoryPressureLevel::Exceeded && after.total_bytes > after.limit_bytes {
            if let Some(bg) = ext.background.take() {
                bg.terminate();
            }
            ext.memory.worker_suspended = true;
            ext.memory.record_js_heap(0);
            ext.memory.oom_terminations += 1;
            return Some(MemoryEnforcementAction::TerminatedOom {
                extension_id: ext.id.clone(),
                observed_bytes: after.total_bytes,
                limit_bytes: after.limit_bytes,
            });
        }
        Some(MemoryEnforcementAction::Compacted {
            extension_id: ext.id.clone(),
            aggressive,
            before_bytes: before.total_bytes,
            after_bytes: after.total_bytes,
        })
    }

    /// Ensures `id`'s background worker is running, transparently waking a suspended MV3 service
    /// worker on demand without re-firing `chrome.runtime.onInstalled`.
    pub(crate) fn ensure_background_awake(&self, id: &ExtensionId) -> Result<(), String> {
        {
            let map = self
                .inner
                .extensions
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let Some(ext) = map.get(id) else {
                return Err(format!("Unknown extension '{id}'."));
            };
            if !ext.enabled {
                return Err(format!("Extension '{id}' is disabled."));
            }
            if ext.background.is_some() {
                ext.memory.touch();
                return Ok(());
            }
            if ext.context.manifest.background.is_none() {
                return Ok(());
            }
        }
        let mut map = self
            .inner
            .extensions
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let Some(ext) = map.get_mut(id) else {
            return Err(format!("Unknown extension '{id}'."));
        };
        if !ext.enabled {
            return Err(format!("Extension '{id}' is disabled."));
        }
        if ext.background.is_none() && ext.context.manifest.background.is_some() {
            let bg = self.spawn_background(Arc::clone(&ext.context), None)?;
            ext.background = Some(bg);
            ext.memory.worker_suspended = false;
        }
        ext.memory.touch();
        Ok(())
    }

    pub(crate) fn snapshot_for(&self, ext: &ManagedExtension) -> ExtensionMemorySnapshot {
        let limit_bytes = ext.memory.limit_bytes();
        let host_dnr_bytes = self.inner.dnr.estimated_bytes_for_extension(&ext.id) as u64;
        let host_storage_bytes = self.inner.storage.estimated_bytes_for_extension(&ext.id) as u64;
        let (worker_rss_bytes, js_heap_bytes, out_of_process) = match &ext.background {
            Some(bg) => {
                let (rss, live_js) = bg.worker_memory_bytes();
                let js = if live_js > 0 {
                    live_js
                } else {
                    ext.memory.last_js_heap()
                };
                (rss, js, bg.is_out_of_process())
            }
            None => (0, 0, false),
        };
        let total_bytes = worker_rss_bytes
            .saturating_add(host_dnr_bytes)
            .saturating_add(host_storage_bytes);
        let pressure = classify_pressure(
            total_bytes,
            limit_bytes,
            self.inner.quota.compact_threshold_percent,
        );
        ExtensionMemorySnapshot {
            extension_id: ext.id.clone(),
            limit_bytes,
            worker_rss_bytes,
            js_heap_bytes,
            host_dnr_bytes,
            host_storage_bytes,
            total_bytes,
            pressure,
            worker_suspended: ext.background.is_none() && ext.context.manifest.background.is_some(),
            out_of_process,
            js_compactions: ext.memory.js_compactions,
            idle_suspensions: ext.memory.idle_suspensions,
            oom_terminations: ext.memory.oom_terminations,
        }
    }
}

/// Builds a UI-ready [`crate::manager::ExtensionSummary`] populated with live memory stats.
pub(crate) fn build_extension_summary(
    id: &ExtensionId,
    manifest: &crate::manifest::Manifest,
    i18n: &crate::i18n::I18nCatalog,
    enabled: bool,
    mem: Option<&ExtensionMemorySnapshot>,
    default_limit_bytes: u64,
) -> crate::manager::ExtensionSummary {
    let name = i18n.localize_manifest_text(&manifest.name);
    let description = manifest
        .description
        .as_deref()
        .map(|d| i18n.localize_manifest_text(d))
        .unwrap_or_default();
    crate::manager::ExtensionSummary {
        id: id.clone(),
        name,
        version: manifest.version.clone(),
        description,
        manifest_version: manifest.manifest_version,
        enabled,
        permissions: manifest.permissions.iter().cloned().collect(),
        host_permissions: manifest
            .host_permissions
            .patterns()
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect(),
        has_background: manifest.background.is_some(),
        has_popup: manifest
            .action
            .as_ref()
            .and_then(|a| a.default_popup.as_ref())
            .is_some(),
        options_url: manifest.options_ui.as_ref().map(|o| id.url_for(&o.page)),
        memory_bytes: mem.map_or(0, |m| m.total_bytes),
        memory_limit_bytes: mem.map_or(default_limit_bytes, |m| m.limit_bytes),
        worker_suspended: mem.is_some_and(|m| m.worker_suspended),
    }
}

/// Assembles a [`crate::ipc::ContentScriptBundle`] by reading matching CSS/JS assets from `ctx.vfs`.
pub(crate) fn build_content_bundle(
    ctx: &crate::api::bridge::ExtensionContext,
    run_at: crate::manifest::RunAt,
    world: crate::manifest::ExecutionWorld,
    css_paths: &[String],
    js_paths: &[String],
    permissions: &[String],
    ui_locale: &str,
) -> Option<crate::ipc::ContentScriptBundle> {
    let mut css = Vec::with_capacity(css_paths.len());
    for path in css_paths {
        if let Ok(text) = ctx.vfs.read_utf8(path) {
            css.push((path.clone(), text));
        }
    }
    let mut js = Vec::with_capacity(js_paths.len());
    for path in js_paths {
        if let Ok(text) = ctx.vfs.read_utf8(path) {
            js.push((path.clone(), text));
        }
    }
    if css.is_empty() && js.is_empty() {
        return None;
    }
    Some(crate::ipc::ContentScriptBundle {
        extension_id: ctx.id.clone(),
        manifest_raw: ctx.manifest.raw.clone(),
        permissions: permissions.to_vec(),
        run_at,
        world,
        css,
        js,
        ui_locale: ui_locale.to_owned(),
        i18n_messages: ctx.i18n.resolved_messages(),
    })
}

fn monotonic_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let origin = *START.get_or_init(Instant::now);
    origin.elapsed().as_millis().min(u64::MAX as u128) as u64
}
