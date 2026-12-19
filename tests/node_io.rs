//! Consolidated Node.js crypto, streams, and child_process integration tests.

mod common;

#[path = "node_io/child_process.rs"]
mod child_process;
#[path = "node_io/crypto.rs"]
mod crypto;
#[path = "node_io/crypto_asymmetric.rs"]
mod crypto_asymmetric;
#[path = "node_io/crypto_encrypted.rs"]
mod crypto_encrypted;
#[path = "node_io/crypto_x509.rs"]
mod crypto_x509;
#[path = "node_io/stream.rs"]
mod stream;
#[path = "node_io/stream_web.rs"]
mod stream_web;
#[path = "node_io/streams.rs"]
mod streams;
