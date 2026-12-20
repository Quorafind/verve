//! Samples of the JavaScript stack, for a host's profiler.
//!
//! Another thread asks for a sample with a [`SampleHandle`]. The context takes it at its next
//! safe point: a call, a loop's back-edge (in the interpreter and in compiled code alike) or the
//! return of a native function. Those are the points that already look for an interrupt, and the
//! two requests share one flag word ([`Requests`]), so a context nobody samples pays what it paid
//! for the interrupt alone: one relaxed load at a call or a back-edge, and the same load again as
//! a native function returns.
//!
//! A sample is the stack of the frames that are running, outermost first, one label per
//! function: its name, the file of its script and where the function starts
//! (`hot (app.js:1:5230)`), and for a native function its name (`getBoundingClientRect
//! (native)`). A [`JsProfile`] counts the samples by stack, and any thread can read it.
//!
//! What a sample says is where the context was when it got to the safe point after the request:
//!
//! - A request that comes while a native function runs is taken as it returns, with the native on
//!   top of the stack, so its time is its own.
//! - Time spent elsewhere between two safe points counts for the frame that reaches the second
//!   one: the frame that makes the next call or goes around its loop again.
//! - Each request counts once, however long the context took to reach a safe point, so a native
//!   function that ran through ten requests counts ten.
//! - A request made while no script runs is not charged to anything: it is counted as idle when
//!   the next script starts.

use std::fmt::Write as _;
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicU8, AtomicU32, Ordering},
};

use boa_string::JsString;
use rustc_hash::FxHashMap;

use super::{
    CallFrame,
    shadow_stack::ShadowEntry,
    source_info::{SourceInfo, SourcePath},
};
use crate::{Context, JsResult, error::RuntimeLimitError};

/// The bit of [`Requests::flags`] that asks for what runs to stop.
pub(crate) const INTERRUPT: u8 = 1;
/// The bit of [`Requests::flags`] that asks for a sample of the stack.
pub(crate) const SAMPLE: u8 = 2;
/// The bit of [`Requests::flags`] that asks the next safepoint to verify `heap_size_limit`.
pub(crate) const HEAP_LIMIT: u8 = 4;

/// What other threads ask of a running context, read at its safe points.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct Requests {
    /// [`INTERRUPT`] and [`SAMPLE`]: the word the safe points, and compiled code, load.
    pub flags: AtomicU8,
    /// The samples asked for since the last one was taken: what the next one counts for.
    ticks: AtomicU32,
}

/// Asks a [`Context`] for a sample of its stack, from any thread; see
/// [`Context::sample_handle`].
#[derive(Debug, Clone)]
pub struct SampleHandle(Arc<Requests>);

impl SampleHandle {
    /// Asks for a sample. The context takes it at its next safe point, counted once for every
    /// request made since its last one. A context with no profile started
    /// ([`Context::start_js_profile`]) drops the request there, and nothing else happens.
    pub fn request(&self) {
        self.0.ticks.fetch_add(1, Ordering::Relaxed);
        self.0.flags.fetch_or(SAMPLE, Ordering::Relaxed);
    }
}

/// The samples a context took, by stack: shared, so that any thread can read them while the
/// context runs. See [`Context::start_js_profile`].
#[derive(Debug, Clone, Default)]
pub struct JsProfile(Arc<Mutex<Counts>>);

#[derive(Debug, Default)]
struct Counts {
    labels: Vec<Box<str>>,
    ids: FxHashMap<Box<str>, u32>,
    stacks: FxHashMap<Box<[u32]>, u64>,
    samples: u64,
    idle: u64,
}

/// A copy of a [`JsProfile`] as it was at one moment.
#[derive(Debug, Clone, Default)]
pub struct ProfileSnapshot {
    /// The frames' labels. A stack names them by their index here.
    pub labels: Vec<Box<str>>,
    /// Each stack sampled, outermost frame first, with the samples it got.
    pub stacks: Vec<(Box<[u32]>, u64)>,
    /// Every sample counted: the sum over the stacks.
    pub samples: u64,
    /// The samples asked for while no script ran, which nothing was charged for.
    pub idle: u64,
}

impl JsProfile {
    fn counts(&self) -> MutexGuard<'_, Counts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The profile as it is now.
    #[must_use]
    pub fn snapshot(&self) -> ProfileSnapshot {
        let counts = self.counts();
        ProfileSnapshot {
            labels: counts.labels.clone(),
            stacks: counts
                .stacks
                .iter()
                .map(|(stack, count)| (stack.clone(), *count))
                .collect(),
            samples: counts.samples,
            idle: counts.idle,
        }
    }

    /// The samples counted so far.
    #[must_use]
    pub fn samples(&self) -> u64 {
        self.counts().samples
    }

    /// The index of `label`, which is added if it is new.
    fn intern(&self, label: Box<str>) -> u32 {
        let mut counts = self.counts();
        if let Some(id) = counts.ids.get(&label) {
            return *id;
        }
        let id = u32::try_from(counts.labels.len()).unwrap_or(u32::MAX);
        counts.labels.push(label.clone());
        counts.ids.insert(label, id);
        id
    }

    fn count(&self, stack: &[u32], weight: u64) {
        let mut counts = self.counts();
        counts.samples += weight;
        if let Some(count) = counts.stacks.get_mut(stack) {
            *count += weight;
        } else {
            counts.stacks.insert(stack.into(), weight);
        }
    }
}

/// Execution tier tag attached to sampled JavaScript bytecode frames.
#[cfg_attr(not(feature = "jit"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FrameTier {
    /// Interpreter (T0) or JIT disabled.
    T0,
    /// Baseline template JIT (T1).
    T1,
    /// Optimizing SSA JIT / OSR (T2).
    T2,
}

impl FrameTier {
    const fn suffix(self) -> &'static str {
        match self {
            Self::T0 => " [T0]",
            Self::T1 => " [T1]",
            Self::T2 => " [T2]",
        }
    }
}

/// The context's own side of a profile: the label of each piece of code it has sampled, made
/// once per `(SourceInfo, FrameTier)` pair.
#[derive(Debug, Default)]
pub(crate) struct Sampler {
    profile: JsProfile,
    /// By `(address of SourceInfo, tier)`, keeping `SourceInfo` alive so the address is unique.
    code: FxHashMap<(usize, FrameTier), (u32, SourceInfo)>,
    natives: FxHashMap<Option<JsString>, u32>,
    stack: Vec<u32>,
}

impl Sampler {
    /// Counts the stack `entries` (the shadow stack, outermost first) `weight` times, tagging
    /// each bytecode frame with the tier of its corresponding [`CallFrame`].
    fn take(
        &mut self,
        entries: &[ShadowEntry],
        frames: &[CallFrame],
        jit_enabled: bool,
        weight: u64,
    ) {
        self.stack.clear();
        // `frames[0]` is the dummy sentinel frame; real JS frames align 1:1 with `ShadowEntry::Bytecode`.
        let mut frame_cursor = 1usize;
        for entry in entries {
            let id = match entry {
                ShadowEntry::Bytecode { source_info, .. } => {
                    let tier = if let Some(frame) = frames.get(frame_cursor)
                        && frame.code_block.source_info.address() == source_info.address()
                    {
                        frame_cursor += 1;
                        frame_tier(frame, jit_enabled)
                    } else if jit_enabled {
                        // Unmatched bytecode entries synced from `NativeShadowSyncGuard` belong
                        // to live native T2-to-T2 trampoline frames with no `CallFrame`.
                        FrameTier::T2
                    } else {
                        FrameTier::T0
                    };
                    self.code_label(source_info, tier)
                }
                ShadowEntry::Native { function_name, .. } => {
                    self.native_label(function_name.as_ref())
                }
            };
            self.stack.push(id);
        }
        if self.stack.is_empty() {
            self.profile.counts().idle += weight;
        } else {
            self.profile.count(&self.stack, weight);
        }
    }

    fn code_label(&mut self, info: &SourceInfo, tier: FrameTier) -> u32 {
        let key = (info.address(), tier);
        if let Some((id, _)) = self.code.get(&key) {
            return *id;
        }
        let id = self.profile.intern(code_label(info, tier));
        self.code.insert(key, (id, info.clone()));
        id
    }

    fn native_label(&mut self, name: Option<&JsString>) -> u32 {
        let key = name.cloned();
        if let Some(id) = self.natives.get(&key) {
            return *id;
        }
        let label = match name {
            Some(name) if !name.is_empty() => {
                format!("{} (native)", name.to_std_string_escaped())
            }
            _ => String::from("(native)"),
        };
        let id = self.profile.intern(clean(label));
        self.natives.insert(key, id);
        id
    }
}

fn frame_tier(frame: &CallFrame, jit_enabled: bool) -> FrameTier {
    if !jit_enabled {
        return FrameTier::T0;
    }
    #[cfg(feature = "jit")]
    {
        if let Some(fb) = frame.feedback.get()
            && (super::feedback::FeedbackVector::optimized_code(fb).is_some()
                || (frame.pc > 0 && super::feedback::FeedbackVector::osr_code(fb).is_some()))
        {
            return FrameTier::T2;
        }
        if let Some(sfi_cell) = frame.code_block.sfi.get() {
            let sfi = super::sfi::SharedFunctionInfo::from_cell(sfi_cell);
            return match sfi.tier() {
                boa_jit_abi::TierState::Optimized => FrameTier::T2,
                boa_jit_abi::TierState::Baseline => FrameTier::T1,
                _ if sfi.baseline_code_cell().is_some() => FrameTier::T1,
                _ => FrameTier::T0,
            };
        }
    }
    let _ = frame;
    FrameTier::T0
}

/// A function's label: its name, the file of its script, where its code starts, and its active
/// execution tier, as `hot (app.js:1:5230) [T2]`. The column is kept: a minified script is one line.
fn code_label(info: &SourceInfo, tier: FrameTier) -> Box<str> {
    let name = info.function_name();
    // A script's own code is `<main>` to the engine: anonymous, as in a stack trace.
    let mut label = if name.is_empty() || name == &crate::js_string!("<main>") {
        String::from("(anonymous)")
    } else {
        name.to_std_string_escaped()
    };
    label.push_str(" (");
    label.push_str(&file_name(info.map().path()));
    if let Some(at) = info
        .map()
        .entries()
        .iter()
        .find_map(super::source_info::Entry::position)
    {
        let _ = write!(label, ":{}:{}", at.line_number(), at.column_number());
    }
    label.push(')');
    label.push_str(tier.suffix());
    clean(label)
}

/// The last part of a script's path or URL: `app.js` for `app://obsidian.md/app.js`.
fn file_name(path: &SourcePath) -> String {
    match path {
        SourcePath::Path(path) => {
            let text = path.to_string_lossy();
            let trimmed = text.trim_end_matches(['/', '\\']);
            trimmed
                .rsplit(['/', '\\'])
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or(&text)
                .to_owned()
        }
        SourcePath::Eval => String::from("eval"),
        SourcePath::Json => String::from("json"),
        SourcePath::None => String::from("unknown"),
    }
}

/// `label` without what the folded format gives a meaning to: `;` between frames, and lines.
fn clean(label: String) -> Box<str> {
    let reserved = |c: char| c == ';' || c.is_control();
    if !label.contains(reserved) {
        return label.into_boxed_str();
    }
    label
        .chars()
        .map(|c| if reserved(c) { '_' } else { c })
        .collect::<String>()
        .into_boxed_str()
}

impl Context {
    /// A handle any thread can use to ask this context for a sample of its stack, which it takes
    /// at its next call, loop iteration or return from a native function, and counts in the
    /// profile [`Context::start_js_profile`] started; without one, a request does nothing.
    /// Every handle, and the [`interrupt handle`](Context::interrupt_handle), shares one flag.
    pub fn sample_handle(&mut self) -> SampleHandle {
        SampleHandle(Arc::clone(self.vm.requests()))
    }

    /// Starts counting the samples asked for with a [`SampleHandle`], and answers the profile
    /// they are counted in. Asked again, answers the profile already counting.
    pub fn start_js_profile(&mut self) -> JsProfile {
        self.vm
            .sampler
            .get_or_insert_with(Box::default)
            .profile
            .clone()
    }

    /// Stops counting samples, and answers the profile that counted them, if one did. A request
    /// made after this does nothing.
    pub fn stop_js_profile(&mut self) -> Option<JsProfile> {
        self.vm.sampler.take().map(|sampler| sampler.profile)
    }

    /// A safe point found a request: the sample is taken, the interrupt thrown.
    #[cold]
    #[inline(never)]
    #[doc(hidden)]
    pub fn serve_requests(&mut self) -> JsResult<()> {
        let Some(requests) = self.vm.requests.as_deref() else {
            return Ok(());
        };
        let flags = requests.flags.swap(0, Ordering::Relaxed);
        if flags & SAMPLE != 0 {
            self.take_sample();
        }
        if flags & INTERRUPT != 0 {
            return Err(RuntimeLimitError::Interrupted.into());
        }
        if flags & HEAP_LIMIT != 0 {
            return Err(Self::heap_limit_exceeded());
        }
        Ok(())
    }

    /// Serves a pending `SAMPLE` request for a direct T2 callback without consuming `INTERRUPT`.
    ///
    /// Returns `true` when `INTERRUPT` or `HEAP_LIMIT` is set so the direct callback exits
    /// cleanly to the standard JS call path where `check_interrupt` throws.
    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[cold]
    #[inline(never)]
    #[doc(hidden)]
    pub fn serve_direct_requests(&mut self) -> bool {
        let Some(requests) = self.vm.requests.as_deref() else {
            return false;
        };
        let flags = requests.flags.load(Ordering::Relaxed);
        if flags & SAMPLE != 0 {
            requests.flags.fetch_and(!SAMPLE, Ordering::Relaxed);
            self.take_sample();
        }
        (flags & (INTERRUPT | HEAP_LIMIT)) != 0
    }

    /// A native function is returning: a sample asked for while it ran is taken now, with the
    /// native still on the stack. An interrupt waits for the next safe point.
    #[inline]
    pub(crate) fn sample_native_return(&mut self) {
        if let Some(requests) = &self.vm.requests
            && requests.flags.load(Ordering::Relaxed) & SAMPLE != 0
        {
            self.sample_now();
        }
    }

    #[cold]
    #[inline(never)]
    fn sample_now(&mut self) {
        if let Some(requests) = &self.vm.requests {
            requests.flags.fetch_and(!SAMPLE, Ordering::Relaxed);
        }
        self.take_sample();
    }

    /// A script starts with nothing running: the samples asked for since the last one was taken
    /// came while no JavaScript ran, and are not charged to this one.
    #[inline]
    pub(crate) fn drop_idle_samples(&mut self) {
        if let Some(requests) = &self.vm.requests
            && requests.flags.load(Ordering::Relaxed) & SAMPLE != 0
        {
            self.count_idle();
        }
    }

    #[cold]
    #[inline(never)]
    fn count_idle(&mut self) {
        let Some(requests) = self.vm.requests.as_deref() else {
            return;
        };
        requests.flags.fetch_and(!SAMPLE, Ordering::Relaxed);
        let ticks = u64::from(requests.ticks.swap(0, Ordering::Relaxed));
        if let Some(sampler) = self.vm.sampler.as_deref() {
            sampler.profile.counts().idle += ticks;
        }
    }

    /// Counts the stack as it is now, once for each request since the last sample.
    fn take_sample(&mut self) {
        let vm = &mut self.vm;
        let Some(requests) = vm.requests.as_deref() else {
            return;
        };
        let weight = u64::from(requests.ticks.swap(0, Ordering::Relaxed));
        if weight == 0 {
            return;
        }
        #[cfg(feature = "jit")]
        let jit_enabled = vm.jit_options.enabled;
        #[cfg(not(feature = "jit"))]
        let jit_enabled = false;
        if let Some(sampler) = vm.sampler.as_deref_mut() {
            sampler.take(vm.shadow_stack.entries(), &vm.frames, jit_enabled, weight);
        }
    }
}
