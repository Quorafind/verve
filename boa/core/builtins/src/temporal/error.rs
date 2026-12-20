use temporal_rs::error::{ErrorKind, TemporalError};

use boa_core::{JsError, JsNativeError, JsResult};

/// Converts a [`TemporalError`] into a [`JsNativeError`].
#[cfg_attr(feature = "native-backtrace", track_caller)]
pub(crate) fn temporal_native_err(value: TemporalError) -> JsNativeError {
    match value.kind() {
        ErrorKind::Range | ErrorKind::Syntax => {
            JsNativeError::range().with_message(value.into_message().to_owned())
        }
        ErrorKind::Type => JsNativeError::typ().with_message(value.into_message().to_owned()),
        ErrorKind::Generic => JsNativeError::error().with_message(value.into_message().to_owned()),
        ErrorKind::Assert => JsNativeError::error().with_message("internal engine error"),
    }
}

/// Converts a [`TemporalError`] into a [`JsError`].
#[cfg_attr(feature = "native-backtrace", track_caller)]
pub(crate) fn temporal_err(value: TemporalError) -> JsError {
    temporal_native_err(value).into()
}

/// Extension trait converting `Result<T, TemporalError>` into `JsResult<T>`.
pub(crate) trait TemporalResultExt<T> {
    fn into_js(self) -> JsResult<T>;
}

impl<T> TemporalResultExt<T> for Result<T, TemporalError> {
    #[cfg_attr(feature = "native-backtrace", track_caller)]
    #[inline]
    fn into_js(self) -> JsResult<T> {
        self.map_err(temporal_err)
    }
}
