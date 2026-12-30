//! 主进程等待中的脚本和截图各用一张表，同一页面退出时一起清理。
//! The scripts the main process has asked a page to run and not had an answer to: each is a
//! promise (`executeJavaScript`, a frame's `executeJavaScript`) that the page's
//! [`FromRenderer::ExecuteJavaScriptReply`] settles, or that fails once the page is gone.
//!
//! [`FromRenderer::ExecuteJavaScriptReply`]: crate::msg::FromRenderer::ExecuteJavaScriptReply

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

use boa_engine::builtins::promise::ResolvingFunctions;
use boa_engine::object::builtins::JsPromise;
use boa_engine::{Context, JsResult, JsValue};
use verve::clone::Cloned;

use crate::hub::{CaptureRect, MAX_CAPTURES};
use crate::ids::ContentsId;
use crate::ipc;
use crate::msg::ToRenderer;
use crate::pixels::NativeImage;

use super::web_frame::SCRIPT_FAILED;

/// 按页面和调用号共同定位应答。其他渲染器的同号消息不能取走等待中的 promise。
#[derive(Default)]
pub(crate) struct Calls {
    waiting: RefCell<BTreeMap<(ContentsId, u64), ResolvingFunctions>>,
    // 截图仅由窗口宿主完成，渲染进程的同号脚本应答不能取走。
    captures: RefCell<BTreeMap<(ContentsId, u64), ResolvingFunctions>>,
    queued: RefCell<VecDeque<QueuedCapture>>,
}

struct QueuedCapture {
    contents: ContentsId,
    call: u64,
    rect: Option<CaptureRect>,
    resolve: ResolvingFunctions,
}

impl Calls {
    pub(crate) fn capture(
        &self,
        context: &mut Context,
        contents: ContentsId,
        rect: Option<CaptureRect>,
    ) -> JsResult<JsValue> {
        let state = super::shared(context);
        let call = state.windows.next_call();
        let (promise, resolve) = JsPromise::new_pending(context);
        self.queued.borrow_mut().push_back(QueuedCapture {
            contents,
            call,
            rect,
            resolve,
        });
        self.dispatch_captures(context);
        Ok(promise.into())
    }

    fn dispatch_captures(&self, context: &mut Context) {
        while self.captures.borrow().len() < MAX_CAPTURES {
            let Some(QueuedCapture {
                contents,
                call,
                rect,
                resolve,
            }) = self.queued.borrow_mut().pop_front()
            else {
                break;
            };
            let state = super::shared(context);
            // 回调只向主线程排队，当前 JS 调用返回前不可能执行。
            if state.hub.capture_page_async(contents, rect, call) {
                self.captures.borrow_mut().insert((contents, call), resolve);
            } else {
                let image = state.hub.capture_page(contents, rect);
                Self::settle_capture(context, resolve, image);
            }
        }
    }

    pub(crate) fn captured(
        &self,
        context: &mut Context,
        contents: ContentsId,
        call: u64,
        image: Option<NativeImage>,
    ) {
        let Some(resolve) = self.captures.borrow_mut().remove(&(contents, call)) else {
            return;
        };
        Self::settle_capture(context, resolve, image);
        self.dispatch_captures(context);
    }

    fn settle_capture(
        context: &mut Context,
        resolve: ResolvingFunctions,
        image: Option<NativeImage>,
    ) {
        let outcome = super::native_image::wrap(context, image.unwrap_or_else(NativeImage::empty))
            .map_err(|error| error.into_opaque(context).unwrap_or_default());
        let settled = super::define::settle(context, &resolve, outcome);
        super::define::report(context, settled);
    }

    /// Asks page `contents` to run `code` in `world`, answering the promise of its result.
    pub(crate) fn execute(
        &self,
        context: &mut Context,
        contents: ContentsId,
        (code, world, user_gesture): (String, i32, bool),
    ) -> JsResult<JsValue> {
        let state = super::shared(context);
        if !state.hub.has_renderer(contents) {
            let error = ipc::error_value(SCRIPT_FAILED, context)?;
            return verve::native::settled(Err(boa_engine::JsError::from_opaque(error)), context);
        }
        let call = state.windows.next_call();
        let (promise, settle) = JsPromise::new_pending(context);
        self.waiting.borrow_mut().insert((contents, call), settle);
        state.hub.to_renderer(
            contents,
            ToRenderer::ExecuteJavaScript {
                call,
                code,
                user_gesture,
                world,
                frame: None,
            },
        );
        Ok(promise.into())
    }

    /// Asks page `contents` to run `code` in its frame numbered `frame` (one other than its main
    /// frame), answering the promise of its result.
    pub(crate) fn execute_in_frame(
        &self,
        context: &mut Context,
        (contents, frame): (ContentsId, u32),
        (code, user_gesture): (String, bool),
    ) -> JsResult<JsValue> {
        let state = super::shared(context);
        if !state.hub.has_renderer(contents) {
            let error = ipc::error_value(SCRIPT_FAILED, context)?;
            return verve::native::settled(Err(boa_engine::JsError::from_opaque(error)), context);
        }
        let call = state.windows.next_call();
        let (promise, settle) = JsPromise::new_pending(context);
        self.waiting.borrow_mut().insert((contents, call), settle);
        state.hub.to_renderer(
            contents,
            ToRenderer::ExecuteJavaScript {
                call,
                code,
                user_gesture,
                world: 0,
                frame: Some(frame),
            },
        );
        Ok(promise.into())
    }

    /// The page answered `call`.
    pub(crate) fn answer(
        &self,
        context: &mut Context,
        contents: ContentsId,
        call: u64,
        result: Result<Cloned, Cloned>,
    ) {
        let Some(settle) = self.waiting.borrow_mut().remove(&(contents, call)) else {
            return;
        };
        let outcome = match result {
            Ok(value) => Ok(value.to_value(context).unwrap_or_default()),
            Err(error) => Err(error.to_value(context).unwrap_or_default()),
        };
        let settled = super::define::settle(context, &settle, outcome);
        super::define::report(context, settled);
    }

    /// Page `contents` is gone: what it was asked fails.
    pub(crate) fn fail(&self, context: &mut Context, contents: ContentsId) {
        // 换文档、崩溃及关窗都走这里。迟到的截图由 captured 忽略。
        // 结算可能重入 JS，先一次移出本页全部旧请求，不在调用期间持有借用。
        let mut cancelled = Vec::new();
        self.captures.borrow_mut().retain(|&(id, _), resolve| {
            if id == contents {
                cancelled.push(resolve.clone());
            }
            id != contents
        });
        self.queued.borrow_mut().retain(|request| {
            if request.contents == contents {
                cancelled.push(request.resolve.clone());
            }
            request.contents != contents
        });
        let gone: Vec<u64> = {
            let waiting = self.waiting.borrow();
            waiting
                .range((contents, 0)..=(contents, u64::MAX))
                .map(|(&(_, call), _)| call)
                .collect()
        };
        for resolve in cancelled {
            Self::settle_capture(context, resolve, None);
        }
        self.dispatch_captures(context);
        for call in gone {
            let failure = ipc::error_value(SCRIPT_FAILED, context).and_then(|error| {
                Cloned::from_value(&error, context).map_err(|_| ipc::clone_error(context))
            });
            if let Ok(error) = failure {
                self.answer(context, contents, call, Err(error));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::{CaptureReply, Hub, ShellPort};
    use boa_engine::builtins::promise::PromiseState;
    use std::sync::Arc;

    struct TestPort {
        asynchronous: bool,
    }

    impl ShellPort for TestPort {
        fn send(&self, _: crate::msg::ToShell) {}
        fn wake(&self) {}

        fn capture_page_async(
            &self,
            _: ContentsId,
            _: Option<CaptureRect>,
            reply: CaptureReply,
        ) -> Result<(), CaptureReply> {
            if self.asynchronous {
                // 独立测试运行时没有主线程事件泵，应答不会同步执行。
                drop(reply);
                Ok(())
            } else {
                Err(reply)
            }
        }

        fn capture_page(&self, _: ContentsId, _: Option<CaptureRect>) -> Option<NativeImage> {
            assert!(!self.asynchronous, "异步宿主不能退回阻塞路径");
            NativeImage::from_bitmap(&[255; 4], 1, 1, 1.)
        }
    }

    #[test]
    fn capture_falls_back_only_for_sync_ports_and_queues_excess_requests() {
        let hub = Hub::new(crate::ElectronOptions {
            app_path: std::env::temp_dir(),
            dark: false,
        });
        let mut runtime = verve::Runtime::new();
        let state = crate::api::install_state(&mut runtime, hub.clone());
        let context = runtime.context();
        let capture = |context: &mut Context, contents| {
            let result = state.calls.capture(context, contents, None).unwrap();
            JsPromise::from_object(result.as_object().unwrap().clone()).unwrap()
        };
        hub.set_shell(Arc::new(TestPort {
            asynchronous: false,
        }));
        let PromiseState::Fulfilled(image) = capture(context, 2).state() else {
            panic!("同步宿主应直接返回结果");
        };
        assert!(
            !crate::api::native_image::image_of(&image)
                .unwrap()
                .is_empty()
        );
        hub.set_shell(Arc::new(TestPort { asynchronous: true }));
        for _ in 0..MAX_CAPTURES {
            assert!(matches!(capture(context, 2).state(), PromiseState::Pending));
        }
        let extra = capture(context, 3);
        let cancelled = capture(context, 2);
        let last = capture(context, 3);
        let calls = &state.calls;
        assert_eq!(calls.captures.borrow().len(), MAX_CAPTURES);
        assert_eq!(calls.queued.borrow().len(), 3);
        assert!(matches!(extra.state(), PromiseState::Pending));
        let old = calls.captures.borrow().keys().next().unwrap().1;
        let next = calls.queued.borrow().front().unwrap().call;
        calls.captured(context, 2, old, None);
        assert!(calls.captures.borrow().contains_key(&(3, next)));
        assert_eq!(calls.captures.borrow().len(), MAX_CAPTURES);
        let stale = calls.captures.borrow().keys().next().unwrap().1;
        calls.fail(context, 2);
        assert!(matches!(cancelled.state(), PromiseState::Fulfilled(_)));
        assert!(calls.queued.borrow().is_empty());
        assert_eq!(calls.captures.borrow().len(), 2);
        calls.captured(context, 2, stale, None);
        assert!(matches!(last.state(), PromiseState::Pending));
        let bitmap = NativeImage::from_bitmap(&[255; 4], 1, 1, 1.).unwrap();
        calls.captured(context, 3, next, Some(bitmap));
        let PromiseState::Fulfilled(image) = extra.state() else {
            panic!("排队截图应正常完成");
        };
        assert!(
            !crate::api::native_image::image_of(&image)
                .unwrap()
                .is_empty()
        );
        calls.fail(context, 3);
        assert!(calls.captures.borrow().is_empty());
    }

    #[test]
    fn captures_ignore_script_replies_and_late_results_after_navigation() {
        let context = &mut Context::default();
        let calls = Calls::default();
        let (first, resolve) = JsPromise::new_pending(context);
        calls.captures.borrow_mut().insert((2, 17), resolve);
        let (other, resolve) = JsPromise::new_pending(context);
        calls.captures.borrow_mut().insert((3, 18), resolve);
        calls.answer(context, 2, 17, Ok(Cloned::undefined()));
        calls.captured(context, 3, 17, None);
        assert!(matches!(first.state(), PromiseState::Pending));
        calls.fail(context, 2);
        let bitmap = NativeImage::from_bitmap(&[255; 4], 1, 1, 1.).unwrap();
        calls.captured(context, 2, 17, Some(bitmap.clone()));
        let PromiseState::Fulfilled(empty) = first.state() else {
            panic!("关闭时应返回空图");
        };
        assert!(
            crate::api::native_image::image_of(&empty)
                .unwrap()
                .is_empty()
        );
        assert!(matches!(other.state(), PromiseState::Pending));
        calls.captured(context, 3, 18, Some(bitmap));
        let PromiseState::Fulfilled(image) = other.state() else {
            panic!("另一窗口应正常完成截图");
        };
        assert!(
            !crate::api::native_image::image_of(&image)
                .unwrap()
                .is_empty()
        );
        assert!(calls.captures.borrow().is_empty());
    }

    #[test]
    fn only_the_requested_page_can_answer_an_execution() {
        let context = &mut Context::default();
        let calls = Calls::default();
        let (promise, settle) = JsPromise::new_pending(context);
        calls.waiting.borrow_mut().insert((2, 17), settle);
        calls.answer(context, 1, 17, Ok(Cloned::undefined()));
        assert!(matches!(promise.state(), PromiseState::Pending));
        calls.answer(context, 2, 17, Ok(Cloned::undefined()));
        assert!(matches!(promise.state(), PromiseState::Fulfilled(_)));
        assert!(calls.waiting.borrow().is_empty());
    }
}
