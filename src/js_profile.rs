//! `VERVE_JS_PROFILE=<dir>`: where each isolate's JavaScript spends its time, from samples of its
//! stack (`docs/electron/perf.md`, P46).
//!
//! One thread for the process asks every profiled runtime for a sample once a period (1 ms, or
//! what `VERVE_JS_PROFILE_HZ` says), and Boa takes it at the runtime's next safe point: a call, a
//! loop's back-edge, a native function's return (see `boa_engine::vm::SampleHandle` for what that
//! does to the numbers). A runtime's samples are written to `<dir>/<role>-<pid>.folded` as folded
//! stacks (`frame;frame;frame <count>`, outermost first, what flame graph tools read), and the 40
//! frames with the most self and the most total samples to `<role>-<pid>.top.txt`: 5, 10 and 20 s
//! after the profile started, when the runtime is dropped, and when [`flush`] is called (the
//! process does as it exits, since its runtimes are not dropped then). Each write replaces the
//! last, so a run that is killed leaves the profile as of the write before.
//!
//! Off unless the variable is set. [`Settings::from_env`] reads it once for the process, and
//! whoever makes an isolate's runtime starts its profile under a role
//! ([`crate::Runtime::start_js_profile`]): `run` for `verve run`, `main` and `renderer-<id>` for
//! Electron's processes.

use std::path::PathBuf;
use std::time::Duration;

/// The samples a second when `VERVE_JS_PROFILE_HZ` does not say.
#[cfg(feature = "diagnostics")]
const DEFAULT_HZ: u32 = 1000;

/// Where the profiles go, and how often a stack is sampled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The folder the files are written to, made if it is not there.
    pub dir: PathBuf,
    /// The time between two samples.
    pub period: Duration,
}

impl Settings {
    /// Profiles written to `dir`, sampled `hz` times a second (1 to 10,000).
    pub fn new(dir: impl Into<PathBuf>, hz: u32) -> Self {
        let hz = hz.clamp(1, 10_000);
        Self {
            dir: dir.into(),
            period: Duration::from_nanos(1_000_000_000 / u64::from(hz)),
        }
    }

    /// `VERVE_JS_PROFILE` (the folder) and `VERVE_JS_PROFILE_HZ` (the rate, 1000 by default),
    /// read once for the process; `None` when the folder is not set (or `diagnostics` is off).
    pub fn from_env() -> Option<Settings> {
        #[cfg(feature = "diagnostics")]
        {
            static SETTINGS: std::sync::OnceLock<Option<Settings>> = std::sync::OnceLock::new();
            SETTINGS
                .get_or_init(|| {
                    let dir = std::env::var_os("VERVE_JS_PROFILE").filter(|dir| !dir.is_empty())?;
                    let hz = std::env::var("VERVE_JS_PROFILE_HZ")
                        .ok()
                        .and_then(|hz| hz.trim().parse().ok())
                        .unwrap_or(DEFAULT_HZ);
                    Some(Settings::new(dir, hz))
                })
                .clone()
        }
        #[cfg(not(feature = "diagnostics"))]
        {
            None
        }
    }
}

#[cfg(not(feature = "diagnostics"))]
impl crate::Runtime {
    /// No-op when compiled without the `diagnostics` feature.
    #[inline]
    pub fn start_js_profile(&mut self, _settings: &Settings, _role: &str) {}

    /// Always returns `false` when compiled without the `diagnostics` feature.
    #[inline]
    pub fn start_js_profile_from_env(&mut self, _role: &str) -> bool {
        false
    }

    /// Always returns `None` when compiled without the `diagnostics` feature.
    #[inline]
    pub fn js_profile(&self) -> Option<boa_engine::vm::ProfileSnapshot> {
        None
    }
}

/// No-op when compiled without the `diagnostics` feature.
#[cfg(not(feature = "diagnostics"))]
#[inline]
pub fn flush() {}

#[cfg(feature = "diagnostics")]
mod active {
    use std::fmt::Write as _;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
    use std::time::{Duration, Instant};

    use boa_engine::vm::{JsProfile, ProfileSnapshot, SampleHandle};

    use super::Settings;

    /// When a profile is written while its runtime lives, counted from when it started.
    const WRITE_AT: [Duration; 3] = [
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_secs(20),
    ];
    /// The frames in each list of a `.top.txt` file.
    const TOP: usize = 40;
    /// How long the sampling thread sleeps with no runtime to sample.
    const IDLE: Duration = Duration::from_millis(100);

    impl crate::Runtime {
        /// Samples this runtime's JavaScript stack every `settings.period`, and writes the profile
        /// to `settings.dir` as `<role>-<pid>.folded` and `<role>-<pid>.top.txt`: 5, 10 and 20 s
        /// from now, and when the runtime is dropped (see the module's comment). Asked again,
        /// nothing changes.
        pub fn start_js_profile(&mut self, settings: &Settings, role: &str) {
            let context = &mut self.context;
            if context.has_data::<Session>() {
                return;
            }
            let name = format!("{role}-{}", std::process::id());
            let entry = Arc::new(Entry {
                handle: context.sample_handle(),
                profile: context.start_js_profile(),
                period: settings.period,
                name: name.clone(),
                started: Instant::now(),
                folded: settings.dir.join(format!("{name}.folded")),
                top: settings.dir.join(format!("{name}.top.txt")),
                schedule: Mutex::new(Schedule::default()),
                ended: Mutex::new(false),
            });
            lock(&LIVE).push(Arc::clone(&entry));
            SAMPLER.get_or_init(|| {
                // Without the thread nothing is sampled, and the files say so.
                let _ = std::thread::Builder::new()
                    .name("verve-js-profile".into())
                    .spawn(sample_forever);
            });
            context.insert_data(Session(entry));
        }

        /// [`crate::Runtime::start_js_profile`] with `VERVE_JS_PROFILE`'s settings, when it is set:
        /// answers whether it was.
        pub fn start_js_profile_from_env(&mut self, role: &str) -> bool {
            let Some(settings) = Settings::from_env() else {
                return false;
            };
            self.start_js_profile(&settings, role);
            true
        }

        /// The samples counted so far, if a profile was started.
        pub fn js_profile(&self) -> Option<ProfileSnapshot> {
            let session = self.context.get_data::<Session>()?;
            Some(session.0.profile.snapshot())
        }
    }

    /// Writes every profile of the process now: what a process about to exit calls, since its
    /// runtimes are not dropped.
    pub fn flush() {
        let live = lock(&LIVE).clone();
        for entry in live {
            entry.write(false);
        }
    }

    /// The runtimes profiled now.
    static LIVE: Mutex<Vec<Arc<Entry>>> = Mutex::new(Vec::new());
    /// The thread that asks for the samples, started with the first profile.
    static SAMPLER: OnceLock<()> = OnceLock::new();

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A runtime being profiled, as the sampling thread and the writers see it.
    struct Entry {
        handle: SampleHandle,
        profile: JsProfile,
        period: Duration,
        /// `<role>-<pid>`.
        name: String,
        started: Instant,
        folded: PathBuf,
        top: PathBuf,
        /// The sampling thread's own: when it asks next, and the writes it has made.
        schedule: Mutex<Schedule>,
        /// Holds the writes in turn; `true` once the last one is made, as the runtime went.
        ended: Mutex<bool>,
    }

    #[derive(Default)]
    struct Schedule {
        next: Option<Instant>,
        writes: usize,
    }

    /// A runtime's profile, kept in its context: written one last time as the context goes.
    struct Session(Arc<Entry>);

    impl Drop for Session {
        fn drop(&mut self) {
            lock(&LIVE).retain(|entry| !Arc::ptr_eq(entry, &self.0));
            self.0.write(true);
        }
    }

    impl Entry {
        /// Asks for a sample when one is due, and says whether a write is; answers when it next has
        /// something to do.
        fn tick(&self, now: Instant) -> (Instant, bool) {
            let mut guard = lock(&self.schedule);
            let schedule = &mut *guard;
            let next = schedule.next.get_or_insert(now);
            if now >= *next {
                self.handle.request();
                *next += self.period;
                // Behind (the thread was not run for a while): no burst of requests to catch up.
                if *next < now {
                    *next = now + self.period;
                }
            }
            let mut wake = *next;
            let write = WRITE_AT
                .get(schedule.writes)
                .map(|after| self.started + *after);
            let due = write.is_some_and(|at| now >= at);
            if due {
                schedule.writes += 1;
            } else if let Some(at) = write {
                wake = wake.min(at);
            }
            (wake, due)
        }

        /// Writes both files, replacing what was there; `last` as the runtime goes, after which
        /// nothing is written again.
        fn write(&self, last: bool) {
            let mut ended = lock(&self.ended);
            if *ended {
                return;
            }
            *ended = last;
            let snapshot = self.profile.snapshot();
            if let Some(dir) = self.folded.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            // A folder that cannot be written loses the profile, and nothing else.
            let _ = std::fs::write(&self.folded, folded(&snapshot));
            let _ = std::fs::write(&self.top, self.top_text(&snapshot));
        }

        fn top_text(&self, snapshot: &ProfileSnapshot) -> String {
            let mut text = format!(
                "{}: {} samples, one every {} us, in {} ms; {} more asked while no script ran\n",
                self.name,
                snapshot.samples,
                self.period.as_micros(),
                self.started.elapsed().as_millis(),
                snapshot.idle,
            );
            let (own, total) = per_frame(snapshot);
            text.push_str(&ranking(
                "the most self samples (the frame was running)",
                &own,
                snapshot,
            ));
            text.push('\n');
            text.push_str(&ranking(
                "the most total samples (the frame was on the stack)",
                &total,
                snapshot,
            ));
            text
        }
    }

    /// Asks each profiled runtime for its samples, and writes the profiles that are due, forever.
    fn sample_forever() {
        loop {
            let mut due = Vec::new();
            let wake = {
                let live = lock(&LIVE);
                let now = Instant::now();
                let mut wake = now + IDLE;
                for entry in live.iter() {
                    let (next, write) = entry.tick(now);
                    wake = wake.min(next);
                    if write {
                        due.push(Arc::clone(entry));
                    }
                }
                wake
            };
            for entry in due {
                entry.write(false);
            }
            std::thread::sleep(wake.saturating_duration_since(Instant::now()));
        }
    }

    fn label(snapshot: &ProfileSnapshot, id: u32) -> &str {
        usize::try_from(id)
            .ok()
            .and_then(|id| snapshot.labels.get(id))
            .map_or("?", |label| &**label)
    }

    /// The stacks as folded lines, the most sampled first.
    fn folded(snapshot: &ProfileSnapshot) -> String {
        let mut stacks: Vec<&(Box<[u32]>, u64)> = snapshot.stacks.iter().collect();
        stacks.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut text = String::new();
        for (stack, count) in stacks {
            for (n, id) in stack.iter().enumerate() {
                if n > 0 {
                    text.push(';');
                }
                text.push_str(label(snapshot, *id));
            }
            let _ = writeln!(text, " {count}");
        }
        text
    }

    /// Each label's self samples (it was the innermost frame) and total samples (it was anywhere on
    /// the stack, counted once however often it recursed).
    fn per_frame(snapshot: &ProfileSnapshot) -> (Vec<u64>, Vec<u64>) {
        let frames = snapshot.labels.len();
        let (mut own, mut total) = (vec![0; frames], vec![0; frames]);
        let mut seen = vec![usize::MAX; frames];
        let index = |id: &u32| usize::try_from(*id).ok().filter(|id| *id < frames);
        for (n, (stack, count)) in snapshot.stacks.iter().enumerate() {
            if let Some(leaf) = stack.last().and_then(index) {
                own[leaf] += count;
            }
            for id in stack.iter().filter_map(index) {
                if seen[id] != n {
                    seen[id] = n;
                    total[id] += count;
                }
            }
        }
        (own, total)
    }

    /// The [`TOP`] frames with the most of `counts`, with their share of every sample.
    fn ranking(title: &str, counts: &[u64], snapshot: &ProfileSnapshot) -> String {
        let mut order: Vec<usize> = (0..counts.len()).filter(|id| counts[*id] > 0).collect();
        order.sort_by(|a, b| {
            counts[*b]
                .cmp(&counts[*a])
                .then_with(|| snapshot.labels[*a].cmp(&snapshot.labels[*b]))
        });
        let mut text = format!("Up to {TOP} frames with {title}:\n  samples       %  frame\n");
        let all = snapshot.samples.max(1) as f64;
        for id in order.into_iter().take(TOP) {
            let share = counts[id] as f64 * 100. / all;
            let _ = writeln!(
                text,
                "{:>9} {share:>6.1}%  {}",
                counts[id], snapshot.labels[id]
            );
        }
        text
    }
}

#[cfg(feature = "diagnostics")]
pub use active::flush;
