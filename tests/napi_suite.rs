//! Consolidated root CLI N-API addon loading and ecosystem gap tests.

mod common;

#[path = "napi_suite/napi.rs"]
mod napi;
#[path = "napi_suite/napi_gaps.rs"]
mod napi_gaps;
