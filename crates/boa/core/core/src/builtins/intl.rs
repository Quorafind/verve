//! Core `Intl` internal state (`JsData`).
//!
//! ECMAScript Internationalization API constructors and formatters live in `boa_builtins::intl`.

use boa_heap::Trace;

use crate::{JsData, js_string, symbol::JsSymbol};

/// JavaScript `Intl` object.
#[derive(Debug, Clone, Trace, JsData)]
#[boa_heap(empty)]
pub struct Intl {
    fallback_symbol: JsSymbol,
}

impl Intl {
    /// Gets this realm's `Intl` object's `[[FallbackSymbol]]` slot.
    #[must_use]
    pub fn fallback_symbol(&self) -> JsSymbol {
        self.fallback_symbol.clone()
    }

    pub(crate) fn new() -> Option<Self> {
        let fallback_symbol = JsSymbol::new(Some(js_string!("IntlLegacyConstructedSymbol")))?;
        Some(Self { fallback_symbol })
    }
}
