//! Consolidated worlds, workers, node:vm, isolate, and embedder hook integration tests.

mod common;

#[path = "isolation/embedder_hooks.rs"]
mod embedder_hooks;
#[path = "isolation/isolate.rs"]
mod isolate;
#[path = "isolation/remote_port.rs"]
mod remote_port;
#[path = "isolation/vm.rs"]
mod vm;
#[path = "isolation/worker.rs"]
mod worker;
#[path = "isolation/worker_confinement.rs"]
mod worker_confinement;
#[path = "isolation/worker_source.rs"]
mod worker_source;
#[path = "isolation/world_modules.rs"]
mod world_modules;
#[path = "isolation/worlds.rs"]
mod worlds;
