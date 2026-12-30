//! What a page's workers have of the web platform beyond the runtime's own (`docs/xhr.md` step
//! 8): `XMLHttpRequest` and its classes. A worker's realm gets a state as a document's, with no
//! document to show: the worker's address is its URL and origin, what its requests go out
//! with and resolve against; it has no loader, no cookie store and no frames, and its requests
//! go out on the worker's own network, which its page's embedder granted it.

use std::cell::RefCell;
use std::rc::Rc;

use boa_engine::JsResult;

use crate::bind;
use crate::state::{Shared, State};

/// Sets up the realm of a page's worker, whose address is `url`: what the kernel runs on the
/// worker's thread before its script (see [`verve::Runtime::set_worker_setup`]).
pub(crate) fn install(runtime: &mut verve::Runtime, url: Option<&url::Url>) -> Result<(), String> {
    let url = match url {
        Some(url) => url.clone(),
        None => url::Url::parse("about:blank").map_err(|e| e.to_string())?,
    };
    // Its requests may not set the headers only the browser sets, nor read `Set-Cookie`.
    runtime.set_web_page(true);
    runtime.set_secure_context_check(|context| {
        let state = crate::state::shared(context);
        state
            .try_borrow()
            .is_ok_and(|s| s.schemes.is_secure(&s.url))
    });
    let context = runtime.context();
    let mut state = State::new(url);
    state.worker = true;
    let state: Shared = Rc::new(RefCell::new(state));
    context.insert_data(state);
    let installed = (|| -> JsResult<()> {
        bind::events::register_base_events(context)?;
        // Its `fetch` and `XMLHttpRequest` resolve against its address and go out from its
        // origin, as a page's do from the window's.
        bind::fetch::install(context)?;
        bind::xhr::install(context)
    })();
    installed.map_err(|error| verve::describe(context, &error))
}
