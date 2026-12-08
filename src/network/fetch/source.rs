//! Where a hop's answer is read from: Node's `IncomingMessage`, when the hop went out on the
//! realm's own `ClientRequest`, or the realm's [`Transport`](crate::transport::Transport). The
//! fetch uses the answer in a few ways only, and each means one thing for the message and
//! another for the transport.

use boa_engine::heap::{HeapObj, HeapVal};
use boa_engine::{Context, JsObject, JsResult, JsValue};

use super::{BodyListener, flight, on_body_data, on_body_end, on_body_error, with};
use crate::native::{closure, invoke, js_text};

/// A hop's answer, as the fetch holds it between its head and its end.
#[derive(Clone)]
pub(super) enum Source {
    /// The message of the `ClientRequest` the hop went out on.
    Message(JsValue),
    /// The hop the realm's transport carries, by the id it was sent with.
    Transport(u64),
}

impl Source {
    /// Nobody will read the rest of the answer. A message is read through and dropped, so its
    /// connection goes back to the pool; a transport is told to stop, and closes the connection
    /// if the body was not at its end.
    pub(super) fn drain(&self, cx: &mut Context) -> JsResult<()> {
        match self {
            Self::Message(message) => {
                let ignore = crate::native::function(cx, "", 1, |_, _, _| Ok(JsValue::undefined()));
                invoke(message, "on", &[js_text("error"), ignore.into()], cx)?;
                invoke(message, "resume", &[], cx)?;
            }
            Self::Transport(id) => flight::cancel(*id, cx),
        }
        Ok(())
    }

    /// The reader wants more of the body: a paused message flows again, and the transport is
    /// asked for one more chunk.
    pub(super) fn resume(&self, cx: &mut Context) -> JsResult<()> {
        match self {
            Self::Message(message) => {
                invoke(message, "resume", &[], cx)?;
            }
            Self::Transport(id) => flight::pull(*id, cx),
        }
        Ok(())
    }

    /// Makes the body's pieces reach `fetch`: a message's `data`, `end` and `error` are listened
    /// to, and a transport's chunks come as the reader pulls, after any it sent unasked.
    pub(super) fn attach(&self, fetch: &JsObject, cx: &mut Context) -> JsResult<()> {
        match self {
            Self::Message(message) => {
                with(fetch, |f| {
                    f.message = HeapVal::from_js_value(message.clone())
                });
                for (event, listener) in [
                    ("data", on_body_data as BodyListener),
                    ("end", on_body_end),
                    ("error", on_body_error),
                ] {
                    let listener =
                        closure(cx, "", 1, listener, HeapObj::from_js_object(fetch.clone()));
                    invoke(message, "on", &[js_text(event), listener.into()], cx)?;
                }
            }
            Self::Transport(id) => {
                with(fetch, |f| f.hop.paused = true);
                flight::attach(*id, cx);
            }
        }
        Ok(())
    }

    /// The response is in its reader's hands. What a transport said of the body before it had
    /// a stream (its end, when it needed no pull) is heard now.
    pub(super) fn handed_over(&self, cx: &mut Context) -> JsResult<()> {
        match self {
            Self::Message(_) => Ok(()),
            Self::Transport(id) => flight::replay(*id, cx),
        }
    }
}
