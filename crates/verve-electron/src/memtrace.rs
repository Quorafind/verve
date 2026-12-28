//! `VERVE_TRACE_MEMORY`: what the process holds, once a second and once at exit, for
//! `docs/electron/perf.md` and `scripts/temporary/electron-bench`.
//!
//! The variable is `1` to write to standard error, or the path of a file to append to. Each line
//! has the process's own figures (working set, private bytes, threads, heaps and where the
//! working set lies, from the operating system, see [`crate::memtrace_os`]) and, beside them, what
//! the parts of Verve can count of themselves: each isolate's collector, code cache, layout and
//! pictures, the shell's text system and pictures. What is in the process's figures and in none
//! of the parts is what nothing here counts.
//!
//! A part is a [`Source`] (a thread that owns its numbers, such as an isolate, pushes them now and
//! then) or a probe (a closure any thread may call). Off, a part costs one relaxed atomic read.
//! On, the trace has a thread that sleeps a second between samples; the isolates refresh theirs
//! when they next run after a second (an idle one runs about twice a second).

/// What a part counts: a name and a number (bytes, unless the name says otherwise).
pub type Fields = Vec<(&'static str, u64)>;

/// How many times the shell drew a window's page, for the trace to say (a relaxed add a draw).
pub static PAINTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// How many times the shell took the views its pages published (`Shell::draw`).
pub static SHELL_DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many times the shell's pump ran (`Shell::process`), and how many queued items it took.
pub static SHELL_PROCESSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// See [`SHELL_PROCESSES`].
pub static SHELL_ITEMS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(not(feature = "diagnostics"))]
mod disabled {
    use super::Fields;

    /// Zero-sized placeholder when compiled without the `diagnostics` feature.
    pub struct Source;

    impl Source {
        #[inline]
        pub fn due(&self) -> bool {
            false
        }

        #[inline]
        pub fn set(&self, _fields: Fields) {}
    }

    #[inline]
    pub fn init() {}

    #[inline]
    pub fn enabled() -> bool {
        false
    }

    #[inline]
    pub fn source(_name: impl Into<String>) -> Option<Source> {
        None
    }

    #[inline]
    pub fn probe(_name: &str, _count: impl Fn() -> Fields + Send + Sync + 'static) {}

    #[inline]
    pub fn exit() {}

    #[inline]
    pub fn count_thread_messages() {}

    #[inline]
    pub fn gc(_runtime: &verve::Runtime) -> Fields {
        Vec::new()
    }

    #[inline]
    pub fn code_cache(_runtime: &verve::Runtime) -> Fields {
        Vec::new()
    }
}

#[cfg(not(feature = "diagnostics"))]
pub use disabled::{
    Source, code_cache, count_thread_messages, enabled, exit, gc, init, probe, source,
};

#[cfg(feature = "diagnostics")]
mod active {
    use std::cell::Cell;
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use super::{Fields, PAINTS, SHELL_DRAWS, SHELL_ITEMS, SHELL_PROCESSES};

    type Probe = Box<dyn Fn() -> Fields + Send + Sync>;

    enum Sink {
        Stderr,
        File(PathBuf),
    }

    struct Entry {
        name: String,
        fields: Fields,
        ended: bool,
    }

    static ON: AtomicBool = AtomicBool::new(false);
    static SINK: OnceLock<Sink> = OnceLock::new();
    static STARTED: OnceLock<Instant> = OnceLock::new();
    static SOURCES: Mutex<Vec<Arc<Mutex<Entry>>>> = Mutex::new(Vec::new());
    static PROBES: Mutex<Vec<(String, Probe)>> = Mutex::new(Vec::new());
    /// Lines are written by the sampler and by [`exit`], never together.
    static WRITING: Mutex<()> = Mutex::new(());

    /// How long a [`Source`] waits before it is due again.
    const REFRESH: Duration = Duration::from_millis(200);

    /// Starts the trace if `VERVE_TRACE_MEMORY` asks for it. Call it first in `main`.
    pub fn init() {
        let Some(value) =
            std::env::var_os("VERVE_TRACE_MEMORY").filter(|v| !v.is_empty() && v != "0")
        else {
            return;
        };
        let sink = if value == "1" {
            Sink::Stderr
        } else {
            Sink::File(value.into())
        };
        if SINK.set(sink).is_err() {
            return;
        }
        let _ = STARTED.set(Instant::now());
        ON.store(true, Ordering::Release);
        // A thread that cannot be made leaves the exit line, which is something.
        let _ = std::thread::Builder::new()
            .name("verve-memtrace".into())
            .spawn(|| {
                // The first line is as early as the thread runs, to see what the process holds before
                // the app does anything.
                sample("start");
                // Every quarter second for the first six, to catch what a page's first layout takes
                // and gives back; then every second.
                for _ in 0..24 {
                    std::thread::sleep(Duration::from_millis(250));
                    sample("tick");
                }
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    sample("tick");
                }
            });
    }

    /// Whether the trace is on.
    pub fn enabled() -> bool {
        ON.load(Ordering::Relaxed)
    }

    /// A part that owns its numbers on its own thread, and says them now and then.
    pub struct Source {
        entry: Arc<Mutex<Entry>>,
        last: Cell<Option<Instant>>,
    }

    /// A source called `name`, or `None` with the trace off.
    pub fn source(name: impl Into<String>) -> Option<Source> {
        if !enabled() {
            return None;
        }
        let entry = Arc::new(Mutex::new(Entry {
            name: name.into().replace(' ', "_"),
            fields: Vec::new(),
            ended: false,
        }));
        lock(&SOURCES).push(Arc::clone(&entry));
        Some(Source {
            entry,
            last: Cell::new(None),
        })
    }

    impl Source {
        /// Whether a second has gone since the last [`Source::set`]: count only then.
        pub fn due(&self) -> bool {
            self.last.get().is_none_or(|at| at.elapsed() >= REFRESH)
        }

        /// Replaces what the source says.
        pub fn set(&self, fields: Fields) {
            self.last.set(Some(Instant::now()));
            lock(&self.entry).fields = fields;
        }
    }

    impl Drop for Source {
        fn drop(&mut self) {
            // The next line says it a last time.
            lock(&self.entry).ended = true;
        }
    }

    /// Adds a part any thread can ask. Does nothing with the trace off.
    pub fn probe(name: &str, count: impl Fn() -> Fields + Send + Sync + 'static) {
        if enabled() {
            lock(&PROBES).push((name.replace(' ', "_"), Box::new(count)));
        }
    }

    /// The last line, as the process ends.
    pub fn exit() {
        if enabled() {
            sample("exit");
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn sample(kind: &str) {
        let _one_at_a_time = lock(&WRITING);
        let mut line = String::from("verve-mem");
        let since = STARTED.get().map_or(0, |at| at.elapsed().as_millis());
        let _ = write!(line, " kind={kind} t_ms={since}");
        for (name, value) in crate::memtrace_os::process().into_iter().chain(wakes()) {
            let _ = write!(line, " {name}={value}");
        }
        {
            let mut sources = lock(&SOURCES);
            for source in sources.iter() {
                let entry = lock(source);
                for (name, value) in &entry.fields {
                    let _ = write!(line, " {}.{name}={value}", entry.name);
                }
                if entry.ended {
                    let _ = write!(line, " {}.ended=1", entry.name);
                }
            }
            sources.retain(|source| !lock(source).ended);
        }
        for (part, count) in lock(&PROBES).iter() {
            for (name, value) in count() {
                let _ = write!(line, " {part}.{name}={value}");
            }
        }
        line.push('\n');
        match SINK.get() {
            Some(Sink::Stderr) => {
                let _ = std::io::stderr().lock().write_all(line.as_bytes());
            }
            Some(Sink::File(path)) => {
                let opened = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path);
                if let Ok(mut file) = opened {
                    let _ = file.write_all(line.as_bytes());
                }
            }
            None => {}
        }
    }

    /// Counts, by number, the messages the calling thread's windows get (the trace's `msg_post_*` and
    /// `msg_sent_*`), when the trace is on. Call it on the shell's OS thread.
    pub fn count_thread_messages() {
        #[cfg(windows)]
        if enabled() {
            crate::memtrace_os::messages::count_this_thread();
        }
    }

    /// What woke the isolates and the shell, as running totals (a rate is the difference of two
    /// lines): `wake_main_idle` and `wake_main_jobs` (turns of the main isolate with no job and with
    /// jobs), `turn_us_main` (microseconds in its turns), the same for `renderer`, `paints` and
    /// `shell_draws`.
    pub(crate) fn wakes() -> Vec<(String, u64)> {
        let w = |at: usize| verve::isolate::WAKES[at].load(Ordering::Relaxed);
        let mut out = Vec::new();
        for (kind, name) in ["main", "renderer"].iter().enumerate() {
            out.push((format!("wake_{name}_idle"), w(kind * 3)));
            out.push((format!("wake_{name}_jobs"), w(kind * 3 + 1)));
            out.push((format!("turn_us_{name}"), w(kind * 3 + 2)));
        }
        out.push(("paints".into(), PAINTS.load(Ordering::Relaxed)));
        out.push(("shell_draws".into(), SHELL_DRAWS.load(Ordering::Relaxed)));
        out.push((
            "shell_processes".into(),
            SHELL_PROCESSES.load(Ordering::Relaxed),
        ));
        out.push(("shell_items".into(), SHELL_ITEMS.load(Ordering::Relaxed)));
        out
    }

    /// The figures of the collector on `runtime`'s heap, for a source to say.
    pub fn gc(runtime: &verve::Runtime) -> Fields {
        let s = runtime.heap_stats();
        vec![
            ("gc_bytes", s.live_bytes as u64),
            ("gc_allocated", s.allocated_bytes as u64),
            ("gc_collections", s.collections),
            ("gc_reclaimed", s.reclaimed_bytes as u64),
            ("gc_moved", s.moved_objects),
        ]
    }

    /// The figures of a runtime's code cache, for a source to say.
    pub fn code_cache(runtime: &verve::Runtime) -> Fields {
        runtime.code_cache_memory().map_or_else(Vec::new, |m| {
            vec![
                ("cc_index_entries", m.index_entries),
                ("cc_used_entries", m.used_entries),
                ("cc_pending_entries", m.pending_entries),
                ("cc_pending_bytes", m.pending_bytes),
            ]
        })
    }
}

#[cfg(feature = "diagnostics")]
pub use active::{
    Source, code_cache, count_thread_messages, enabled, exit, gc, init, probe, source,
};
