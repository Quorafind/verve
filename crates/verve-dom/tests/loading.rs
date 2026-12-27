//! Consolidated HTML/script loader, frames, realms, worlds, and framework integration tests.

mod common;

#[path = "loading/async_links.rs"]
mod async_links;
#[path = "loading/charset.rs"]
mod charset;
#[path = "loading/coalesced_styles.rs"]
mod coalesced_styles;
#[path = "loading/download_link.rs"]
mod download_link;
#[path = "loading/dsh.rs"]
mod dsh;
#[path = "loading/dynamic_import.rs"]
mod dynamic_import;
#[path = "loading/frame_realms.rs"]
mod frame_realms;
#[path = "loading/frames.rs"]
mod frames;
#[path = "loading/load.rs"]
mod load;
#[path = "loading/react.rs"]
mod react;
#[path = "loading/react_dev.rs"]
mod react_dev;
#[path = "loading/realm_grants.rs"]
mod realm_grants;
#[path = "loading/resource_timing.rs"]
mod resource_timing;
#[path = "loading/stream.rs"]
mod stream;
#[path = "loading/turndown.rs"]
mod turndown;
#[path = "loading/worlds.rs"]
mod worlds;
