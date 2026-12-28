//! Microtask, `process.nextTick`, and `FinalizationRegistry` job scheduling for a Verve realm,
//! plus `util.getCallSites()` helper.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

#[cfg(feature = "node")]
use boa_engine::JsObject;
use boa_engine::job::{GenericJob, Job, JobExecutor, NativeAsyncJob, PromiseJob};
use boa_engine::{
    Context, JsNativeError, JsResult, JsString, JsValue, js_string, object::builtins::JsArray,
};

use crate::native::{arg, js_text, object};
use crate::{hooks, report};

/// A queued microtask paired with its captured `AsyncLocalStorage` snapshot (zero-alloc when empty).
struct ScheduledJob {
    job: PromiseJob,
    #[cfg(feature = "node")]
    stores: Vec<(JsObject, JsValue)>,
}

impl ScheduledJob {
    fn capture(job: PromiseJob, _context: &Context) -> Self {
        Self {
            job,
            #[cfg(feature = "node")]
            stores: hooks::snapshot_stores(_context),
        }
    }

    fn run(self, context: &mut Context) -> JsResult<JsValue> {
        #[cfg(feature = "node")]
        return hooks::run_with_stores(context, self.stores, |cx| self.job.call(cx));
        #[cfg(not(feature = "node"))]
        self.job.call(context)
    }
}

/// The microtask queue: `process.nextTick` (highest priority, as in Node), promise reactions,
/// `queueMicrotask`, generic jobs, and native async module jobs.
#[derive(Default)]
pub(crate) struct Microtasks {
    #[cfg(feature = "native-http")]
    next_ticks: RefCell<VecDeque<ScheduledJob>>,
    queue: RefCell<VecDeque<ScheduledJob>>,
    generic: RefCell<VecDeque<GenericJob>>,
    asynchronous: RefCell<VecDeque<NativeAsyncJob>>,
    /// How many nested beats ([`crate::Focus`]) are under way: their turns end without the
    /// checkpoint's own steps (unhandled rejections, kept objects, finalization), which wait for
    /// the realm's next ordinary turn.
    focused: Cell<u32>,
}

/// The jobs a nested beat set aside ([`Microtasks::set_aside`]).
pub(crate) struct Aside {
    #[cfg(feature = "native-http")]
    next_ticks: VecDeque<ScheduledJob>,
    queue: VecDeque<ScheduledJob>,
    generic: VecDeque<GenericJob>,
    asynchronous: VecDeque<NativeAsyncJob>,
}

/// Puts `before` in front of what `queue` holds.
fn put_in_front<T>(queue: &RefCell<VecDeque<T>>, mut before: VecDeque<T>) {
    let mut queue = queue.borrow_mut();
    before.append(&mut queue);
    *queue = before;
}

impl Microtasks {
    /// Takes every job queued so far away, for a nested beat that runs only the jobs it makes.
    pub(crate) fn set_aside(&self) -> Aside {
        self.focused.set(self.focused.get() + 1);
        Aside {
            #[cfg(feature = "native-http")]
            next_ticks: std::mem::take(&mut self.next_ticks.borrow_mut()),
            queue: std::mem::take(&mut self.queue.borrow_mut()),
            generic: std::mem::take(&mut self.generic.borrow_mut()),
            asynchronous: std::mem::take(&mut self.asynchronous.borrow_mut()),
        }
    }

    /// Puts what [`Microtasks::set_aside`] took back, ahead of what the nested beat left.
    pub(crate) fn put_back(&self, aside: Aside) {
        self.focused.set(self.focused.get().saturating_sub(1));
        #[cfg(feature = "native-http")]
        put_in_front(&self.next_ticks, aside.next_ticks);
        put_in_front(&self.queue, aside.queue);
        put_in_front(&self.generic, aside.generic);
        put_in_front(&self.asynchronous, aside.asynchronous);
    }

    /// Queues a `process.nextTick` callback carrying the active `AsyncLocalStorage` snapshot.
    #[cfg(feature = "native-http")]
    pub(crate) fn push_next_tick(&self, job: PromiseJob, context: &Context) {
        self.next_ticks
            .borrow_mut()
            .push_back(ScheduledJob::capture(job, context));
    }

    fn has_pending(&self) -> bool {
        #[cfg(feature = "native-http")]
        if !self.next_ticks.borrow().is_empty() {
            return true;
        }
        !self.queue.borrow().is_empty()
            || !self.generic.borrow().is_empty()
            || !self.asynchronous.borrow().is_empty()
    }
}

impl JobExecutor for Microtasks {
    fn enqueue_job(self: Rc<Self>, job: Job, context: &mut Context) {
        match job {
            // Carrying the `AsyncLocalStorage` stores set as it was queued.
            Job::PromiseJob(job) => self
                .queue
                .borrow_mut()
                .push_back(ScheduledJob::capture(job, context)),
            Job::GenericJob(job) => self.generic.borrow_mut().push_back(job),
            // The native module loader returns Ready. TLA is continued by promise reactions,
            // never by waiting for a host timer while a job holds the context.
            Job::AsyncJob(job) => self.asynchronous.borrow_mut().push_back(job),
            // Timers are this runtime's own; FinalizationRegistry cleanups are driven
            // synchronously via `Context::run_finalization_registries` without keeping the realm alive.
            _ => {}
        }
    }

    fn run_jobs(self: Rc<Self>, context: &mut Context) -> JsResult<()> {
        loop {
            // Node drains the `nextTick` queue completely before each promise microtask.
            #[cfg(feature = "native-http")]
            let next_tick = self.next_ticks.borrow_mut().pop_front();
            #[cfg(feature = "native-http")]
            if let Some(job) = next_tick {
                if let Err(error) = job.run(context) {
                    report(context, &error);
                }
                continue;
            }
            let next = self.queue.borrow_mut().pop_front();
            if let Some(job) = next {
                if let Err(error) = job.run(context) {
                    report(context, &error);
                }
                continue;
            }
            let next = self.generic.borrow_mut().pop_front();
            if let Some(job) = next {
                if let Err(error) = job.call(context) {
                    report(context, &error);
                }
                continue;
            }
            let next = self.asynchronous.borrow_mut().pop_front();
            if let Some(job) = next {
                let context = RefCell::new(&mut *context);
                let polled = {
                    let mut future = std::pin::pin!(job.call(&context));
                    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
                    std::future::Future::poll(future.as_mut(), &mut task)
                };
                // Release any context borrow held by the future before reporting errors.
                match polled {
                    std::task::Poll::Ready(Ok(_)) => {}
                    std::task::Poll::Ready(Err(error)) => report(&mut context.borrow_mut(), &error),
                    std::task::Poll::Pending => {
                        let error = JsNativeError::error()
                            .with_message("A native module job unexpectedly suspended")
                            .into();
                        report(&mut context.borrow_mut(), &error);
                    }
                }
                continue;
            }
            if self.focused.get() > 0 {
                return Ok(());
            }
            // The turn's microtasks are done: what it left rejected and unhandled
            // is told now, and a listener's own microtasks run before the turn ends.
            if hooks::report_rejections(context) {
                continue;
            }
            context.clear_kept_objects();
            for error in context.run_finalization_registries() {
                report(context, &error);
            }
            if self.has_pending() {
                continue;
            }
            return Ok(());
        }
    }
}

/// `util.getCallSites([frameCount][, options])`: returns Node v22 `CallSiteObject` entries from
/// Boa's shadow stack so `common.mustNotCall` and user diagnostics see real script names and lines.
pub(crate) fn get_call_sites(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let limit = match args.first() {
        Some(v) if v.is_number() => {
            let n = v.to_number(context)?;
            if !n.is_finite() || !(1.0..=200.0).contains(&n) {
                return Err(crate::native::coded_error(
                    context,
                    "The value of \"frameCount\" is out of range. It must be >= 1 and <= 200.",
                    "ERR_OUT_OF_RANGE",
                ));
            }
            n as usize
        }
        _ => 10,
    };
    // Skip `getCallSites` itself when it is at the top of the captured stack.
    let mut sites = context.capture_call_sites(limit + 1);
    if sites.first().is_some_and(|site| site.native) {
        sites.remove(0);
    }
    sites.truncate(limit);
    let out = JsArray::new(context)?;
    for site in sites {
        let entry = object(context);
        let fn_name = site.function_name.unwrap_or_else(|| js_string!());
        let script_name = site.file_name.unwrap_or_else(|| js_string!());
        entry.set(js_string!("functionName"), fn_name, false, context)?;
        entry.set(js_string!("scriptName"), script_name, false, context)?;
        entry.set(js_string!("scriptId"), js_text(""), false, context)?;
        entry.set(
            js_string!("lineNumber"),
            site.line.unwrap_or(0),
            false,
            context,
        )?;
        entry.set(
            js_string!("columnNumber"),
            site.column.unwrap_or(0),
            false,
            context,
        )?;
        out.push(entry, context)?;
    }
    let _ = arg(args, 0);
    let _ = JsString::default();
    Ok(out.into())
}
