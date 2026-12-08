//! The pictures of a page, decoded.
//!
//! The document keeps the bytes of every image the page loaded (`Snapshot::images`). The shell
//! draws decoded pixels, so each address the display list names is handed to one decoding thread
//! (never a thread an image) and the result comes back to the page's thread, which publishes the
//! lot as an [`ImageTable`]. An address the list stops naming, or the document no longer holds,
//! leaves the table. The decoder wakes the page when it has finished a picture.

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use verve_dom::canvas::{CanvasFrame, ImageBytes, decode, is_svg, unpremultiply};
use verve_dom::{NodeId, Rect};
use verve_layout::{
    DisplayList, Fill, ImageFrames, ImageKey, ImageTable, PaintItem, PaintItems, canvas_key,
    key_for_url,
};

use crate::MemoryFields;
use crate::frames::{animated, frame_at};

/// Pictures with more pixels than this are not decoded: their pixels alone would take 256 MiB
/// of RAM as BGRA.
const MOST_PIXELS: u64 = 64 << 20;

/// How long the list is still before the pictures far from the window are let go of.
const RELEASE_AFTER: Duration = Duration::from_secs(1);

/// How many bytes of decoded pixels are kept for pictures the display list does not name now
/// (hidden, or swapped by a `:hover`), so that showing them again is not blank. The least
/// recently named go first.
const IDLE_BUDGET: usize = 12 << 20;

/// Hard upper bound on all currently decoded bitmap pixels in one page, evicted LRU when exceeded.
const ACTIVE_BUDGET: usize = 64 << 20;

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
}

/// Decodes a page's pictures off the page's thread and keeps the table of what came back.
pub struct PageImages {
    jobs: Option<Sender<Job>>,
    done: Option<Receiver<Done>>,
    waker: Option<verve::Waker>,
    known: HashMap<usize, Known>,
    /// The keys the display list names near the viewport.
    named: HashSet<ImageKey>,
    /// Largest target CSS-pixel draw size observed per near-viewport key (`(0, 0)` = unscaled).
    named_sizes: HashMap<ImageKey, (u32, u32)>,
    /// Window device scale factor used when downsampling oversized bitmaps on decode.
    scale: f32,
    /// The bytes each key was handed to the decoder for, decoded or not.
    sent: HashMap<ImageKey, usize>,
    inflight: HashSet<ImageKey>,
    decoded: HashMap<ImageKey, Arc<ImageFrames>>,
    /// The SVG pictures the document holds, as text for the shell to draw at its own scale.
    vectors: HashMap<ImageKey, Arc<[u8]>>,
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
    /// Cached full-list image keys for the last `PaintItems` allocation: a scroll changes a
    /// `DisplayList` without changing its items, so full-page image scanning happens once per paint.
    listed_cache: Option<(PaintItems, HashSet<ImageKey>)>,
    /// When (by `clock`) each decoded key stopped being named.
    idle: HashMap<ImageKey, u64>,
    /// Last `clock` each decoded key was actively named (for `ACTIVE_BUDGET` LRU eviction).
    touched: HashMap<ImageKey, u64>,
    clock: u64,
    published: Arc<ImageTable>,
    changed: bool,
}

impl Default for PageImages {
    fn default() -> Self {
        Self::new()
    }
}

impl PageImages {
    pub fn new() -> Self {
        Self {
            jobs: None,
            done: None,
            waker: None,
            known: HashMap::new(),
            named: HashSet::new(),
            named_sizes: HashMap::new(),
            scale: 1.,
            sent: HashMap::new(),
            inflight: HashSet::new(),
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
            published: Arc::new(ImageTable::default()),
            changed: false,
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
            let has_pictures = self
                .listed_cache
                .as_ref()
                .is_some_and(|(_, keys)| !keys.is_empty());
            if has_pictures {
                let (named, sizes) = names_and_sizes_in(list, viewport);
                self.named = named;
                self.named_sizes = sizes;
                if let Some((_, keys)) = &self.listed_cache {
                    self.listed.clone_from(keys);
                }
            } else {
                self.named.clear();
                self.named_sizes.clear();
                self.listed.clear();
            }
            self.list_changed = Instant::now();
        }
        self.sync_surfaces(canvases);
        self.receive();
        let keys = self.offer(held);
        self.forget_unheld(&keys);
    }

    /// Hands the decoder the pictures of `held` that a list names and it has not seen, and the
    /// shell the drawings; forgets what the document no longer holds and answers the keys of what
    /// it does.
    fn offer(&mut self, held: &HashMap<String, ImageBytes>) -> HashSet<ImageKey> {
        let mut live = HashSet::with_capacity(held.len());
        let mut keys = HashSet::with_capacity(held.len());
        for (url, image) in held {
            let version = Arc::as_ptr(&image.bytes).cast::<u8>() as usize;
            live.insert(version);
            let known = self.known.entry(version).or_insert_with(|| Known {
                key: key_for_url(url),
                _bytes: Arc::clone(&image.bytes),
            });
            let key = known.key;
            keys.insert(key);
            let target_draw = self.target_draw_size(key);
            let needs_upgrade = !self.inflight.contains(&key)
                && self.decoded.get(&key).is_some_and(|frames| {
                    needs_resolution_upgrade(frames, image.natural, target_draw)
                });
            let not_sent = self.sent.get(&key) != Some(&version);
            if self.named.contains(&key) && not_sent && is_svg(&image.bytes) {
                // A drawing is rasterised by the shell, at the size it draws it.
                self.vectors.insert(key, Arc::clone(&image.bytes));
                self.sent.insert(key, version);
                self.changed = true;
            } else if self.named.contains(&key) && (not_sent || needs_upgrade) {
                let job = Job {
                    key,
                    version,
                    mime: image.mime.clone(),
                    bytes: Arc::clone(&image.bytes),
                    natural: image.natural,
                    max_draw: target_draw,
                };
                if self.send(job) {
                    self.sent.insert(key, version);
                }
            }
        }
        self.known.retain(|version, _| live.contains(version));
        keys
    }

    /// Drops what the document no longer holds, as far as `keys` say.
    fn forget_unheld(&mut self, keys: &HashSet<ImageKey>) {
        // What the document no longer holds goes; what it holds but nothing names stays, within
        // a budget, for the next time a list names it.
        self.sent.retain(|key, _| keys.contains(key));
        let before = self.decoded.len() + self.vectors.len();
        self.decoded.retain(|key, _| keys.contains(key));
        self.vectors.retain(|key, _| keys.contains(key));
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
        self.changed |= self.decoded.len() + self.vectors.len() != before;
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
        let mut keys = HashSet::new();
        for item in list.items.iter() {
            match item {
                PaintItem::Image { image, .. } => {
                    keys.insert(*image);
                }
                PaintItem::Box(item) => {
                    keys.extend(item.background.iter().filter_map(picture_of));
                }
                PaintItem::PushMask(mask) => {
                    for layer in &mask.layers {
                        keys.extend(layer.fills.iter().filter_map(picture_of));
                    }
                }
                _ => {}
            }
        }
        self.listed_cache = Some((list.items.clone(), keys));
    }

    /// Whether the items of `list` draw a picture, looked at once for the same items.
    #[cfg(test)]
    fn draws_pictures(&mut self, list: &DisplayList) -> bool {
        self.refresh_listed_cache(list);
        self.listed_cache
            .as_ref()
            .is_some_and(|(_, keys)| !keys.is_empty())
    }

    /// Gives the table the pixels of the canvases the list names, at the generation it names, and
    /// lets go of every other generation.
    fn sync_surfaces(&mut self, canvases: &HashMap<NodeId, CanvasFrame>) {
        let mut live = HashSet::new();
        for (node, frame) in canvases {
            let key = canvas_key(*node, frame.generation);
            if !self.named.contains(&key) {
                continue;
            }
            live.insert(key);
            if let std::collections::hash_map::Entry::Vacant(slot) = self.surfaces.entry(key) {
                slot.insert(Arc::new(surface(frame)));
                self.changed = true;
            }
        }
        let before = self.surfaces.len();
        self.surfaces.retain(|key, _| live.contains(key));
        self.changed |= self.surfaces.len() != before;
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
        for key in far {
            self.decoded.remove(&key);
            self.sent.remove(&key);
            self.idle.remove(&key);
            self.touched.remove(&key);
            self.changed = true;
        }
        let far_vectors: Vec<ImageKey> = self
            .vectors
            .keys()
            .filter(|key| self.listed.contains(key) && !self.named.contains(key))
            .copied()
            .collect();
        for key in far_vectors {
            self.vectors.remove(&key);
            self.sent.remove(&key);
            self.changed = true;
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
        while held > IDLE_BUDGET {
            let Some((&oldest, _)) = self.idle.iter().min_by_key(|(_, since)| **since) else {
                return;
            };
            self.idle.remove(&oldest);
            self.sent.remove(&oldest);
            self.touched.remove(&oldest);
            if let Some(frames) = self.decoded.remove(&oldest) {
                held = held.saturating_sub(frames_bytes(&frames));
            }
        }
    }

    /// Enforces [`ACTIVE_BUDGET`] across all decoded bitmaps, evicting least-recently-named first.
    fn trim_active(&mut self) {
        let mut held: usize = self.decoded.values().map(|f| frames_bytes(f)).sum();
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
                self.changed = true;
            }
        }
    }

    /// Hands `job` to the decoder; answers whether it went.
    fn send(&mut self, job: Job) -> bool {
        if self.jobs.is_none() && !self.start() {
            return false;
        }
        let key = job.key;
        let sent = self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(job).is_ok());
        if sent {
            self.inflight.insert(key);
        }
        sent
    }

    /// Forgets the decoding thread and the pictures it had yet to answer, which are asked again.
    fn lose_thread(&mut self) {
        for key in self.inflight.drain() {
            self.sent.remove(&key);
        }
        self.jobs = None;
        self.done = None;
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
        self.published = Arc::new(ImageTable::default());
        self.changed = true;
    }

    /// Starts the decoding thread; answers whether there is one.
    fn start(&mut self) -> bool {
        let (jobs, queue) = channel::<Job>();
        let (finished, done) = channel::<Done>();
        let waker = self.waker.clone();
        let started = std::thread::Builder::new()
            .name("verve-image-decoder".into())
            .spawn(move || {
                while let Ok(mut job) = queue.recv() {
                    loop {
                        // A decoder that panics on a picture is that picture's loss, not the page's.
                        let frames = catch_unwind(AssertUnwindSafe(|| still(&job))).unwrap_or(None);
                        let answer = Done {
                            key: job.key,
                            version: job.version,
                            frames,
                        };
                        if finished.send(answer).is_err() {
                            return;
                        }
                        if let Some(wake) = &waker {
                            wake();
                        }
                        match queue.try_recv() {
                            Ok(next) => job = next,
                            Err(TryRecvError::Empty) => {
                                crate::allocator::purge();
                                break;
                            }
                            Err(TryRecvError::Disconnected) => return,
                        }
                    }
                }
            });
        if started.is_ok() {
            self.jobs = Some(jobs);
            self.done = Some(done);
        }
        started.is_ok()
    }

    fn receive(&mut self) {
        loop {
            let Some(done) = &self.done else { return };
            match done.try_recv() {
                Ok(finished) => {
                    self.inflight.remove(&finished.key);
                    self.take(finished);
                }
                Err(TryRecvError::Empty) => return,
                // The thread is gone with jobs unanswered: they are asked again, by a new
                // thread, so the page is not waited on for ever.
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
        if let Some(frames) = finished.frames {
            self.decoded.insert(finished.key, Arc::new(frames));
            self.touched.insert(finished.key, self.clock);
            self.changed = true;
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
                self.vectors.values().map(|text| text.len() as u64).sum(),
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
        let changed = std::mem::take(&mut self.changed);
        if changed {
            let mut pictures = self.decoded.clone();
            pictures.extend(self.surfaces.iter().map(|(key, s)| (*key, Arc::clone(s))));
            self.published = Arc::new(ImageTable::new(pictures).with_vectors(self.vectors.clone()));
        }
        (Arc::clone(&self.published), changed)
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

/// The pixels of a canvas as the shell draws them: straight-alpha BGRA in a single pass.
fn surface(frame: &CanvasFrame) -> ImageFrames {
    let src = &frame.pixels;
    let mut pixels = Vec::with_capacity(src.len());
    for px in src.chunks_exact(4) {
        let a = px[3];
        if a == 255 {
            pixels.extend_from_slice(&[px[2], px[1], px[0], 255]);
        } else if a == 0 {
            pixels.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            let alpha = u32::from(a);
            let half = alpha / 2;
            let b = ((u32::from(px[2]) * 255 + half) / alpha).min(255) as u8;
            let g = ((u32::from(px[1]) * 255 + half) / alpha).min(255) as u8;
            let r = ((u32::from(px[0]) * 255 + half) / alpha).min(255) as u8;
            pixels.extend_from_slice(&[b, g, r, a]);
        }
    }
    ImageFrames {
        width: frame.width,
        height: frame.height,
        frames: vec![(Arc::from(pixels), Duration::ZERO)],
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
    let (placed_items, masks) = list.placed_masked(&|_| None, near);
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
                for fill in &item.background {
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

/// Computes an aspect-preserving target size when an image is significantly larger (>2x pixels)
/// than its rendered target box (preserving coverage for `object-fit: cover`), or `None` when
/// keeping native resolution.
fn downsample_target(natural: (u32, u32), max_draw: (u32, u32)) -> Option<(u32, u32)> {
    let (nw, nh) = natural;
    let (mw, mh) = max_draw;
    if nw == 0 || nh == 0 || mw == 0 || mh == 0 {
        return None;
    }
    let scale = (mw as f32 / nw as f32).max(mh as f32 / nh as f32);
    if scale >= 0.7 {
        return None;
    }
    let tw = ((nw as f32) * scale).round().clamp(1., nw as f32) as u32;
    let th = ((nh as f32) * scale).round().clamp(1., nh as f32) as u32;
    let src_px = u64::from(nw) * u64::from(nh);
    let dst_px = u64::from(tw) * u64::from(th);
    (dst_px * 2 <= src_px).then_some((tw, th))
}

/// The picture of `job` as the shell draws it: straight-alpha BGRA.
fn still(job: &Job) -> Option<ImageFrames> {
    if u64::from(job.natural.0) * u64::from(job.natural.1) > MOST_PIXELS {
        return None;
    }
    if let Some(frames) = animated(&job.bytes) {
        return Some(frames);
    }
    let image = decode(&job.bytes, job.mime.as_deref()).ok()?;
    let mut pixels = image.pixels.to_vec();
    unpremultiply(&mut pixels);
    let (mut width, mut height) = (image.width, image.height);
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if pixels.len() != expected {
        return None;
    }
    if let Some((tw, th)) = downsample_target((width, height), job.max_draw) {
        let buf = image::RgbaImage::from_raw(width, height, pixels)?;
        let resized = image::imageops::resize(&buf, tw, th, image::imageops::FilterType::Triangle);
        width = tw;
        height = th;
        pixels = resized.into_raw();
    }
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(ImageFrames {
        width,
        height,
        frames: vec![(Arc::from(pixels), Duration::ZERO)],
        loops: 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240,
        31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    fn held(url: &str, bytes: &[u8]) -> HashMap<String, ImageBytes> {
        let image = ImageBytes {
            mime: Some("image/png".into()),
            bytes: Arc::from(bytes),
            natural: (1, 1),
        };
        HashMap::from([(url.to_owned(), image)])
    }

    fn list_naming(urls: &[&str]) -> DisplayList {
        DisplayList {
            revision: 1,
            items: urls
                .iter()
                .map(|url| PaintItem::Image {
                    node: 1,
                    bounds: verve_dom::Rect::new(0., 0., 1., 1.),
                    clip: verve_dom::Rect::new(0., 0., 1., 1.),
                    image: key_for_url(url),
                    fit: verve_layout::ObjectFit::Fill,
                    frame: 0,
                })
                .collect::<Vec<_>>()
                .into(),
            rasters: Default::default(),
            vectors: Default::default(),
            root: None,
            ..DisplayList::default()
        }
    }

    fn settle(images: &mut PageImages, page: &HashMap<String, ImageBytes>, list: &DisplayList) {
        images.sync(page, &HashMap::new(), (Some(list), (0., 0.)));
        for _ in 0..500 {
            if images.pending() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            images.sync(page, &HashMap::new(), (None, (0., 0.)));
        }
    }

    #[test]
    fn a_picture_is_decoded_to_bgra_on_the_decoder_and_leaves_with_its_address() {
        let mut images = PageImages::new();
        let page = held("http://h/red.png", RED);
        settle(&mut images, &page, &list_naming(&["http://h/red.png"]));
        let (table, changed) = images.table();
        assert!(changed);
        let frames = table.get(key_for_url("http://h/red.png")).expect("decoded");
        assert_eq!((frames.width, frames.height), (1, 1));
        assert_eq!(&*frames.frames[0].0, &[0, 0, 255, 255]);
        assert!(!images.table().1);
        images.sync(&HashMap::new(), &HashMap::new(), (None, (0., 0.)));
        let (table, changed) = images.table();
        assert!(changed && table.is_empty());
    }

    #[test]
    fn only_the_pictures_the_list_names_are_decoded_and_kept() {
        let mut images = PageImages::new();
        let mut page = held("http://h/red.png", RED);
        page.extend(held("http://h/unused.png", RED));
        settle(&mut images, &page, &list_naming(&["http://h/red.png"]));
        let (table, _) = images.table();
        assert_eq!(table.len(), 1);
        assert!(table.get(key_for_url("http://h/unused.png")).is_none());
        images.sync(&page, &HashMap::new(), (Some(&list_naming(&[])), (0., 0.)));
        assert_eq!(images.table().0.len(), 1);
        images.sync(
            &page,
            &HashMap::new(),
            (Some(&list_naming(&["http://h/red.png"])), (0., 0.)),
        );
        assert_eq!(images.pending(), 0);
        assert_eq!(images.table().0.len(), 1);
        images.sync(&HashMap::new(), &HashMap::new(), (None, (0., 0.)));
        assert!(images.table().0.is_empty());
    }

    #[test]
    fn a_picture_hidden_and_shown_again_is_not_blank() {
        let mut images = PageImages::new();
        let page = held("http://h/a.png", RED);
        settle(&mut images, &page, &list_naming(&["http://h/a.png"]));
        images.table();
        images.sync(&page, &HashMap::new(), (Some(&list_naming(&[])), (0., 0.)));
        let (table, changed) = images.table();
        assert!(!changed && table.len() == 1);
        images.sync(
            &page,
            &HashMap::new(),
            (Some(&list_naming(&["http://h/a.png"])), (0., 0.)),
        );
        assert_eq!(images.pending(), 0);
        assert_eq!(images.table().0.len(), 1);
        images.sync(&HashMap::new(), &HashMap::new(), (None, (0., 0.)));
        assert!(images.table().0.is_empty());
    }

    #[test]
    fn a_dead_decoder_does_not_keep_the_page_waiting() {
        let mut images = PageImages::new();
        let page = held("http://h/a.png", RED);
        let key = key_for_url("http://h/a.png");
        let (dead, done) = channel::<Done>();
        drop(dead);
        images.done = Some(done);
        images.inflight.insert(key);
        images.sent.insert(key, 1);
        images.sync(
            &page,
            &HashMap::new(),
            (Some(&list_naming(&["http://h/a.png"])), (0., 0.)),
        );
        settle(&mut images, &page, &list_naming(&["http://h/a.png"]));
        assert_eq!(images.pending(), 0);
        assert_eq!(images.table().0.len(), 1);
    }

    #[test]
    fn new_bytes_under_the_same_address_are_decoded_again() {
        let mut images = PageImages::new();
        let list = list_naming(&["http://h/a.png"]);
        settle(&mut images, &held("http://h/a.png", RED), &list);
        let first = images.table().0;
        let again = held("http://h/a.png", RED);
        settle(&mut images, &again, &list);
        let (second, changed) = images.table();
        assert!(changed && !Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn a_picture_over_the_pixel_budget_is_not_decoded() {
        let mut images = PageImages::new();
        let mut page = held("http://h/huge.png", RED);
        page.get_mut("http://h/huge.png")
            .expect("huge entry")
            .natural = (1 << 14, 1 << 14);
        settle(&mut images, &page, &list_naming(&["http://h/huge.png"]));
        assert!(images.table().0.is_empty());
        assert_eq!(images.pending(), 0);
    }

    #[test]
    fn bytes_that_do_not_decode_make_no_picture() {
        let mut images = PageImages::new();
        let page = held("http://h/bad.png", b"not a picture");
        settle(&mut images, &page, &list_naming(&["http://h/bad.png"]));
        assert!(images.table().0.is_empty());
    }

    #[test]
    fn only_the_pictures_within_a_viewport_of_the_window_are_named() {
        let mut list = list_naming(&["http://h/near.png", "http://h/far.png"]);
        list.items.mutate_at(1, |item| {
            if let PaintItem::Image { bounds, .. } = item {
                *bounds = verve_dom::Rect::new(0., 10_000., 1., 1.);
            }
        });
        let named = names_in(&list, (100., 100.));
        assert!(named.contains(&key_for_url("http://h/near.png")));
        assert!(!named.contains(&key_for_url("http://h/far.png")));
        assert_eq!(names_in(&list, (0., 0.)).len(), 2);
    }

    #[test]
    fn the_picture_of_a_mask_is_named_and_decoded_with_the_box_it_masks() {
        let key = key_for_url("http://h/mask.png");
        let layer = verve_layout::MaskLayer {
            fills: vec![Fill::Picture {
                image: key,
                area: verve_dom::Rect::new(0., 0., 1., 1.),
                tile: verve_dom::Rect::new(0., 0., 1., 1.),
                step: [1., 1.],
                count: [1, 1],
                frame: 0,
                fixed: false,
            }],
            composite: verve_layout::Composite::Add,
            luminance: false,
        };
        let list = DisplayList {
            revision: 1,
            items: vec![
                PaintItem::PushMask(Arc::new(verve_layout::MaskItem {
                    bounds: verve_dom::Rect::new(0., 0., 1., 1.),
                    scrolls: Vec::new(),
                    layers: vec![layer],
                    clip_shape: None,
                })),
                PaintItem::PopMask,
            ]
            .into(),
            ..DisplayList::default()
        };
        assert!(names_in(&list, (0., 0.)).contains(&key));
        assert!(names_in(&list, (100., 100.)).contains(&key));
        let mut images = PageImages::new();
        assert!(images.draws_pictures(&list));
        let page = held("http://h/mask.png", RED);
        settle(&mut images, &page, &list);
        assert!(images.table().0.get(key).is_some());
    }

    #[test]
    fn an_animation_stands_still_while_the_window_is_not_drawn_and_goes_on_after() {
        let mut images = PageImages::new();
        let key = ImageKey(1);
        let frame = |ms| (Arc::<[u8]>::from(vec![0u8; 4]), Duration::from_millis(ms));
        images.decoded.insert(
            key,
            Arc::new(ImageFrames {
                width: 1,
                height: 1,
                frames: vec![frame(100), frame(100)],
                loops: 0,
            }),
        );
        let start = Instant::now();
        images.clocks.insert(key, start);
        images.named.insert(key);
        assert!(images.next_frame(start).is_some());
        images.set_hidden(true, start + Duration::from_millis(50));
        assert!(images.next_frame(start + Duration::from_secs(9)).is_none());
        let later = start + Duration::from_secs(9);
        images.set_hidden(false, later);
        assert_eq!(images.next_frame(later), Some(Duration::from_millis(50)));
    }

    #[test]
    fn pictures_far_from_the_window_are_let_go_of_once_the_list_is_still() {
        let mut images = PageImages::new();
        let page = held("http://h/far.png", RED);
        let mut list = list_naming(&["http://h/far.png"]);
        settle(&mut images, &page, &list);
        assert_eq!(images.table().0.len(), 1);
        list.items.mutate_at(0, |item| {
            if let PaintItem::Image { bounds, .. } = item {
                *bounds = verve_dom::Rect::new(0., 10_000., 1., 1.);
            }
        });
        images.sync(&page, &HashMap::new(), (Some(&list), (100., 100.)));
        assert_eq!(images.table().0.len(), 1);
        assert!(images.next_release().is_some());
        images.list_changed = Instant::now() - RELEASE_AFTER;
        images.sync(&page, &HashMap::new(), (None, (100., 100.)));
        let (table, changed) = images.table();
        assert!(changed && table.is_empty());
        assert!(images.next_release().is_none());
    }

    #[test]
    fn downsample_target_scales_oversized_bitmaps_and_keeps_small_ones() {
        assert_eq!(downsample_target((1200, 800), (300, 200)), Some((300, 200)));
        // `object-fit: cover` protection: use the larger axis scale so neither axis blurs.
        assert_eq!(downsample_target((2000, 200), (1000, 180)), None);
        assert_eq!(downsample_target((300, 200), (260, 180)), None);
        assert_eq!(downsample_target((1200, 800), (0, 0)), None);
    }

    #[test]
    fn release_due_fires_after_delay_and_drops_far_vectors() {
        let mut images = PageImages::new();
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'></svg>";
        let page = HashMap::from([(
            "http://h/icon.svg".to_owned(),
            ImageBytes {
                mime: Some("image/svg+xml".into()),
                bytes: Arc::from(&svg[..]),
                natural: (10, 10),
            },
        )]);
        let mut list = list_naming(&["http://h/icon.svg"]);
        images.sync(&page, &HashMap::new(), (Some(&list), (100., 100.)));
        assert!(
            images
                .table()
                .0
                .vector(key_for_url("http://h/icon.svg"))
                .is_some()
        );
        list.items.mutate_at(0, |item| {
            if let PaintItem::Image { bounds, .. } = item {
                *bounds = verve_dom::Rect::new(0., 10_000., 10., 10.);
            }
        });
        images.sync(&page, &HashMap::new(), (Some(&list), (100., 100.)));
        assert!(!images.release_due());
        images.list_changed = Instant::now() - RELEASE_AFTER;
        assert!(images.release_due());
        images.sync(&page, &HashMap::new(), (None, (100., 100.)));
        assert!(
            images
                .table()
                .0
                .vector(key_for_url("http://h/icon.svg"))
                .is_none()
        );
        assert!(!images.release_due());
    }
}
