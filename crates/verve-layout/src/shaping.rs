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

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::measure::{FaceDescriptors, FontKey, FontMetrics, FontRequest, ShapedRun, TextMeasurer};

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
    runs: HashMap<(FontKey, u32), HashMap<Box<str>, Entry>>,
    weight: usize,
    clock: u64,
}

/// The weight of a run of `text` with `glyph_bytes`: what it takes in memory, near enough.
fn weight(text: &str, glyph_bytes: usize) -> usize {
    text.len() + glyph_bytes + 160
}

impl Cache {
    /// Takes out the runs used longest ago until what is left is `AFTER_SWEEP` or less.
    fn sweep(&mut self) {
        let mut all: Vec<(u64, (FontKey, u32), Box<str>)> = self
            .runs
            .iter()
            .flat_map(|(at, texts)| {
                texts
                    .iter()
                    .map(move |(text, entry)| (entry.used, *at, text.clone()))
            })
            .collect();
        all.sort_unstable_by_key(|(used, ..)| *used);
        for (_, at, text) in all {
            if self.weight <= AFTER_SWEEP {
                break;
            }
            if let Some(texts) = self.runs.get_mut(&at)
                && let Some(gone) = texts.remove(&text)
            {
                self.weight -= gone.weight;
            }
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
        (cache.runs.values().map(HashMap::len).sum(), cache.weight)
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
}
