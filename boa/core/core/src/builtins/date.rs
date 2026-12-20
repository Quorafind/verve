//! Core `JsData` representation for ECMAScript `Date` objects.
//!
//! Builtin constructor, static methods, and `Date.prototype` methods live in `boa_builtins::date`.

use boa_heap::Trace;

use crate::{Context, JsData};

/// The internal representation of a `Date` object.
#[derive(Debug, Copy, Clone, Trace, JsData)]
#[boa_heap(empty)]
pub struct Date(
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub f64,
);

impl Date {
    /// Creates a new `Date` from an ECMAScript time value in milliseconds.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub const fn new(dt: f64) -> Self {
        Self(dt)
    }

    /// Returns the raw ECMAScript time value in milliseconds (may be `NaN`).
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub const fn value(self) -> f64 {
        self.0
    }

    /// Sets the raw ECMAScript time value in milliseconds.
    #[doc(hidden)]
    #[inline]
    pub const fn set_value(&mut self, dt: f64) {
        self.0 = dt;
    }

    /// Creates a new `Date` from the current UTC time of the host.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn utc_now(context: &mut Context) -> Self {
        Self(context.clock().system_time_millis() as f64)
    }

    /// Formats this date as an ISO 8601 string for display purposes.
    ///
    /// Returns `None` if the date value is not finite (i.e. `Invalid Date`).
    #[doc(hidden)]
    #[must_use]
    pub fn to_iso_display(self) -> Option<String> {
        (super::hooks::hooks().date_to_iso_display)(self.0)
    }
}
