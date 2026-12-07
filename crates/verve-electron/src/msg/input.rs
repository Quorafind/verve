//! What a person did to a window, as the page under it is told, and the view the shell reads back.
//!
//! These shared page-level protocol types live in [`verve_page::input`] and are re-exported here
//! under Electron's traditional names so existing callers and tests stay unchanged.

pub use verve_page::{
    CompositionEvent, DragInput, PageInput as ToRendererInput, PageView as RendererView,
    PointerKind,
};
