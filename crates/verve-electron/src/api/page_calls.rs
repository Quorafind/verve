//! The scripts the main process has asked a page to run and not had an answer to: each is a
//! promise (`executeJavaScript`, a frame's `executeJavaScript`) that the page's
//! [`FromRenderer::ExecuteJavaScriptReply`] settles, or that fails once the page is gone.
//!
//! [`FromRenderer::ExecuteJavaScriptReply`]: crate::msg::FromRenderer::ExecuteJavaScriptReply

use std::cell::RefCell;
use std::collections::BTreeMap;

use boa_engine::builtins::promise::ResolvingFunctions;
use boa_engine::object::builtins::JsPromise;
use boa_engine::{Context, JsResult, JsValue};
use verve::clone::Cloned;

use crate::ids::ContentsId;
use crate::ipc;
use crate::msg::ToRenderer;

use super::web_frame::SCRIPT_FAILED;

/// 按页面和调用号共同定位应答。其他渲染器的同号消息不能取走等待中的 promise。
#[derive(Default)]
pub(crate) struct Calls {
    waiting: RefCell<BTreeMap<(ContentsId, u64), ResolvingFunctions>>,
}

impl Calls {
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
        let gone: Vec<u64> = {
            let waiting = self.waiting.borrow();
            waiting
                .range((contents, 0)..=(contents, u64::MAX))
                .map(|(&(_, call), _)| call)
                .collect()
        };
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
    use boa_engine::builtins::promise::PromiseState;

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
