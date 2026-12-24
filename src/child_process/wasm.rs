//! Minimal `child_process` stub for `wasm32` where OS process spawning is unavailable.

use boa_engine::{Context, JsObject, JsResult, JsValue};

use crate::native::object;
use crate::network::reactor::{Event, Id};

#[derive(Debug)]
pub(crate) struct Flow;
#[derive(Debug)]
pub(crate) struct Io;
#[derive(Debug)]
pub(crate) struct Process;
#[derive(Debug)]
pub(crate) struct ExportedHandle;
#[derive(Debug, Clone, Copy)]
pub(crate) enum HandleKind {}

pub(crate) fn module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    Ok(object(context).into())
}

pub(crate) fn join_parent(_context: &mut Context) -> JsResult<()> {
    Ok(())
}

pub(crate) fn deliver(
    _id: Id,
    _target: &JsObject,
    _event: Event,
    _context: &mut Context,
) -> JsResult<()> {
    Ok(())
}

pub(crate) fn process_kill(_args: &[JsValue], _context: &mut Context) -> JsResult<Option<JsValue>> {
    Ok(None)
}
