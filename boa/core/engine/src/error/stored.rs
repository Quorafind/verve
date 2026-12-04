//! In-heap error representation that stores opaque values in [`HeapVal`] slots instead of
//! rooted [`JsValue`] handles, preventing cross-heap strong-root cycles across the J1 cutover.

use std::borrow::Cow;

use boa_gc::{Finalize, Trace};

use crate::{
    heap::HeapVal,
    realm::Realm,
    vm::shadow_stack::{Backtrace, ErrorStack},
};

use super::{
    EngineError, IgnoreEq, JsError, JsNativeError, JsNativeErrorKind, PanicError, Repr,
    RuntimeLimitError,
};

/// In-heap mirror of [`JsError`] whose opaque payloads are held as [`HeapVal`] slots.
#[derive(Debug, Clone, Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
pub(crate) struct StoredError {
    inner: StoredRepr,
    backtrace: Option<Backtrace>,
}

#[derive(Debug, Clone, Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
enum StoredRepr {
    Opaque(HeapVal),
    Native(Box<StoredNativeError>),
    Engine(StoredEngineError),
}

#[derive(Debug, Clone, Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
struct StoredNativeError {
    kind: StoredNativeErrorKind,
    #[unsafe_ignore_trace]
    message: Cow<'static, str>,
    cause: Option<Box<StoredError>>,
    realm: Option<Realm>,
    #[unsafe_ignore_trace]
    stack: IgnoreEq<ErrorStack>,
}

#[derive(Debug, Clone, Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
enum StoredNativeErrorKind {
    Aggregate(Vec<StoredError>),
    Error,
    Eval,
    Range,
    Reference,
    Syntax,
    Type,
    Uri,
}

#[derive(Debug, Clone, Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
#[allow(variant_size_differences)]
enum StoredEngineError {
    #[cfg(feature = "fuzz")]
    NoInstructionsRemain,
    RuntimeLimit(RuntimeLimitError),
    Panic(StoredPanicError),
}

#[derive(Debug, Clone, Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
struct StoredPanicError {
    #[unsafe_ignore_trace]
    message: Box<str>,
    source: Option<Box<StoredError>>,
}

impl StoredError {
    /// Converts a rooted [`JsError`] into an in-heap [`StoredError`].
    #[must_use]
    pub(crate) fn from_js_error(error: JsError) -> Self {
        Self {
            inner: match error.inner {
                Repr::Opaque(val) => StoredRepr::Opaque(HeapVal::from_js_value(val)),
                Repr::Native(native) => StoredRepr::Native(Box::new(Self::store_native(*native))),
                Repr::Engine(engine) => StoredRepr::Engine(Self::store_engine(engine)),
            },
            backtrace: error.backtrace,
        }
    }

    /// Consumes this in-heap error and materializes a rooted [`JsError`].
    #[must_use]
    pub(crate) fn into_js_error(self) -> JsError {
        JsError {
            inner: match self.inner {
                StoredRepr::Opaque(val) => Repr::Opaque(val.into_js_value()),
                StoredRepr::Native(native) => Repr::Native(Box::new(Self::load_native(*native))),
                StoredRepr::Engine(engine) => Repr::Engine(Self::load_engine(engine)),
            },
            backtrace: self.backtrace,
        }
    }

    /// Clones this in-heap error into a rooted [`JsError`].
    #[must_use]
    pub(crate) fn to_js_error(&self) -> JsError {
        self.clone().into_js_error()
    }

    fn store_native(native: JsNativeError) -> StoredNativeError {
        let kind = match native.kind {
            JsNativeErrorKind::Aggregate(errors) => StoredNativeErrorKind::Aggregate(
                errors.into_iter().map(Self::from_js_error).collect(),
            ),
            JsNativeErrorKind::Error => StoredNativeErrorKind::Error,
            JsNativeErrorKind::Eval => StoredNativeErrorKind::Eval,
            JsNativeErrorKind::Range => StoredNativeErrorKind::Range,
            JsNativeErrorKind::Reference => StoredNativeErrorKind::Reference,
            JsNativeErrorKind::Syntax => StoredNativeErrorKind::Syntax,
            JsNativeErrorKind::Type => StoredNativeErrorKind::Type,
            JsNativeErrorKind::Uri => StoredNativeErrorKind::Uri,
        };
        StoredNativeError {
            kind,
            message: native.message,
            cause: native.cause.map(|c| Box::new(Self::from_js_error(*c))),
            realm: native.realm,
            stack: native.stack,
        }
    }

    fn load_native(native: StoredNativeError) -> JsNativeError {
        let kind = match native.kind {
            StoredNativeErrorKind::Aggregate(errors) => {
                JsNativeErrorKind::Aggregate(errors.into_iter().map(Self::into_js_error).collect())
            }
            StoredNativeErrorKind::Error => JsNativeErrorKind::Error,
            StoredNativeErrorKind::Eval => JsNativeErrorKind::Eval,
            StoredNativeErrorKind::Range => JsNativeErrorKind::Range,
            StoredNativeErrorKind::Reference => JsNativeErrorKind::Reference,
            StoredNativeErrorKind::Syntax => JsNativeErrorKind::Syntax,
            StoredNativeErrorKind::Type => JsNativeErrorKind::Type,
            StoredNativeErrorKind::Uri => JsNativeErrorKind::Uri,
        };
        JsNativeError {
            kind,
            message: native.message,
            cause: native.cause.map(|c| Box::new(c.into_js_error())),
            realm: native.realm,
            stack: native.stack,
        }
    }

    fn store_engine(engine: EngineError) -> StoredEngineError {
        match engine {
            #[cfg(feature = "fuzz")]
            EngineError::NoInstructionsRemain => StoredEngineError::NoInstructionsRemain,
            EngineError::RuntimeLimit(limit) => StoredEngineError::RuntimeLimit(limit),
            EngineError::Panic(panic) => StoredEngineError::Panic(StoredPanicError {
                message: panic.message,
                source: panic.source.map(|s| Box::new(Self::from_js_error(*s))),
            }),
        }
    }

    fn load_engine(engine: StoredEngineError) -> EngineError {
        match engine {
            #[cfg(feature = "fuzz")]
            StoredEngineError::NoInstructionsRemain => EngineError::NoInstructionsRemain,
            StoredEngineError::RuntimeLimit(limit) => EngineError::RuntimeLimit(limit),
            StoredEngineError::Panic(panic) => EngineError::Panic(PanicError {
                message: panic.message,
                source: panic.source.map(|s| Box::new(s.into_js_error())),
            }),
        }
    }
}
