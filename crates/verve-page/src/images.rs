//! The pictures of a page, decoded.
//!
//! The document keeps the bytes of every image the page loaded (`Snapshot::images`). The shell
//! draws decoded pixels, so each address the display list names is handed to one decoding thread
//! (never a thread an image) and the result comes back to the page's thread, which publishes the
//! lot as an [`ImageTable`]. An address the list stops naming, or the document no longer holds,
//! leaves the table. The decoder wakes the page when it has finished a picture.

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::Duration;
use web_time::Instant;

use verve_dom::canvas::{CanvasFrame, ImageBytes, decode_straight_rgba, is_svg};
use verve_dom::{NodeId, Rect};
use verve_layout::{
    DisplayList, Fill, ImageFrames, ImageKey, ImageTable, PaintItem, PaintItems, VectorImage,
    canvas_key, key_for_url,
};

use crate::MemoryFields;
use crate::frames::{animated, frame_at};

/// Pictures with more pixels than this are not decoded: their pixels alone would take 256 MiB
/// of RAM as BGRA.
const MOST_PIXELS: u64 = 64 << 20;

/// How long the list is still before the pictures far from the window are let go of.
const RELEASE_AFTER: Duration = Duration::from_secs(4);

/// How many bytes of decoded pixels are kept for pictures the display list does not name now
/// (hidden, or swapped by a `:hover`), so that showing them again is not blank. The least
/// recently named go first.
const IDLE_BUDGET: usize = 2 << 20;

/// Hard upper bound on all currently decoded bitmap pixels in one page, evicted LRU when exceeded.
const ACTIVE_BUDGET: usize = 16 << 20;

// 只保留上一张清单，超过上限时仍可复用整张无图清单的结论。
const MAX_INDEXED_SEGMENTS: usize = 4096;

/// Idle timeout after which a decode worker returns unused thread-local allocator pages to the OS.
const DECODE_IDLE_PURGE: Duration = Duration::from_millis(200);

/// Upper bound on parallel decode workers per tab (bounded so multi-tab windows avoid thread bloat).
const MAX_DECODE_WORKERS: usize = 4;

struct QueueState {
    jobs: VecDeque<Job>,
    closed: bool,
}

struct DecodePool {
    state: Mutex<QueueState>,
    ready: Condvar,
    // 仅工作线程持有强引用，全部退出时接收端仍可检测断开并重试。
    workers: Weak<Sender<Done>>,
    limit: usize,
    // 同一 URL 换源可同时有多份任务，已完成但尚未收取的结果则不占用线程。
    outstanding: AtomicUsize,
}

impl DecodePool {
    fn new(finished: &Arc<Sender<Done>>) -> Self {
        Self {
            state: Mutex::new(QueueState {
                jobs: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
            workers: Arc::downgrade(finished),
            limit: std::thread::available_parallelism()
                .map_or(2, |n| n.get().clamp(2, MAX_DECODE_WORKERS)),
            outstanding: AtomicUsize::new(0),
        }
    }

    fn push(&self, job: Job) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.closed {
            return false;
        }
        guard.jobs.push_back(job);
        self.outstanding.fetch_add(1, Ordering::Relaxed);
        drop(guard);
        self.ready.notify_one();
        true
    }

    fn needs_worker(&self) -> bool {
        let workers = self.workers.strong_count();
        workers < self.limit && workers < self.outstanding.load(Ordering::Relaxed)
    }

    fn pop(&self, dirty: &mut bool) -> Option<Job> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(job) = guard.jobs.pop_front() {
                *dirty = true;
                return Some(job);
            }
            if guard.closed {
                return None;
            }
            if *dirty {
                let (next_guard, waited) = self
                    .ready
                    .wait_timeout(guard, DECODE_IDLE_PURGE)
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next_guard;
                if waited.timed_out() && guard.jobs.is_empty() && !guard.closed {
                    drop(guard);
                    crate::allocator::purge_thread();
                    *dirty = false;
                    guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                }
            } else {
                guard = self
                    .ready
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.closed = true;
        guard.jobs.clear();
        drop(guard);
        self.ready.notify_all();
    }
}

struct Job {
    key: ImageKey,
    /// Which bytes the job is for: the address of the allocation the document holds.
    version: usize,
    mime: Option<String>,
    bytes: Arc<[u8]>,
    /// The size the header gave, checked before any pixel is decoded.
    natural: (u32, u32),
    /// Maximum target device-pixel box (`(0, 0)` keeps full natural resolution).
    max_draw: (u32, u32),
    enqueued_at: Option<Instant>,
}

struct Done {
    key: ImageKey,
    version: usize,
    /// `None` for bytes that do not decode.
    frames: Option<ImageFrames>,
}

/// The key of an address, found again by the allocation of the bytes it was made for, so that
/// the address (a `data:` one can be megabytes) is hashed once and not once a frame.
struct Known {
    key: ImageKey,
    /// Kept so the allocation cannot be freed and its address reused while it is a name.
    _bytes: Arc<[u8]>,
    /// 同一 URL 换源解码失败时，表中可能还留有旧像素，不能假定新源可以将其重建。
    decoded: bool,
    /// 当前轮同步仍持有此版本。每轮清理时复位，避免逐帧分配版本集合。
    seen: bool,
}

/// Decodes a page's pictures off the page's thread and keeps the table of what came back.
pub struct PageImages {
    pool: Option<Arc<DecodePool>>,
    done: Option<Receiver<Done>>,
    waker: Option<verve::Waker>,
    /// Coalesces bursts of concurrent worker completions into a single isolate wakeup until drained.
    woken: Arc<AtomicBool>,
    known: HashMap<usize, Known>,
    /// The keys the display list names near the viewport.
    named: HashSet<ImageKey>,
    /// Largest target CSS-pixel draw size observed per near-viewport key (`(0, 0)` = unscaled).
    named_sizes: HashMap<ImageKey, (u32, u32)>,
    /// Window device scale factor used when downsampling oversized bitmaps on decode.
    scale: f32,
    /// The bytes each key was handed to the decoder for, decoded or not.
    sent: HashMap<ImageKey, usize>,
    inflight: HashMap<ImageKey, usize>,
    decoded: HashMap<ImageKey, Arc<ImageFrames>>,
    /// The SVG pictures the document holds, as text for the shell to draw at its own scale.
    vectors: HashMap<ImageKey, VectorImage>,
    /// The surfaces of the canvases the list names, at the generation it names.
    surfaces: HashMap<ImageKey, Arc<ImageFrames>>,
    /// When each animated picture the list names first appeared.
    clocks: HashMap<ImageKey, Instant>,
    /// Since when the window has not been drawn: animations stand still, and pick up where
    /// they were when it is.
    hidden: Option<Instant>,
    /// The list the frames were written into, the list it was made from and the frames.
    patched: Option<Patched>,
    /// Every picture the current list draws, near the window or not.
    listed: HashSet<ImageKey>,
    /// When the list last changed: the pictures it draws far from the window are let go of once it
    /// has been still for [`RELEASE_AFTER`].
    list_changed: Instant,
    /// 图片键只存一份（listed）。另按片段记录是否可能含图，供增量重绘跳过未改的无图片段。
    listed_cache: Option<(PaintItems, Vec<bool>)>,
    /// When (by `clock`) each decoded key stopped being named.
    idle: HashMap<ImageKey, u64>,
    /// Last `clock` each decoded key was actively named (for `ACTIVE_BUDGET` LRU eviction).
    touched: HashMap<ImageKey, u64>,
    clock: u64,
    /// None 表示表已失效。隐藏页可能长期不再调用 table()，淘汰时就要放开旧表。
    published: Option<Arc<ImageTable>>,
}

impl Default for PageImages {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PageImages {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.close();
        }
    }
}

impl PageImages {
    pub fn new() -> Self {
        Self {
            pool: None,
            done: None,
            waker: None,
            woken: Arc::new(AtomicBool::new(false)),
            known: HashMap::new(),
            named: HashSet::new(),
            named_sizes: HashMap::new(),
            scale: 1.,
            sent: HashMap::new(),
            inflight: HashMap::new(),
            decoded: HashMap::new(),
            vectors: HashMap::new(),
            surfaces: HashMap::new(),
            clocks: HashMap::new(),
            patched: None,
            hidden: None,
            listed: HashSet::new(),
            list_changed: Instant::now(),
            listed_cache: None,
            idle: HashMap::new(),
            touched: HashMap::new(),
            clock: 0,
            published: Some(Arc::default()),
        }
    }

    /// Has the decoder wake the page's isolate when it has finished a picture.
    pub fn set_waker(&mut self, waker: verve::Waker) {
        self.waker = Some(waker);
        // A thread started before the waker was known cannot use it: the next job starts another.
        self.lose_thread();
    }

    /// Sets the window's device pixel ratio used to size downsampled bitmap decodes.
    pub fn set_scale(&mut self, scale: f32) {
        if scale.is_finite() && scale > 0. {
            self.scale = scale.clamp(1., 3.);
        }
    }

    /// Whether far-from-viewport decoded pictures or vectors are currently due to be released.
    pub fn release_due(&self) -> bool {
        self.list_changed.elapsed() >= RELEASE_AFTER && self.has_far_entries()
    }

    fn has_far_entries(&self) -> bool {
        self.decoded
            .keys()
            .chain(self.vectors.keys())
            .any(|key| self.listed.contains(key) && !self.named.contains(key))
    }

    /// Whether the decoder wakes the page itself, so that it need not be asked to come back.
    pub fn wakes(&self) -> bool {
        self.waker.is_some()
    }

    /// Takes in what the decoder finished, hands it the pictures of `held` that `list` names and
    /// it has not seen (or has seen other bytes of), and drops the ones nothing names or holds.
    /// `list` is given when it is not the one last given.
    pub fn sync(
        &mut self,
        held: &HashMap<String, ImageBytes>,
        canvases: &HashMap<NodeId, CanvasFrame>,
        (list, viewport): (Option<&DisplayList>, (f32, f32)),
    ) {
        if let Some(list) = list {
            // Full-list image keys depend only on `list.items`, not on scroll offsets, so scroll
            // frames reuse `listed_cache` in O(1) and only scan chunks near the viewport.
            self.refresh_listed_cache(list);
            if self.listed.is_empty() {
                self.named.clear();
                self.named_sizes.clear();
            } else {
                // 遮罩、滚动和外层变换可能只改变图片位置，仍按当前清单定位。
                (self.named, self.named_sizes) = names_and_sizes_in(list, viewport);
            }
            self.list_changed = Instant::now();
        }
        self.sync_surfaces(canvases);
        self.receive();
        self.offer(held);
        self.forget_unheld();
    }

    /// Hands the decoder the pictures of `held` that a list names and it has not seen, and the
    /// shell the drawings.
    fn offer(&mut self, held: &HashMap<String, ImageBytes>) {
        for (url, image) in held {
            let version = Arc::as_ptr(&image.bytes).cast::<u8>() as usize;
            let known = self.known.entry(version).or_insert_with(|| Known {
                key: key_for_url(url),
                _bytes: Arc::clone(&image.bytes),
                decoded: false,
                seen: false,
            });
            known.seen = true;
            let key = known.key;
            if !self.named.contains(&key) {
                continue;
            }
            let target_draw = self.target_draw_size(key);
            let needs_upgrade = !self.inflight.contains_key(&key)
                && self.decoded.get(&key).is_some_and(|frames| {
                    needs_resolution_upgrade(frames, image.natural, target_draw)
                });
            let not_sent = self.sent.get(&key) != Some(&version);
            if not_sent && is_svg(&image.bytes) {
                // A drawing is rasterised by the shell, at the size it draws it.
                self.vectors
                    .insert(key, VectorImage::new(Arc::clone(&image.bytes)));
                self.sent.insert(key, version);
                self.published = None;
            } else if not_sent || needs_upgrade {
                self.enqueue(key, version, image, target_draw);
            }
        }
    }

    fn enqueue(&mut self, key: ImageKey, version: usize, image: &ImageBytes, max_draw: (u32, u32)) {
        let job = Job {
            key,
            version,
            mime: image.mime.clone(),
            bytes: Arc::clone(&image.bytes),
            natural: image.natural,
            max_draw,
            enqueued_at: verve_dom::img_trace::enabled().then(Instant::now),
        };
        if self.send(job) {
            self.sent.insert(key, version);
        }
    }

    /// 在重建布局时并行解码旧视口的小图。只读上次已成功解码的版本，
    /// 不触碰 seen、画布和动画时钟。发布仍由 sync 按新清单和来源核对。
    pub(crate) fn resume_decoding(&mut self, document: &verve_dom::Document) {
        if self.named.is_empty() || self.known.is_empty() {
            return;
        }
        document.with_image_sources(|sources| self.predecode(sources));
    }

    fn predecode(&mut self, sources: impl Iterator<Item = ImageBytes>) {
        if self.hidden.is_some() {
            return;
        }
        // 限制预投递的原始像素量和作业数，超出的图片待正常同步再决定。
        let mut remaining = (IDLE_BUDGET / 4) as u64;
        let mut jobs = 0;
        for image in sources {
            let version = Arc::as_ptr(&image.bytes).cast::<u8>() as usize;
            let Some(source) = self.known.get(&version) else {
                continue;
            };
            let key = source.key;
            let pixels = u64::from(image.natural.0) * u64::from(image.natural.1);
            if !source.decoded
                || pixels == 0
                || pixels > remaining
                || !self.named.contains(&key)
                || self.sent.contains_key(&key)
                || self.inflight.contains_key(&key)
                || self.decoded.contains_key(&key)
            {
                continue;
            }
            self.enqueue(key, version, &image, self.target_draw_size(key));
            remaining -= pixels;
            jobs += 1;
            if remaining == 0 || jobs == MAX_DECODE_WORKERS {
                break;
            }
        }
    }

    fn forget_unheld(&mut self) {
        let before = self.decoded.len() + self.vectors.len();
        let versions = self.known.len();
        self.known
            .retain(|_, source| std::mem::take(&mut source.seen));
        if self.known.len() != versions {
            // 仅丢失源版本时才可能要撤销图片。同一 URL 换源仍需保留旧像素作为回退。
            let keys: HashSet<_> = self.known.values().map(|source| source.key).collect();
            self.sent.retain(|key, _| keys.contains(key));
            self.decoded.retain(|key, _| keys.contains(key));
            self.vectors.retain(|key, _| keys.contains(key));
        }
        self.clock += 1;
        for key in self.decoded.keys() {
            if self.named.contains(key) {
                self.idle.remove(key);
                self.touched.insert(*key, self.clock);
            } else {
                self.idle.entry(*key).or_insert(self.clock);
            }
        }
        self.idle.retain(|key, _| self.decoded.contains_key(key));
        self.touched.retain(|key, _| self.decoded.contains_key(key));
        self.release_far();
        self.trim_idle();
        self.trim_active();
        if self.decoded.len() + self.vectors.len() != before {
            self.published = None;
        }
    }

    fn target_draw_size(&self, key: ImageKey) -> (u32, u32) {
        let Some(&(css_w, css_h)) = self.named_sizes.get(&key) else {
            return (0, 0);
        };
        if css_w == 0 || css_h == 0 {
            return (0, 0);
        }
        let mult = self.scale * 1.25;
        let w = ((css_w as f32) * mult).ceil().max(64.) as u32;
        let h = ((css_h as f32) * mult).ceil().max(64.) as u32;
        (w, h)
    }

    fn refresh_listed_cache(&mut self, list: &DisplayList) {
        if let Some((items, _)) = &self.listed_cache
            && items.ptr_eq(&list.items)
        {
            return;
        }
        // Arc 相同才可复用无图结论。片段移动、增删或 COW 修改都重新检查。
        // 有图的片段始终重新收集，避免移除重复引用时误删仍然在用的键。
        let (previous, mut pictures) = self.listed_cache.take().unwrap_or_default();
        let segments = list.items.segments();
        let indexed = segments.len() <= MAX_INDEXED_SEGMENTS;
        let known = pictures.len();
        if indexed {
            if segments.len() > pictures.capacity() {
                pictures.reserve_exact(segments.len() - known);
            }
            pictures.resize(segments.len(), false);
        } else {
            pictures.clear();
        }
        let empty = self.listed.is_empty();
        self.listed.clear();
        for (index, segment) in segments.iter().enumerate() {
            if (empty || (indexed && index < known && !pictures[index]))
                && previous
                    .segments()
                    .get(index)
                    .is_some_and(|old| Arc::ptr_eq(old, segment))
            {
                continue;
            }
            let mut found = false;
            let mut record = |key| {
                found = true;
                self.listed.insert(key);
            };
            for item in segment.iter() {
                match item {
                    PaintItem::Image { image, .. } => record(*image),
                    PaintItem::Box(item) => {
                        item.extra_fills()
                            .iter()
                            .filter_map(picture_of)
                            .for_each(&mut record);
                    }
                    PaintItem::PushMask(mask) => {
                        for layer in &mask.layers {
                            layer
                                .fills
                                .iter()
                                .filter_map(picture_of)
                                .for_each(&mut record);
                        }
                    }
                    _ => {}
                }
            }
            if indexed {
                pictures[index] = found;
            }
        }
        self.listed_cache = Some((list.items.clone(), pictures));
    }

    /// Whether the items of `list` draw a picture, looked at once for the same items.
    #[cfg(test)]
    fn draws_pictures(&mut self, list: &DisplayList) -> bool {
        self.refresh_listed_cache(list);
        !self.listed.is_empty()
    }

    /// Gives the table the pixels of the canvases the list names, at the generation it names, and
    /// lets go of every other generation.
    fn sync_surfaces(&mut self, canvases: &HashMap<NodeId, CanvasFrame>) {
        let mut live = HashMap::new();
        for (node, frame) in canvases {
            if frame.pixels.is_empty() {
                continue;
            }
            let key = canvas_key(*node, frame.generation);
            if self.named.contains(&key) {
                live.insert(key, frame);
            }
        }
        // 先释放已换代的画布，再转换新像素。宿主还在使用的旧表由自己的 Arc 保活。
        let before = self.surfaces.len();
        self.surfaces.retain(|key, _| live.contains_key(key));
        if self.surfaces.len() != before {
            self.published = None;
        }
        for (key, frame) in live {
            if let std::collections::hash_map::Entry::Vacant(slot) = self.surfaces.entry(key) {
                slot.insert(Arc::new(surface(frame)));
                self.published = None;
            }
        }
    }

    /// Lets go of the pixels of the pictures the list draws but not near the window, once the list
    /// has been still for [`RELEASE_AFTER`].
    fn release_far(&mut self) {
        if self.list_changed.elapsed() < RELEASE_AFTER {
            return;
        }
        let far: Vec<ImageKey> = self
            .decoded
            .keys()
            .filter(|key| self.listed.contains(key) && !self.named.contains(key))
            .copied()
            .collect();
        for key in &far {
            self.decoded.remove(key);
            self.sent.remove(key);
            self.idle.remove(key);
            self.touched.remove(key);
            self.published = None;
        }
        let far_vectors: Vec<ImageKey> = self
            .vectors
            .keys()
            .filter(|key| self.listed.contains(key) && !self.named.contains(key))
            .copied()
            .collect();
        for key in &far_vectors {
            self.vectors.remove(key);
            self.sent.remove(key);
            self.published = None;
        }
        if !far.is_empty() || !far_vectors.is_empty() {
            verve_dom::img_trace::log(
                "EVICT",
                format_args!(
                    "reason=far bitmaps={} vectors={}",
                    far.len(),
                    far_vectors.len()
                ),
            );
        }
    }

    /// How long until the far pictures are let go of, if there are any to be.
    pub fn next_release(&self) -> Option<Duration> {
        self.has_far_entries().then(|| {
            RELEASE_AFTER
                .saturating_sub(self.list_changed.elapsed())
                .max(Duration::from_millis(1))
        })
    }

    /// Drops the pixels of the longest unnamed pictures until the unnamed ones fit the budget.
    fn trim_idle(&mut self) {
        let mut held: usize = self
            .idle
            .keys()
            .filter_map(|key| self.decoded.get(key))
            .map(|frames| frames_bytes(frames))
            .sum();
        let mut evicted = 0usize;
        while held > IDLE_BUDGET {
            let Some((&oldest, _)) = self.idle.iter().min_by_key(|(_, since)| **since) else {
                return;
            };
            self.idle.remove(&oldest);
            self.sent.remove(&oldest);
            self.touched.remove(&oldest);
            if let Some(frames) = self.decoded.remove(&oldest) {
                held = held.saturating_sub(frames_bytes(&frames));
                evicted += 1;
            }
        }
        if evicted > 0 {
            verve_dom::img_trace::log(
                "EVICT",
                format_args!(
                    "reason=idle count={evicted} held_mb={:.1}",
                    held as f64 / (1024.0 * 1024.0)
                ),
            );
        }
    }

    /// Enforces [`ACTIVE_BUDGET`] across all decoded bitmaps, evicting least-recently-named first.
    fn trim_active(&mut self) {
        let mut held: usize = self.decoded.values().map(|f| frames_bytes(f)).sum();
        let mut evicted = 0usize;
        while held > ACTIVE_BUDGET && self.decoded.len() > 1 {
            let victim = self
                .decoded
                .keys()
                .min_by_key(|key| {
                    let is_named = u8::from(self.named.contains(key));
                    let stamp = self.touched.get(key).copied().unwrap_or(0);
                    (is_named, stamp)
                })
                .copied();
            let Some(victim) = victim else {
                return;
            };
            self.idle.remove(&victim);
            self.touched.remove(&victim);
            self.sent.remove(&victim);
            if let Some(frames) = self.decoded.remove(&victim) {
                held = held.saturating_sub(frames_bytes(&frames));
                self.published = None;
                evicted += 1;
            }
        }
        if evicted > 0 {
            verve_dom::img_trace::log(
                "EVICT",
                format_args!(
                    "reason=active count={evicted} held_mb={:.1}",
                    held as f64 / (1024.0 * 1024.0)
                ),
            );
        }
    }

    /// Drains newly decoded images from worker threads and runs viewport release / cache trimming
    /// without requiring a full DOM or image-map snapshot from the document.
    pub fn poll_decoded(&mut self) {
        self.receive();
        let before = self.decoded.len() + self.vectors.len();
        self.release_far();
        self.trim_idle();
        self.trim_active();
        if self.decoded.len() + self.vectors.len() != before {
            self.published = None;
        }
    }

    /// 回收视口外的静态解码缓存。深度回收仅在页面真正隐藏时扩展到视口内。
    /// 返回从此缓存移除的像素字节数，正在绘制的旧快照仍可独立存活。
    /// 重显时调用方须照常用文档快照同步，即使 DisplayList 本身没有变化。
    pub fn trim_cache(&mut self, deep: bool) -> usize {
        let hidden = self.hidden.is_some();
        if hidden && !self.inflight.is_empty() {
            // 隐藏页不发布帧，也要收走工作线程已交回的结果。
            self.receive();
        }
        let drop_visible = deep && hidden;
        if drop_visible && self.inflight.is_empty() && self.pool.is_some() {
            self.lose_thread();
        }
        let mut released = 0;
        self.decoded.retain(|key, frames| {
            if (!drop_visible && self.named.contains(key))
                || frames.frames.len() != 1
                || self.inflight.contains_key(key)
                || !self
                    .sent
                    .get(key)
                    .and_then(|id| self.known.get(id))
                    .is_some_and(|source| source.key == *key && source.decoded)
            {
                return true;
            }
            // 仅删除解码标记。下次 offer 从文档已有的原始字节重建，不产生网络或 DOM 事件。
            self.sent.remove(key);
            self.idle.remove(key);
            self.touched.remove(key);
            released += frames_bytes(frames);
            false
        });
        if released != 0 {
            self.published = None;
        }
        released
    }

    /// 深睡时丢弃可从文档重新取得的画布副本与旧绘制清单，不取消在途解码。
    /// 保留轻量的图片键和动画时钟，以便重显时从原帧继续。
    pub(crate) fn hibernate(&mut self) -> usize {
        let mut released = self.trim_cache(true);
        if self.hidden.is_none() {
            return released;
        }
        self.patched = None;
        self.listed_cache = None;
        if !self.surfaces.is_empty() || !self.vectors.is_empty() {
            released += self
                .surfaces
                .values()
                .map(|image| frames_bytes(image))
                .sum::<usize>();
            self.surfaces = HashMap::new();
            for key in self.vectors.keys() {
                if !self.inflight.contains_key(key) {
                    self.sent.remove(key);
                }
            }
            self.vectors = HashMap::new();
            self.published = None;
        }
        released
    }

    /// Hands `job` to the decoder pool; answers whether it went.
    fn send(&mut self, job: Job) -> bool {
        if self.pool.is_none() && !self.start() {
            return false;
        }
        let (key, version) = (job.key, job.version);
        let Some(pool) = &self.pool else { return false };
        if !pool.push(job) {
            return false;
        }
        self.inflight.insert(key, version);
        // 扩容失败时已有线程仍可排空队列，下一次提交再尝试扩容。
        if pool.needs_worker()
            && let Some(finished) = pool.workers.upgrade()
        {
            self.spawn_decoder(pool, finished);
        }
        true
    }

    /// Forgets the decoding pool and the pictures it had yet to answer, which are asked again.
    fn lose_thread(&mut self) {
        for (key, version) in self.inflight.drain() {
            if self.sent.get(&key) == Some(&version) {
                self.sent.remove(&key);
            }
        }
        if let Some(pool) = self.pool.take() {
            pool.close();
        }
        self.done = None;
        self.woken.store(false, Ordering::Release);
    }

    /// Drops all decoded image pixels, vector/canvas surfaces, and stops the idle decoder thread
    /// when a background tab hibernates; returning to foreground re-syncs from raw document bytes.
    pub fn purge_hidden(&mut self) {
        self.lose_thread();
        self.known.clear();
        self.known.shrink_to_fit();
        self.named.clear();
        self.named_sizes.clear();
        self.sent.clear();
        self.decoded.clear();
        self.decoded.shrink_to_fit();
        self.vectors.clear();
        self.vectors.shrink_to_fit();
        self.surfaces.clear();
        self.surfaces.shrink_to_fit();
        self.clocks.clear();
        self.patched = None;
        self.listed.clear();
        self.listed_cache = None;
        self.idle.clear();
        self.touched.clear();
        self.published = None;
    }

    /// 单张图片只启动一个线程，后续按并发需求扩容，直到原有休眠回收点再释放。
    fn start(&mut self) -> bool {
        let (finished, done) = channel::<Done>();
        let finished = Arc::new(finished);
        let pool = Arc::new(DecodePool::new(&finished));
        if !self.spawn_decoder(&pool, finished) {
            return false;
        }
        self.pool = Some(pool);
        self.done = Some(done);
        true
    }

    fn spawn_decoder(&self, pool: &Arc<DecodePool>, finished: Arc<Sender<Done>>) -> bool {
        let index = Arc::strong_count(&finished) - 1;
        let pool = Arc::clone(pool);
        let waker = self.waker.clone();
        let woken = Arc::clone(&self.woken);
        std::thread::Builder::new()
            .name(format!("verve-image-decoder-{index}"))
            .spawn(move || {
                let mut dirty = false;
                while let Some(job) = pool.pop(&mut dirty) {
                    // A decoder that panics on a picture is that picture's loss, not the page's.
                    let frames = catch_unwind(AssertUnwindSafe(|| still(&job))).unwrap_or(None);
                    let answer = Done {
                        key: job.key,
                        version: job.version,
                        frames,
                    };
                    pool.outstanding.fetch_sub(1, Ordering::Relaxed);
                    if finished.send(answer).is_err() {
                        return;
                    }
                    if let Some(wake) = &waker
                        && !woken.swap(true, Ordering::AcqRel)
                    {
                        wake();
                    }
                }
            })
            .is_ok()
    }

    fn receive(&mut self) {
        // Clear the coalescing flag before draining so any completion arriving concurrently
        // after our last `try_recv()` is guaranteed to trigger a fresh wakeup.
        self.woken.store(false, Ordering::Release);
        loop {
            let Some(done) = &self.done else { return };
            match done.try_recv() {
                Ok(finished) => {
                    // 同一 URL 可能已经换源。旧结果不能把新任务标成已完成，否则会过早停池。
                    if self.inflight.get(&finished.key) == Some(&finished.version) {
                        self.inflight.remove(&finished.key);
                    }
                    self.take(finished);
                }
                Err(TryRecvError::Empty) => return,
                // The pool is gone with jobs unanswered: they are asked again, by a new
                // pool, so the page is not waited on for ever.
                Err(TryRecvError::Disconnected) => {
                    self.lose_thread();
                    return;
                }
            }
        }
    }

    fn take(&mut self, finished: Done) {
        // A picture dropped, or sent again with other bytes, while it was decoding is not wanted.
        if self.sent.get(&finished.key) != Some(&finished.version) {
            return;
        }
        if let Some(source) = self.known.get_mut(&finished.version) {
            source.decoded = finished.frames.is_some();
        }
        if let Some(frames) = finished.frames {
            self.decoded.insert(finished.key, Arc::new(frames));
            self.touched.insert(finished.key, self.clock);
            self.published = None;
            self.trim_active();
        }
    }

    /// What the table holds, for memory telemetry.
    pub fn memory(&self) -> MemoryFields {
        let pixels = |all: &HashMap<ImageKey, Arc<ImageFrames>>| -> u64 {
            all.values()
                .flat_map(|frames| frames.frames.iter())
                .map(|(pixels, _)| pixels.len() as u64)
                .sum()
        };
        vec![
            ("img_decoded", self.decoded.len() as u64),
            ("img_decoded_bytes", pixels(&self.decoded)),
            ("img_vectors", self.vectors.len() as u64),
            (
                "img_vector_bytes",
                self.vectors
                    .values()
                    .map(|vector| vector.source().len() as u64)
                    .sum(),
            ),
            ("img_surfaces", self.surfaces.len() as u64),
            ("img_surface_bytes", pixels(&self.surfaces)),
            ("img_inflight", self.inflight.len() as u64),
        ]
    }

    /// How many pictures the decoder has yet to answer.
    pub fn pending(&self) -> usize {
        self.inflight.len()
    }

    /// The table of what is decoded, and whether it is not the one last given.
    pub fn table(&mut self) -> (Arc<ImageTable>, bool) {
        let changed = self.published.is_none();
        let table = self.published.get_or_insert_with(|| {
            let mut pictures = self.decoded.clone();
            pictures.extend(self.surfaces.iter().map(|(key, s)| (*key, Arc::clone(s))));
            Arc::new(ImageTable::new(pictures).with_vectors(self.vectors.clone()))
        });
        (Arc::clone(table), changed)
    }
}

/// The frames of the animated pictures the list names, written into it, and whether that is not
/// the list handed out last. `base` is the list the layout made.
struct Patched {
    base: u64,
    frames: HashMap<ImageKey, u32>,
    list: Arc<DisplayList>,
}

impl PageImages {
    /// The list to show at `now`: `base` with the frame of every animated picture in it set to
    /// the one that is on show, and whether it is another list than the last one handed out.
    pub fn animate(&mut self, base: &Arc<DisplayList>, now: Instant) -> (Arc<DisplayList>, bool) {
        let now = self.hidden.unwrap_or(now);
        let mut frames = HashMap::new();
        let table = &self.decoded;
        let named = &self.named;
        let listed = &self.listed;
        self.clocks.retain(|key, _| listed.contains(key));
        for key in named {
            let Some(picture) = table.get(key).filter(|p| p.frames.len() > 1) else {
                continue;
            };
            let start = *self.clocks.entry(*key).or_insert(now);
            frames.insert(*key, frame_at(picture, now - start).0);
        }
        if frames.is_empty() {
            let was = self.patched.take().is_some();
            return (Arc::clone(base), was);
        }
        if let Some(last) = &self.patched
            && last.base == base.revision
            && last.frames == frames
        {
            return (Arc::clone(&last.list), false);
        }
        let list = Arc::new(base.with_frames(&frames));
        self.patched = Some(Patched {
            base: base.revision,
            frames,
            list: Arc::clone(&list),
        });
        (list, true)
    }

    /// The window is not drawn (`hidden`) or is again: the animations do not move while it is
    /// not, and go on from the frame they stopped on.
    pub fn set_hidden(&mut self, hidden: bool, now: Instant) {
        match (hidden, self.hidden) {
            (true, None) => self.hidden = Some(now),
            (false, Some(since)) => {
                for start in self.clocks.values_mut() {
                    *start += now - since;
                }
                self.hidden = None;
            }
            _ => {}
        }
    }

    /// How long until an animated picture on show changes its frame; nothing while the window is
    /// not drawn.
    pub fn next_frame(&self, now: Instant) -> Option<Duration> {
        if self.hidden.is_some() {
            return None;
        }
        self.clocks
            .iter()
            .filter(|(key, _)| self.named.contains(key))
            .filter_map(|(key, start)| {
                let picture = self.decoded.get(key)?;
                frame_at(picture, now - *start).1
            })
            .min()
    }
}

/// Precomputed 24-bit fixed-point reciprocal `ceil((255 << 24) / a)` for `a in 1..=254`,
/// matching `((c * 255 + a / 2) / a).min(255)` bit-for-bit across all 65,024 `(c, a)` pairs
/// without hardware integer division.
const UNPREMUL_SCALE_24: [u64; 256] = {
    let mut table = [0u64; 256];
    let mut a = 1usize;
    while a < 255 {
        let au = a as u64;
        table[a] = (255u64 << 24).div_ceil(au);
        a += 1;
    }
    table
};

/// The pixels of a canvas as the shell draws them: straight-alpha BGRA in a single pass.
fn surface(frame: &CanvasFrame) -> ImageFrames {
    let src = &frame.pixels;
    // repeat_n 的长度精确，标准库直接分配目标 Arc，省去 Vec 转 Arc 的整帧副本。
    let mut pixels: Arc<[u8]> = std::iter::repeat_n(0u8, src.len() & !3).collect();
    let output = Arc::get_mut(&mut pixels).expect("new canvas pixels are unique");
    for (px, dst) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(output.as_chunks_mut::<4>().0)
    {
        let a = px[3];
        if a == 255 {
            dst[0] = px[2];
            dst[1] = px[1];
            dst[2] = px[0];
            dst[3] = 255;
        } else if a != 0 {
            let scale = UNPREMUL_SCALE_24[usize::from(a)];
            dst[0] = (((u64::from(px[2]) * scale + (1 << 23)) >> 24).min(255)) as u8;
            dst[1] = (((u64::from(px[1]) * scale + (1 << 23)) >> 24).min(255)) as u8;
            dst[2] = (((u64::from(px[0]) * scale + (1 << 23)) >> 24).min(255)) as u8;
            dst[3] = a;
        }
    }
    ImageFrames {
        width: frame.width,
        height: frame.height,
        frames: vec![(pixels, Duration::ZERO)],
        loops: 1,
    }
}

fn frames_bytes(frames: &ImageFrames) -> usize {
    frames.frames.iter().map(|(bytes, _)| bytes.len()).sum()
}

fn needs_resolution_upgrade(frames: &ImageFrames, natural: (u32, u32), target: (u32, u32)) -> bool {
    if frames.frames.len() > 1 || target.0 == 0 || target.1 == 0 {
        return false;
    }
    let want_w = target.0.min(natural.0);
    let want_h = target.1.min(natural.1);
    (want_w > frames.width && want_w * 2 > frames.width * 3)
        || (want_h > frames.height && want_h * 2 > frames.height * 3)
}

fn track_image_size(
    named: &mut HashSet<ImageKey>,
    sizes: &mut HashMap<ImageKey, (u32, u32)>,
    key: ImageKey,
    draw: (u32, u32),
) {
    named.insert(key);
    sizes
        .entry(key)
        .and_modify(|cur| {
            if cur.0 == 0 || draw.0 == 0 {
                *cur = (0, 0);
            } else {
                cur.0 = cur.0.max(draw.0);
                cur.1 = cur.1.max(draw.1);
            }
        })
        .or_insert(draw);
}

fn placed_rect(bounds: Rect, shift: [f32; 2], transform: Option<[f32; 6]>) -> Rect {
    let at = Rect::new(
        bounds.x - shift[0],
        bounds.y - shift[1],
        bounds.width,
        bounds.height,
    );
    transform.map_or(at, |m| map_rect(at, m))
}

/// The keys of the pictures `list` draws near the window, along with each key's largest target
/// CSS-pixel draw size (`(0, 0)` when viewport culling is disabled or size is unconstrained).
fn names_and_sizes_in(
    list: &DisplayList,
    viewport: (f32, f32),
) -> (HashSet<ImageKey>, HashMap<ImageKey, (u32, u32)>) {
    let mut named = HashSet::new();
    let mut sizes: HashMap<ImageKey, (u32, u32)> = HashMap::new();
    let near = (viewport.0 > 0. && viewport.1 > 0.).then(|| {
        Rect::new(
            -viewport.0 * 0.25,
            -viewport.1 * 0.5,
            viewport.0 * 1.5,
            viewport.1 * 2.,
        )
    });
    let (placed_items, masks) = list.placed_for_images(near);
    for placed in placed_items {
        match placed.item {
            PaintItem::Image { image, bounds, .. } => {
                let at = placed_rect(*bounds, placed.shift, placed.transform);
                if near.is_none_or(|near| near.intersection(&at).is_some()) {
                    let draw = near.map_or((0, 0), |_| {
                        (
                            at.width.ceil().max(1.) as u32,
                            at.height.ceil().max(1.) as u32,
                        )
                    });
                    track_image_size(&mut named, &mut sizes, *image, draw);
                }
            }
            PaintItem::Box(item) => {
                let at = placed_rect(item.bounds, placed.shift, placed.transform);
                if near.is_some_and(|near| near.intersection(&at).is_none()) {
                    continue;
                }
                for fill in item.extra_fills() {
                    if let Fill::Picture {
                        image, area, tile, ..
                    } = fill
                    {
                        let draw = near.map_or((0, 0), |_| {
                            (
                                tile.width.max(area.width).ceil().max(1.) as u32,
                                tile.height.max(area.height).ceil().max(1.) as u32,
                            )
                        });
                        track_image_size(&mut named, &mut sizes, *image, draw);
                    }
                }
            }
            _ => {}
        }
    }
    for mask in masks {
        let at = placed_rect(mask.item.bounds, mask.shift, None);
        if near.is_none_or(|near| near.intersection(&at).is_some()) {
            for key in mask
                .item
                .layers
                .iter()
                .flat_map(|layer| &layer.fills)
                .filter_map(picture_of)
            {
                track_image_size(&mut named, &mut sizes, key, (0, 0));
            }
        }
    }
    (named, sizes)
}

#[cfg(test)]
fn names_in(list: &DisplayList, viewport: (f32, f32)) -> HashSet<ImageKey> {
    names_and_sizes_in(list, viewport).0
}

fn map_rect(r: Rect, m: [f32; 6]) -> Rect {
    let corners = [
        (r.x, r.y),
        (r.x + r.width, r.y),
        (r.x, r.y + r.height),
        (r.x + r.width, r.y + r.height),
    ];
    let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
    let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (x, y) in corners {
        let tx = m[0] * x + m[2] * y + m[4];
        let ty = m[1] * x + m[3] * y + m[5];
        min_x = min_x.min(tx);
        min_y = min_y.min(ty);
        max_x = max_x.max(tx);
        max_y = max_y.max(ty);
    }
    Rect::new(
        min_x,
        min_y,
        (max_x - min_x).max(0.),
        (max_y - min_y).max(0.),
    )
}

fn picture_of(fill: &Fill) -> Option<ImageKey> {
    match fill {
        Fill::Picture { image, .. } => Some(*image),
        _ => None,
    }
}

/// Minimum source pixel count (`512x512` = 1 MiB BGRA) before CPU downsampling runs; smaller
/// thumbnails and avatars skip CPU `Triangle` resize (~40% decode savings) and let the GPU filter.
const MIN_DOWNSAMPLE_PIXELS: u64 = 512 * 512;

/// Computes an aspect-preserving target size when an image is significantly larger (>2x pixels)
/// than its rendered target box (preserving coverage for `object-fit: cover`), or `None` when
/// keeping native resolution.
fn downsample_target(natural: (u32, u32), max_draw: (u32, u32)) -> Option<(u32, u32)> {
    let (nw, nh) = natural;
    let (mw, mh) = max_draw;
    if nw == 0 || nh == 0 || mw == 0 || mh == 0 {
        return None;
    }
    let src_px = u64::from(nw) * u64::from(nh);
    if src_px <= MIN_DOWNSAMPLE_PIXELS {
        return None;
    }
    let scale = (mw as f32 / nw as f32).max(mh as f32 / nh as f32);
    if scale >= 0.7 {
        return None;
    }
    let tw = ((nw as f32) * scale).round().clamp(1., nw as f32) as u32;
    let th = ((nh as f32) * scale).round().clamp(1., nh as f32) as u32;
    let dst_px = u64::from(tw) * u64::from(th);
    (dst_px * 2 <= src_px).then_some((tw, th))
}

/// The picture of `job` as the shell draws it: straight-alpha BGRA.
fn still(job: &Job) -> Option<ImageFrames> {
    if u64::from(job.natural.0) * u64::from(job.natural.1) > MOST_PIXELS {
        return None;
    }
    let trace_on = verve_dom::img_trace::enabled();
    let t_start = trace_on.then(Instant::now);
    let wait_ms = job
        .enqueued_at
        .map_or(0.0, |q| q.elapsed().as_secs_f64() * 1000.0);
    if let Some(frames) = animated(&job.bytes) {
        if let Some(t) = t_start {
            verve_dom::img_trace::log(
                "DECODE",
                format_args!(
                    "anim=1 wait_ms={wait_ms:.1} total_ms={:.1} frames={} out={}x{} kb={:.1}",
                    t.elapsed().as_secs_f64() * 1000.0,
                    frames.frames.len(),
                    frames.width,
                    frames.height,
                    job.bytes.len() as f64 / 1024.0,
                ),
            );
        }
        return Some(frames);
    }
    let t_dec = trace_on.then(Instant::now);
    let (mut width, mut height, mut pixels) =
        decode_straight_rgba(&job.bytes, job.mime.as_deref()).ok()?;
    let dec_ms = t_dec.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if pixels.len() != expected {
        return None;
    }
    let nat = (width, height);
    let t_res = trace_on.then(Instant::now);
    if let Some((tw, th)) = downsample_target((width, height), job.max_draw) {
        let buf = image::RgbaImage::from_raw(width, height, pixels)?;
        let resized = image::imageops::resize(&buf, tw, th, image::imageops::FilterType::Triangle);
        width = tw;
        height = th;
        pixels = resized.into_raw();
    }
    let res_ms = t_res.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
    let t_swap = trace_on.then(Instant::now);
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    if let Some(t) = t_start {
        let swap_ms = t_swap.map_or(0.0, |ts| ts.elapsed().as_secs_f64() * 1000.0);
        verve_dom::img_trace::log(
            "DECODE",
            format_args!(
                "anim=0 wait_ms={wait_ms:.1} dec_ms={dec_ms:.1} resize_ms={res_ms:.1} swap_ms={swap_ms:.1} total_ms={:.1} nat={}x{} max={}x{} out={}x{} kb={:.1} mime={}",
                t.elapsed().as_secs_f64() * 1000.0,
                nat.0,
                nat.1,
                job.max_draw.0,
                job.max_draw.1,
                width,
                height,
                job.bytes.len() as f64 / 1024.0,
                job.mime.as_deref().unwrap_or("-"),
            ),
        );
    }
    Some(ImageFrames {
        width,
        height,
        frames: vec![(Arc::from(pixels), Duration::ZERO)],
        loops: 1,
    })
}

#[cfg(test)]
mod tests;
