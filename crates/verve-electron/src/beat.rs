//! The beat both kinds of guest keep: what a runtime does between jobs, and how long until it has
//! something to do. One definition, so the browser process and a page cannot drift apart on it.

use std::time::Duration;

use verve::Runtime;

/// Runs what is due: timers, workers' messages, and the microtasks they leave.
pub(crate) fn run(runtime: &mut Runtime) {
    runtime.run_due();
    runtime.run_workers();
    runtime.run_microtasks();
}

/// What a page that is out of sight does between jobs while its script timers are held back (see
/// [`HIDDEN_BEAT`]): the timers that are not a script's own (messages, image events,
/// `setImmediate`), workers' messages and the microtasks they leave.
pub(crate) fn run_held(runtime: &mut Runtime) {
    runtime.run_due_free();
    runtime.run_workers();
    runtime.run_microtasks();
}

/// How often the `setTimeout` and `setInterval` timers of a page that is out of sight run, once a
/// second (`backgroundThrottling` on). Chromium throttles those two kinds only, and aligns their
/// wake-ups to whole seconds; posted messages, loads and DOM events are not held.
pub(crate) const HIDDEN_BEAT: Duration = Duration::from_secs(1);

/// How long until the runtime's earliest timer is due; `None` when it has none.
pub(crate) fn next_due(runtime: &Runtime) -> Option<Duration> {
    next_due_held(runtime, None)
}

/// [`next_due`] with the script timers held back for `held`, as [`run_held`] holds them.
pub(crate) fn next_due_held(runtime: &Runtime, held: Option<Duration>) -> Option<Duration> {
    let until = held.map(|held| runtime.now() + held.as_secs_f64() * 1000.);
    let due = runtime.next_due_held(until)?;
    Some(Duration::from_secs_f64(
        ((due - runtime.now()) / 1000.).max(0.),
    ))
}
