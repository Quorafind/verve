use std::cell::RefCell;
use std::rc::Rc;

use boa_engine::{
    Context, JsError, JsObject,
    builtins::promise::{OperationType, Promise, PromiseState},
    context::HostHooks,
    object::builtins::JsPromise,
};

pub(crate) struct Hooks;

#[derive(Default)]
struct PendingRejections(RefCell<Vec<JsObject>>);

impl HostHooks for Hooks {
    fn promise_rejection_tracker(
        &self,
        promise: &JsObject<Promise>,
        operation: OperationType,
        context: &mut Context,
    ) {
        let pending = match context.get_data::<Rc<PendingRejections>>() {
            Some(pending) => pending.clone(),
            None => {
                let pending = Rc::new(PendingRejections::default());
                context.insert_data(pending.clone());
                pending
            }
        };
        let promise = promise.clone().upcast();
        let mut queue = pending.0.borrow_mut();
        match operation {
            OperationType::Reject => queue.push(promise),
            OperationType::Handle => queue.retain(|item| !JsObject::equals(item, &promise)),
        }
    }
}

pub(crate) fn report_rejections(context: &mut Context) -> bool {
    let Some(pending) = context.get_data::<Rc<PendingRejections>>() else {
        return false;
    };
    let queue = pending.0.take();
    if queue.is_empty() {
        return false;
    }
    for promise in queue {
        if let Ok(PromiseState::Rejected(reason)) =
            JsPromise::from_object(promise).map(|value| value.state())
        {
            let error = JsError::from_opaque(reason);
            crate::uncaught::console_uncaught(context, "Uncaught (in promise)", &error);
        }
    }
    true
}
