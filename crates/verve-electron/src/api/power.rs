//! `powerSaveBlocker` and `powerMonitor`: keeping the machine awake, and asking how it is doing.
//! The queries answer from the system directly. The monitor's events (`suspend`, `resume`,
//! `lock-screen`, …) come from macOS's notifications; on the other systems they need the shell to
//! watch its windows' power messages and are not sent yet.

use std::cell::RefCell;
use std::collections::BTreeMap;

use boa_engine::{Context, JsObject, JsResult, JsValue};
use verve::native::{self, arg};

use super::define::{self, Args};
use crate::os::Block;

/// The blockers that are in force, by id; the system is kept awake while there is any.
#[derive(Default)]
struct Blockers {
    last: RefCell<u32>,
    active: RefCell<BTreeMap<u32, Block>>,
}

impl Blockers {
    fn start(&self, block: Block) -> u32 {
        let id = {
            let mut last = self.last.borrow_mut();
            *last += 1;
            *last
        };
        self.active.borrow_mut().insert(id, block);
        self.apply();
        id
    }

    fn stop(&self, id: u32) -> bool {
        let removed = self.active.borrow_mut().remove(&id).is_some();
        self.apply();
        removed
    }

    fn apply(&self) {
        let blocks: Vec<Block> = self.active.borrow().values().copied().collect();
        crate::os::keep_awake(&blocks);
    }
}

fn blockers(context: &mut Context) -> &Blockers {
    if context.get_data::<Blockers>().is_none() {
        context.insert_data(Blockers::default());
    }
    context.get_data::<Blockers>().expect("inserted above")
}

/// The `powerSaveBlocker` module.
///
/// # Errors
///
/// A property that could not be defined.
pub(crate) fn make_blocker(context: &mut Context) -> JsResult<JsValue> {
    let module = native::object(context);
    native::exports(
        context,
        &module,
        &[
            ("start", 1, start),
            ("stop", 1, stop),
            ("isStarted", 1, is_started),
        ],
    )?;
    Ok(module.into())
}

fn start(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = Args::new(args).string(0, "type", context)?;
    let block = match kind.as_str() {
        "prevent-app-suspension" => Block::AppSuspension,
        "prevent-display-sleep" => Block::DisplaySleep,
        _ => {
            return Err(Args::new(args).conversion_failure(0));
        }
    };
    Ok(f64::from(blockers(context).start(block)).into())
}

fn id_arg(args: &[JsValue], context: &mut Context) -> JsResult<u32> {
    let id = Args::new(args).f64(0, "id", context)?;
    Ok(id as u32)
}

fn stop(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    Ok(blockers(context).stop(id).into())
}

fn is_started(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let id = id_arg(args, context)?;
    Ok(blockers(context).active.borrow().contains_key(&id).into())
}

/// The `powerMonitor` module: an `EventEmitter` with the queries.
///
/// # Errors
///
/// A property that could not be defined.
pub(crate) fn make_monitor(context: &mut Context) -> JsResult<JsValue> {
    let emitter = define::emitter(context)?;
    let monitor = emitter.construct(&[], None, context)?;
    native::exports(
        context,
        &monitor,
        &[
            ("getSystemIdleState", 1, idle_state),
            ("getSystemIdleTime", 0, |_, _, _| {
                Ok((crate::os::idle_seconds() as f64).into())
            }),
            ("getCurrentThermalState", 0, |_, _, _| {
                Ok(native::js_text(crate::os::thermal_state()))
            }),
            ("isOnBatteryPower", 0, on_battery),
        ],
    )?;
    native::accessors(context, &monitor, &[("onBatteryPower", on_battery, None)])?;
    // The system is asked to tell of its power only once a listener is there to hear it.
    let first = native::function(context, "", 0, |_, _, cx| {
        #[cfg(target_os = "macos")]
        watch::start(cx);
        let _ = cx;
        Ok(JsValue::undefined())
    });
    let once = [native::js_text("newListener"), first.into()];
    native::invoke(&monitor.clone().into(), "once", &once, context)?;
    context.insert_data(Monitor(monitor.clone()));
    Ok(monitor.into())
}

/// The realm's `powerMonitor`.
struct Monitor(JsObject);

/// Emits `event` on `powerMonitor`; `state` is what a change of the thermal state came to.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn emit(context: &mut Context, event: &str, state: Option<&str>) {
    let monitor = context.get_data::<Monitor>().map(|kept| kept.0.clone());
    let Some(monitor) = monitor else { return };
    let emitted = define::event(context).and_then(|details| {
        if let Some(state) = state {
            let state = native::js_text(state);
            details.set(boa_engine::js_string!("state"), state, false, context)?;
        }
        define::emit(context, &monitor, event, &[details.into()])
    });
    define::report(context, emitted);
}

#[cfg(target_os = "macos")]
mod watch {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::os::notify::{self, Center, Subscription};

    /// The notifications of macOS that `powerMonitor` has an event for.
    const HEARD: &[(Center, &str, &str)] = &[
        (
            Center::Workspace,
            "NSWorkspaceWillSleepNotification",
            "suspend",
        ),
        (
            Center::Workspace,
            "NSWorkspaceDidWakeNotification",
            "resume",
        ),
        (
            Center::Workspace,
            "NSWorkspaceWillPowerOffNotification",
            "shutdown",
        ),
        (
            Center::Workspace,
            "NSWorkspaceSessionDidBecomeActiveNotification",
            "user-did-become-active",
        ),
        (
            Center::Workspace,
            "NSWorkspaceSessionDidResignActiveNotification",
            "user-did-resign-active",
        ),
        (
            Center::Distributed,
            "com.apple.screenIsLocked",
            "lock-screen",
        ),
        (
            Center::Distributed,
            "com.apple.screenIsUnlocked",
            "unlock-screen",
        ),
        (
            Center::Local,
            "NSProcessInfoThermalStateDidChangeNotification",
            THERMAL,
        ),
    ];

    const THERMAL: &str = "thermal-state-change";

    /// The listeners, for as long as the main process runs.
    struct Watching(#[allow(dead_code)] Vec<Subscription>);

    pub(super) fn start(context: &mut Context) {
        if context.get_data::<Watching>().is_some() {
            return;
        }
        let hub = Arc::downgrade(&crate::api::shared(context).hub);
        let mut listeners = Vec::new();
        for (center, name, event) in HEARD {
            let hub = hub.clone();
            listeners.push(notify::subscribe(*center, Some(name), move |_| {
                let state = (*event == THERMAL).then(crate::os::thermal_state);
                if let Some(hub) = hub.upgrade() {
                    hub.to_main(move |guest| guest.power_changed(event, state));
                }
            }));
        }
        context.insert_data(Watching(listeners));
        // Its source is the main run loop's, which only an app on the desktop has.
        if crate::os::on_desktop() {
            let was = AtomicBool::new(crate::os::on_battery());
            crate::os::watch_power_source(move || {
                let now = crate::os::on_battery();
                if was.swap(now, Ordering::Relaxed) == now {
                    return;
                }
                let event = if now { "on-battery" } else { "on-ac" };
                if let Some(hub) = hub.upgrade() {
                    hub.to_main(move |guest| guest.power_changed(event, None));
                }
            });
        }
    }
}

fn on_battery(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(crate::os::on_battery().into())
}

/// `getSystemIdleState(idleThreshold)`: `'idle'` when the user has been away that many seconds,
/// and `'locked'` while the screen is.
fn idle_state(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    // Electron names the value even when none was given: `conversion failure from undefined`.
    let given = [arg(args, 0)];
    let threshold = Args::new(&given).f64(0, "idleThreshold", context)?;
    Ok(native::js_text(if crate::os::screen_locked() {
        "locked"
    } else if crate::os::idle_seconds() as f64 >= threshold {
        "idle"
    } else {
        "active"
    }))
}
