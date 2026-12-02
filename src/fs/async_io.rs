//! Off-thread FIFO disk writes for `fs.promises.writeFile`/`appendFile` and callback-form
//! `fs.writeFile`/`appendFile` when the realm runs under a host event loop with a waker.
//!
//! All argument parsing, encoding, permission and virtual-overlay checks run synchronously on the
//! JS thread so errors match Node's synchronous/rejected semantics; only the actual disk open +
//! `write_all` runs on the shared `"verve-fs-io"` worker thread in strict FIFO order.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};

use boa_engine::builtins::promise::ResolvingFunctions;
use boa_engine::object::builtins::JsPromise;
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue};

use crate::WakeSlot;
use crate::native::{arg, closure, settled};
use crate::vfs::View;

use super::{
    Flags, bytes_in, callback_of, encoding_of, flags_of, io_error, open_with, opening, option,
    path_of, write_file,
};

struct FsJob {
    path: String,
    flags: Flags,
    bytes: Vec<u8>,
    ticket: u64,
    inbox: Arc<Inbox>,
}

struct Inbox {
    queue: Mutex<VecDeque<(u64, std::io::Result<()>)>>,
    wake: Arc<WakeSlot>,
}

impl Inbox {
    fn push(&self, ticket: u64, outcome: std::io::Result<()>) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.push_back((ticket, outcome));
        }
        self.wake.wake();
    }

    fn pop(&self) -> Option<(u64, std::io::Result<()>)> {
        self.queue.lock().ok()?.pop_front()
    }

    fn is_empty(&self) -> bool {
        self.queue.lock().is_ok_and(|q| q.is_empty())
    }
}

enum Completion {
    Promise {
        resolvers: ResolvingFunctions,
        path: String,
        original: bool,
    },
    Callback {
        callback: JsValue,
        path: String,
        original: bool,
    },
}

/// Per-realm pending background disk writes.
#[derive(Default)]
pub(crate) struct State {
    inbox: Option<Arc<Inbox>>,
    waiting: HashMap<u64, Completion>,
}

static NEXT_TICKET: AtomicU64 = AtomicU64::new(1);
static WORKER: OnceLock<Option<Sender<FsJob>>> = OnceLock::new();

fn worker() -> Option<&'static Sender<FsJob>> {
    WORKER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<FsJob>();
            let built = std::thread::Builder::new()
                .name("verve-fs-io".into())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        let outcome = open_with(&job.path, job.flags)
                            .and_then(|mut file| file.write_all(&job.bytes));
                        job.inbox.push(job.ticket, outcome);
                    }
                });
            built.ok().map(|_| tx)
        })
        .as_ref()
}

fn realm_inbox(cx: &Context) -> Arc<Inbox> {
    let shared = crate::shared(cx);
    let mut state = shared.fs_io.borrow_mut();
    let wake = &shared.wake;
    Arc::clone(state.inbox.get_or_insert_with(|| {
        Arc::new(Inbox {
            queue: Mutex::new(VecDeque::new()),
            wake: Arc::clone(wake),
        })
    }))
}

struct PreparedWrite {
    path: String,
    flags: Flags,
    bytes: Vec<u8>,
}

/// Synchronously validates arguments, converts data to bytes, and enforces permissions/overlay
/// rules. Returns `Ok(None)` when `target` is a file descriptor (handled synchronously).
fn prepare_write(
    view: &View,
    args: &[JsValue],
    context: &mut Context,
    append: bool,
) -> JsResult<Option<PreparedWrite>> {
    let target = arg(args, 0);
    if target.is_number() {
        return Ok(None);
    }
    let options = arg(args, 2);
    let encoding = encoding_of(&options, context)?;
    let bytes = bytes_in(&arg(args, 1), encoding.as_deref(), context)?;
    let path = path_of(&target, "path", context)?;
    let flags = flags_of(
        &option(&options, "flag", context)?,
        if append { "a" } else { "w" },
        context,
    )?;
    opening(view, context, &path, flags)?;
    Ok(Some(PreparedWrite { path, flags, bytes }))
}

fn submit_write(cx: &Context, prepared: PreparedWrite, completion: Completion) -> bool {
    let Some(tx) = worker() else {
        return false;
    };
    let inbox = realm_inbox(cx);
    let ticket = NEXT_TICKET.fetch_add(1, Ordering::Relaxed);
    crate::shared(cx)
        .fs_io
        .borrow_mut()
        .waiting
        .insert(ticket, completion);
    if tx
        .send(FsJob {
            path: prepared.path,
            flags: prepared.flags,
            bytes: prepared.bytes,
            ticket,
            inbox,
        })
        .is_err()
    {
        crate::shared(cx).fs_io.borrow_mut().waiting.remove(&ticket);
        return false;
    }
    true
}

#[derive(Clone, Copy)]
struct WriteSpec {
    original: bool,
    append: bool,
}

impl boa_gc::Finalize for WriteSpec {}

// SAFETY: two booleans hold no garbage-collected values.
unsafe impl boa_gc::Trace for WriteSpec {
    boa_gc::empty_trace!();
}

fn write_promise(
    _this: &JsValue,
    args: &[JsValue],
    spec: &WriteSpec,
    context: &mut Context,
) -> JsResult<JsValue> {
    let view = View::new(context, spec.original);
    if !crate::shared(context).wake.is_set() {
        return settled(write_file(&view, args, context, spec.append), context);
    }
    let prepared = match prepare_write(&view, args, context, spec.append) {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return settled(write_file(&view, args, context, spec.append), context),
        Err(err) => return settled(Err(err), context),
    };
    let (promise, resolvers) = JsPromise::new_pending(context);
    let completion = Completion::Promise {
        resolvers,
        path: prepared.path.clone(),
        original: spec.original,
    };
    if !submit_write(context, prepared, completion) {
        return settled(write_file(&view, args, context, spec.append), context);
    }
    Ok(promise.into())
}

fn write_callback(
    _this: &JsValue,
    args: &[JsValue],
    spec: &WriteSpec,
    context: &mut Context,
) -> JsResult<JsValue> {
    let (callback, rest) = callback_of(args, context)?;
    let view = View::new(context, spec.original);
    let sync_fallback = |cx: &mut Context| -> JsResult<JsValue> {
        let view = View::new(cx, spec.original);
        let outcome = write_file(&view, rest, cx, spec.append);
        let cb_args = match outcome {
            Ok(v) => vec![JsValue::null(), v],
            Err(e) => vec![e.into_opaque(cx)?],
        };
        crate::microtask(cx, callback.clone(), cb_args);
        Ok(JsValue::undefined())
    };
    if !crate::shared(context).wake.is_set() {
        return sync_fallback(context);
    }
    let prepared = match prepare_write(&view, rest, context, spec.append) {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return sync_fallback(context),
        Err(err) => {
            let opaque = err.into_opaque(context)?;
            crate::microtask(context, callback, vec![opaque]);
            return Ok(JsValue::undefined());
        }
    };
    let completion = Completion::Callback {
        callback: callback.clone(),
        path: prepared.path.clone(),
        original: spec.original,
    };
    if !submit_write(context, prepared, completion) {
        return sync_fallback(context);
    }
    Ok(JsValue::undefined())
}

/// Overrides `fs.promises.{writeFile,appendFile}` and `fs.{writeFile,appendFile}` to offload
/// disk writes to the background FIFO worker when the host installs an event-loop waker.
pub(super) fn install_write_exports(
    context: &mut Context,
    original: bool,
    fs: &JsObject,
    promises: &JsObject,
) -> JsResult<()> {
    for (name, append) in [("writeFile", false), ("appendFile", true)] {
        let spec = WriteSpec { original, append };
        let promise = closure(context, name, 3, write_promise, spec);
        promises.set(JsString::from(name), promise, false, context)?;
        let callback = closure(context, name, 4, write_callback, spec);
        fs.set(JsString::from(name), callback, false, context)?;
    }
    Ok(())
}

/// Whether this realm has any in-flight or undelivered background disk writes.
pub(crate) fn active(cx: &Context) -> bool {
    let shared = crate::shared(cx);
    let state = shared.fs_io.borrow();
    !state.waiting.is_empty() || state.inbox.as_ref().is_some_and(|i| !i.is_empty())
}

/// Settles completed background disk writes on the JS thread.
pub(crate) fn deliver(cx: &mut Context) -> usize {
    let Some(inbox) = crate::shared(cx).fs_io.borrow().inbox.clone() else {
        return 0;
    };
    let mut heard = 0;
    while heard < 256 {
        let Some((ticket, outcome)) = inbox.pop() else {
            break;
        };
        let Some(completion) = crate::shared(cx).fs_io.borrow_mut().waiting.remove(&ticket) else {
            continue;
        };
        heard += 1;
        settle_completion(cx, completion, outcome);
    }
    if !inbox.is_empty() {
        inbox.wake.wake();
    }
    heard
}

fn settle_completion(cx: &mut Context, completion: Completion, outcome: std::io::Result<()>) {
    match completion {
        Completion::Promise {
            resolvers,
            path,
            original,
        } => match outcome {
            Ok(()) => {
                let _ = resolvers
                    .resolve
                    .call(&JsValue::undefined(), &[JsValue::undefined()], cx);
            }
            Err(err) => {
                let view = View::new(cx, original);
                let js_err = io_error(&view, cx, err, "open", &path, None);
                if let Ok(opaque) = js_err.into_opaque(cx) {
                    let _ = resolvers.reject.call(&JsValue::undefined(), &[opaque], cx);
                }
            }
        },
        Completion::Callback {
            callback,
            path,
            original,
        } => match outcome {
            Ok(()) => {
                let _ = crate::call(cx, &callback, &JsValue::undefined(), &[JsValue::null()]);
            }
            Err(err) => {
                let view = View::new(cx, original);
                let js_err = io_error(&view, cx, err, "open", &path, None);
                if let Ok(opaque) = js_err.into_opaque(cx) {
                    let _ = crate::call(cx, &callback, &JsValue::undefined(), &[opaque]);
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    use crate::{Permissions, Runtime};

    fn run_until_done(runtime: &mut Runtime, wake: &Arc<(Mutex<bool>, Condvar)>, expr: &str) {
        for _ in 0..200 {
            runtime.run_workers();
            if runtime.eval(expr).ok().is_some_and(|v| v.to_boolean()) {
                return;
            }
            let (lock, cv) = &**wake;
            let mut fired = lock.lock().unwrap();
            if !*fired {
                let (guard, _) = cv.wait_timeout(fired, Duration::from_millis(20)).unwrap();
                fired = guard;
            }
            *fired = false;
        }
        panic!("timed out waiting for async fs condition: {expr}");
    }

    #[test]
    fn async_write_file_promise_and_callback_preserve_order_and_errors() {
        let dir = std::env::temp_dir().join(format!("verve-async-fs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ordered.txt");
        let missing = dir.join("no-such-dir").join("out.txt");

        let mut runtime = Runtime::new();
        runtime.set_permissions(Permissions::all());
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let w = Arc::clone(&wake);
        runtime.set_waker(Some(Arc::new(move || {
            let (lock, cv) = &*w;
            *lock.lock().unwrap() = true;
            cv.notify_one();
        })));

        let script = format!(
            r#"
            const fs = require('fs');
            const p = {file};
            const bad = {missing};
            globalThis.done = false;
            globalThis.out = '';
            globalThis.errCode = '';
            globalThis.cbDone = false;
            (async () => {{
                const p1 = fs.promises.writeFile(p, 'first-', 'utf8');
                const p2 = fs.promises.appendFile(p, 'second', 'utf8');
                await Promise.all([p1, p2]);
                globalThis.out = fs.readFileSync(p, 'utf8');
                try {{
                    await fs.promises.writeFile(bad, 'x', 'utf8');
                }} catch (e) {{
                    globalThis.errCode = e.code;
                }}
                fs.writeFile(p, 'via-cb', 'utf8', (err) => {{
                    if (!err) globalThis.cbDone = fs.readFileSync(p, 'utf8') === 'via-cb';
                    globalThis.done = true;
                }});
            }})();
            "#,
            file = serde_json::to_string(&file.to_string_lossy()).unwrap(),
            missing = serde_json::to_string(&missing.to_string_lossy()).unwrap(),
        );
        runtime.load_module(&dir.join("main.js"), &script).unwrap();
        run_until_done(&mut runtime, &wake, "globalThis.done === true");
        assert_eq!(
            runtime
                .eval("globalThis.out")
                .unwrap()
                .as_string()
                .unwrap()
                .to_std_string_escaped(),
            "first-second"
        );
        assert_eq!(
            runtime
                .eval("globalThis.errCode")
                .unwrap()
                .as_string()
                .unwrap()
                .to_std_string_escaped(),
            "ENOENT"
        );
        assert!(runtime.eval("globalThis.cbDone").unwrap().to_boolean());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
