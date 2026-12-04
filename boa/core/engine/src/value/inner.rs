//! Module implementing the operations for the inner value of a `[super::JsValue]`.
use cfg_if::cfg_if;

cfg_if!(
    if #[cfg(feature = "jsvalue-enum")] {
        mod legacy;
        pub(crate) use legacy::EnumBasedValue as InnerValue;
        pub(crate) use legacy::{
            clone_bigint_leaf, clone_string_leaf, clone_symbol_leaf, pack_bigint_leaf,
            pack_string_leaf, pack_symbol_leaf, release_external_leaf, retain_external_leaf,
        };
    } else {
        mod nan_boxed;
        pub(crate) use nan_boxed::NanBoxedValue as InnerValue;
        pub(crate) use nan_boxed::{
            clone_bigint_leaf, clone_string_leaf, clone_symbol_leaf, pack_bigint_leaf,
            pack_string_leaf, pack_symbol_leaf, release_external_leaf, retain_external_leaf,
        };
    }
);
