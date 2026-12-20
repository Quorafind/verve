//! Core `Set` backing storage (`OrderedSet`) and `SetIterator`.
//!
//! ECMAScript `Set` constructor and `Set.prototype.*` live in `boa_builtins::set`.

#[doc(hidden)]
#[allow(missing_docs, unreachable_pub)]
pub mod set_iterator;

pub mod ordered_set;

use self::ordered_set::{OrderedSet, SetLock};
use crate::{Context, JsResult, JsValue, js_error};

#[doc(hidden)]
pub use set_iterator::SetIterator;

/// Core `Set` helper namespace.
#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct Set;

impl Set {
    /// Calls `f` for each live entry in the `Set`.
    pub(crate) fn for_each_native<F>(this: &JsValue, mut f: F) -> JsResult<()>
    where
        F: FnMut(JsValue) -> JsResult<()>,
    {
        let set = this.as_object();
        let set = set
            .and_then(|obj| obj.downcast::<OrderedSet>().ok())
            .ok_or_else(|| {
                js_error!(
                    TypeError: "method `Set.prototype.forEach` called on incompatible receiver"
                )
            })?;
        let _lock = SetLock::new(&set);

        let mut index = 0;
        loop {
            let v = {
                let set = set.borrow();
                let set = set.data();

                if index >= set.full_len() {
                    return Ok(());
                }

                let value = set.get_index(index);
                index += 1;
                value
            };

            if let Some(v) = v {
                f(v)?;
            }
        }
    }
}

#[allow(dead_code)]
const _: fn(&mut Context) = |_| {};
