//! Scoped integration tests for `verve-page` (`PageLayout`, `PageImages`, `MediaFetchBroker`,
//! and person input dispatch).

#[path = "page/images.rs"]
mod images;
#[path = "page/input.rs"]
mod input;
#[path = "page/layout.rs"]
mod layout;
#[path = "page/media_broker.rs"]
mod media_broker;
