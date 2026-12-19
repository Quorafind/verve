//! Consolidated Web platform integration tests: events, messaging, origin, and IndexedDB.

#[path = "web/indexeddb.rs"]
mod indexeddb;
#[path = "web/origin.rs"]
mod origin;
#[path = "web/web_events.rs"]
mod web_events;
#[path = "web/web_messaging.rs"]
mod web_messaging;
