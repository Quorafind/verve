//! A cache of shaped runs in front of the measurer the engine is given.
//!
//! Shaping a run of text is the dearest thing a layout does that does not depend on the layout:
//! the same text in the same font at the same size comes out as the same run whatever the box it
//! is in. [`CachedMeasurer`] keeps the runs it was asked for, least recently used first out once
//! they weigh more than [`BUDGET`], and counts what was shaped and what was found, for
//! `UpdateStats`.
//!
//! `letter-spacing` and `word-spacing` are not in the key: a run is shaped without them and
//! they are added to the stops afterwards (`inline::ifc::stops_of`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use verve_dom::fxhash::FxHashMap;

use crate::measure::{
    FaceDescriptors, FontKey, FontMetrics, FontRequest, GlyphHalt, ShapedRun, TextMeasurer,
};

/// What the cache weighs at most, in bytes (as [`weight`] counts them).
const BUDGET: usize = 2 << 20;

/// What is left of the budget when a sweep has been made: a sweep takes the oldest runs out until
/// the cache is this full, so that the next one is some way off.
const AFTER_SWEEP: usize = BUDGET / 4 * 3;

/// A cached run and when it was last used.
struct Entry {
    run: Arc<ShapedRun>,
    used: u64,
    weight: usize,
}

#[derive(Default)]
struct Cache {
    /// By font and size, then by text.
    runs: FxHashMap<(FontKey, u32), FxHashMap<Box<str>, Entry>>,
    weight: usize,
    clock: u64,
}

/// The weight of a run of `text` with `glyph_bytes`: what it takes in memory, near enough.
fn weight(text: &str, glyph_bytes: usize) -> usize {
    text.len() + glyph_bytes + 160
}

/// Finds the smallest timestamp `cutoff` whose entries weigh at least `to_free` using O(K)
/// order-statistic partitioning without cloning keys.
fn find_eviction_cutoff(stamps: &mut [(u64, usize)], to_free: usize) -> u64 {
    let mut lo = 0;
    let mut hi = stamps.len();
    let mut freed = 0usize;
    while hi - lo > 1 {
        let mid = lo + (hi - lo - 1) / 2;
        stamps[lo..hi].select_nth_unstable_by_key(mid - lo, |&(used, _)| used);
        let left_weight: usize = stamps[lo..=mid].iter().map(|&(_, w)| w).sum();
        if freed + left_weight >= to_free {
            hi = mid + 1;
        } else {
            freed += left_weight;
            lo = mid + 1;
        }
    }
    stamps[lo].0
}

impl Cache {
    /// Takes out the runs used longest ago until what is left is `AFTER_SWEEP` or less.
    fn sweep(&mut self) {
        let to_free = self.weight.saturating_sub(AFTER_SWEEP);
        if to_free == 0 {
            return;
        }
        let mut stamps: Vec<(u64, usize)> = self
            .runs
            .values()
            .flat_map(|texts| texts.values().map(|entry| (entry.used, entry.weight)))
            .collect();
        if stamps.is_empty() {
            return;
        }
        let cutoff = find_eviction_cutoff(&mut stamps, to_free);
        for texts in self.runs.values_mut() {
            texts.retain(|_, entry| {
                if entry.used <= cutoff {
                    self.weight = self.weight.saturating_sub(entry.weight);
                    false
                } else {
                    true
                }
            });
        }
        self.runs.retain(|_, texts| !texts.is_empty());
    }
}

/// A [`TextMeasurer`] that remembers the runs it shaped.
pub(crate) struct CachedMeasurer {
    inner: Arc<dyn TextMeasurer>,
    cache: Mutex<Cache>,
    shaped: AtomicUsize,
    found: AtomicUsize,
}

impl CachedMeasurer {
    pub(crate) fn new(inner: Arc<dyn TextMeasurer>) -> Self {
        Self {
            inner,
            cache: Mutex::new(Cache::default()),
            shaped: AtomicUsize::new(0),
            found: AtomicUsize::new(0),
        }
    }

    /// How many runs the cache holds and about how many bytes they take.
    pub(crate) fn memory(&self) -> (usize, usize) {
        let cache = self.lock();
        (cache.runs.values().map(FxHashMap::len).sum(), cache.weight)
    }

    /// Drops every cached shaped run (e.g. when a background tab hibernates).
    pub(crate) fn clear(&self) {
        let mut cache = self.lock();
        cache.runs.clear();
        cache.runs.shrink_to_fit();
        cache.weight = 0;
    }

    /// How many runs were shaped and how many were found since the last call.
    pub(crate) fn take_counts(&self) -> (usize, usize) {
        (
            self.shaped.swap(0, Ordering::Relaxed),
            self.found.swap(0, Ordering::Relaxed),
        )
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl TextMeasurer for CachedMeasurer {
    fn resolve(&self, families: &[String], request: FontRequest) -> FontKey {
        self.inner.resolve(families, request)
    }

    fn metrics(&self, font: FontKey, size: f32) -> FontMetrics {
        self.inner.metrics(font, size)
    }

    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        let at = (font, size.to_bits());
        {
            let mut cache = self.lock();
            cache.clock += 1;
            let clock = cache.clock;
            if let Some(entry) = cache
                .runs
                .get_mut(&at)
                .and_then(|texts| texts.get_mut(text))
            {
                entry.used = clock;
                self.found.fetch_add(1, Ordering::Relaxed);
                return Arc::clone(&entry.run);
            }
        }
        // Not under the lock: shaping is what takes the time.
        let run = self.inner.shape(text, font, size);
        self.shaped.fetch_add(1, Ordering::Relaxed);
        let mut cache = self.lock();
        let cost = weight(text, run.glyphs.byte_size());
        let used = cache.clock;
        let replaced = cache.runs.entry(at).or_default().insert(
            text.into(),
            Entry {
                run: Arc::clone(&run),
                used,
                weight: cost,
            },
        );
        cache.weight += cost;
        if let Some(old) = replaced {
            cache.weight -= old.weight;
        }
        if cache.weight > BUDGET {
            cache.sweep();
        }
        run
    }

    fn vertical_forms(&self, glyphs: &crate::GlyphBuf) -> Option<Arc<crate::GlyphBuf>> {
        self.inner.vertical_forms(glyphs)
    }

    fn glyph_halt(
        &self,
        font: FontKey,
        glyph_font: FontKey,
        glyph_id: u32,
        size: f32,
        vertical: bool,
    ) -> Option<GlyphHalt> {
        self.inner
            .glyph_halt(font, glyph_font, glyph_id, size, vertical)
    }

    fn add_face(&self, family: &str, face: &FaceDescriptors, bytes: Arc<[u8]>) -> bool {
        let added = self.inner.add_face(family, face, bytes);
        if added {
            // A face may take over a name that runs were shaped in another font for.
            *self.lock() = Cache::default();
        }
        added
    }

    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer> {
        Arc::clone(&self.inner).for_page()
    }

    fn finish_layout(&self) {
        self.inner.finish_layout();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measure::HeadlessMeasurer;

    fn cached() -> CachedMeasurer {
        CachedMeasurer::new(Arc::new(HeadlessMeasurer))
    }

    #[test]
    fn a_run_asked_for_again_is_the_one_shaped_before() {
        let measurer = cached();
        let font = measurer.resolve(&[], FontRequest::default());
        let first = measurer.shape("hello", font, 14.);
        let again = measurer.shape("hello", font, 14.);
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(measurer.take_counts(), (1, 1));
        // Another size or another font is another run.
        let other = measurer.shape("hello", font, 15.);
        assert!(!Arc::ptr_eq(&first, &other));
        let bold = measurer.resolve(&[], FontRequest::weight(700.));
        measurer.shape("hello", bold, 14.);
        assert_eq!(measurer.take_counts(), (2, 0));
    }

    #[test]
    fn what_is_least_recently_used_goes_first_when_the_cache_is_full() {
        let measurer = cached();
        let font = measurer.resolve(&[], FontRequest::default());
        let text = "x".repeat(4000);
        // Runs of 4000 characters weigh about 100 KB each here: far more than a budget's worth.
        let first = measurer.shape(&format!("a{text}"), font, 14.);
        for n in 0..120 {
            measurer.shape(&format!("{n}{text}"), font, 14.);
        }
        measurer.take_counts();
        let again = measurer.shape(&format!("a{text}"), font, 14.);
        assert!(!Arc::ptr_eq(&first, &again), "the oldest run was kept");
        assert_eq!(measurer.take_counts(), (1, 0));
        let cache = measurer.lock();
        assert!(cache.weight <= BUDGET);
    }

    #[test]
    fn eviction_cutoff_handles_small_and_exact_ranges() {
        assert_eq!(find_eviction_cutoff(&mut [(10, 50)], 20), 10);
        assert_eq!(find_eviction_cutoff(&mut [(20, 50), (10, 40)], 30), 10);
        assert_eq!(find_eviction_cutoff(&mut [(20, 50), (10, 40)], 60), 20);
        assert_eq!(
            find_eviction_cutoff(&mut [(30, 10), (10, 10), (20, 10)], 20),
            20
        );
    }
}
