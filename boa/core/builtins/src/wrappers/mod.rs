//! Rust API wrappers for built-in ECMAScript objects hosted in `boa_builtins`.

mod jsarraybuffer;
mod jsdataview;
mod jsdate;
mod jssharedarraybuffer;
mod jstypedarray;
mod jsweakmap;
mod jsweakset;

pub use jsarraybuffer::*;
pub use jsdataview::*;
pub use jsdate::JsDate;
pub use jssharedarraybuffer::*;
pub use jstypedarray::*;
pub use jsweakmap::JsWeakMap;
pub use jsweakset::JsWeakSet;

use boa_core::{Context, JsResult, JsValue, value::TryIntoJs};

macro_rules! impl_try_into_js_by_from {
    ($t:ty) => {
        impl TryIntoJs for $t {
            fn try_into_js(&self, _context: &mut Context) -> JsResult<JsValue> {
                Ok(JsValue::from(self.clone()))
            }
        }
    };
    [$($ts:ty),+ $(,)?] => {
        $(impl_try_into_js_by_from!($ts);)+
    };
}

impl_try_into_js_by_from![
    JsArrayBuffer,
    JsDataView,
    JsSharedArrayBuffer,
    JsInt8Array,
    JsInt16Array,
    JsInt32Array,
    JsUint8Array,
    JsUint16Array,
    JsUint32Array,
    JsFloat32Array,
    JsFloat64Array,
];
