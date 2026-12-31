//! Chrome-compatible extension runtime, APIs, and multi-layer sandbox for Verve.
//!
//! Zero GUI dependencies: embedders (`verve-browser`, headless test harnesses, or future
//! `verve-electron` sessions) implement [`ExtensionHost`] and drive [`ExtensionManager`].

pub mod api;
pub mod dnr;
pub mod host;
pub mod i18n;
pub mod id;
pub mod ipc;
pub mod manager;
pub mod manifest;
pub mod match_pattern;
pub mod memory;
pub mod package;
pub mod sandbox;
pub mod storage;

pub use dnr::{
    DnrDecision, DnrEngine, DnrRule, HeaderOperation, ModifyHeaderInfo, RemoteDnrClient,
};
pub use host::{ExtensionHost, InMemoryExtensionHost};
pub use i18n::{I18nCatalog, SerializedI18nMessage};
pub use id::{ExtensionId, InvalidExtensionId};
pub use ipc::{
    ActionState, AlarmInfo, ContentIpcClient, ContentScriptBundle, ContextMenuClickInfo,
    ContextMenuItem, CookieFilter, CookieRecord, CookieSetDetails, CssInjection,
    DynamicScriptInjection, ExtensionMessage, HostRpcReply, HostToRenderer, IpcMessageRouter,
    IpcStorageClient, MAX_EXTENSION_BUNDLES, MAX_EXTENSION_IPC_BYTES, MAX_INFLIGHT_EXTENSION_CALLS,
    MessageReply, MessageSender, PortDescriptor, PortPacket, RegisteredContentScript,
    RendererReply, RendererToHost, StorageOp, StorageReply, TabCreateProps, TabQuery, TabSnapshot,
    TabUpdateProps, WebRequestBlockingResponse, WebRequestDetails, decode_bounded_ipc,
    encode_bounded_ipc,
};
pub use manager::{ExtensionManager, ExtensionSummary};
pub use manifest::{ExecutionWorld, Manifest, ManifestVersion, RunAt};
pub use match_pattern::{MatchPattern, MatchPatternSet};
pub use memory::{
    ExtensionMemorySnapshot, MemoryEnforcementAction, MemoryPressureLevel, classify_pressure,
};
pub use package::{LoadedPackage, PackageFormat, build_stored_zip, load_package};
#[cfg(feature = "dom")]
pub use sandbox::world::{ContentScriptHost, IsolatedWorldSandbox};
pub use sandbox::{
    ApiPermission, BackgroundEvent, CapabilityGate, ChildSandboxGuard, EXTENSION_WORKER_ROLE,
    ExtensionCsp, ExtensionSandbox, ExtensionVfs, ExtensionWorkerProcess, NoopOsSandbox, OsSandbox,
    OsSandboxError, OsSandboxPolicy, OsSandboxReport, PlatformOsSandbox, RemoteVfsClient,
    ResourceQuota, SandboxContextKind, SandboxError, SandboxMetrics, SandboxMetricsSnapshot,
    SandboxPolicy, SandboxProfile, ServedResource, WorkerRpcReply, WorkerToHost,
    dispatch_worker_rpc, extension_os_policy, run_extension_worker, worker_entry_from_args,
};
pub use storage::{
    ExtensionStorage, RemoteStorageClient, StorageAccessLevel, StorageAreaKind, StorageChange,
    StorageChangedEvent,
};
