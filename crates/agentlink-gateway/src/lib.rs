//! Runtime gateway for Agent Link Companion (WP-04).
//!
//! The hub binary is expected to construct a [`Gateway`] and leave it running.
//! Agent processes are started through [`AgentFactory`] so tests (and the
//! process supervisor) can substitute their own implementation. The
//! [`StdioAgentFactory`] speaks newline-delimited ACP JSON-RPC on stdin/stdout.
//!
//! # Integration
//!
//! Wire types live in [`protocol_shim`] and follow the spec's Hub protocol
//! section. Swap that module for `agentlink-protocol` when Foundation lands it.
//! This crate does not edit `agentlink-hub`; call [`Gateway::start`] from the
//! hub and map tray actions onto [`Gateway::pause_remote`],
//! [`Gateway::resume_remote`], [`Gateway::approve_permission`], and
//! [`Gateway::subscribe`].
//!
//! # Assumptions
//!
//! - `allowed_roots: None` accepts any existing directory as a session cwd.
//!   The hub should set `Some` in production. Filesystem and terminal `cwd`
//!   checks still jail the agent to that session directory.
//! - A runtime is `ready` while a phone socket is attached and no turn is in
//!   flight, `idle` when no phone is attached and no turn is in flight, and
//!   `detached` when the phone is gone but a turn (including a permission
//!   prompt) is still running. Only `idle` is reaped, after
//!   `detached_idle_ttl` (default 60 minutes).
//! - ACP `terminal/create` `command` may be a system executable outside the
//!   session root. The working directory is confined; argument strings are not
//!   path-checked.
//! - Permission prompts default to [`PermissionAudience::Both`] (phone and tray).
//! - PTY phone streams (`mode: pty`) return HTTP 501. ConPTY belongs to WP-07.
//! - Runtimes are not restored across hub restarts. `loadSession` from the
//!   agent's initialize result is reported on [`RuntimeInfo`] so the hub can
//!   decide later.
//! - WebSocket keepalive is a protocol Ping every 25 seconds. A phone
//!   `{"t":"ping"}` is answered with an unsequenced `{"t":"pong"}` that is not
//!   replayed.
//! - The remote listener stays bound while paused and answers HTTP 503, so a
//!   tunnel probe gets "paused" instead of a connection refusal. Local and LAN
//!   listeners are untouched.

#![forbid(unsafe_code)]

mod agent;
mod agents;
mod assignments;
mod audit;
mod auth;
mod error;
mod events;
mod fake;
mod fs;
mod http_client;
mod mcp;
mod paths;
mod portal;
mod protocol_shim;
mod providers;
mod redact;
mod remote;
mod replay;
mod runtime;
mod scope;
mod server;
mod telemetry;
mod terminal;

pub use agent::{
    AgentCommand, AgentFactory, AgentSpawn, CommandLine, SpawnedAgent, StaticCommands,
    StdioAgentFactory,
};
pub use agents::{
    resolve_workspace, HttpOpenBot, HttpOpenCode, OpenBotApi, OpenBotPolicy, OpenBotTask,
    OpenBotTaskRequest, OpenCodeApi, OpenCodeTask, OpenCodeTaskRequest,
};
pub use assignments::{
    AgentAssignment, AssignmentStore, FileAssignmentStore, MemoryAssignmentStore,
};
pub use audit::AuditLog;
pub use auth::{Authenticator, DeviceIdentity, MapAuthenticator};
pub use error::GatewayError;
pub use events::{GatewayEvent, PermissionAudience};
pub use fake::{FakeAcpAgent, PromptMode};
pub use http_client::{HttpAuth, HttpRequest, HttpResponse, HttpTransport, LoopbackHttp};
pub use paths::{default_log_dir, default_state_dir};
pub use protocol_shim::{ClientFrame, RuntimeMode, RuntimeState};
pub use providers::{
    Capabilities, LlamaCppAdapter, LmStudioAdapter, ModelRecord, OllamaAdapter, ProviderAdapter,
    ProviderKind, ProviderRegistry, ProviderSnapshot, PythonProbe, UnslothAdapter,
};
pub use remote::{
    router as v1_router, router_with_routes as v1_router_with_routes, serve_loopback as serve_v1,
    serve_loopback_listener as serve_v1_listener,
    serve_loopback_listener_with_routes as serve_v1_listener_with_routes, Limits, RemoteState,
};
pub use runtime::{PendingPermissionInfo, PermissionOptionInfo, RuntimeInfo};
pub use scope::{
    ChainAuthenticator, MapScopedAuthenticator, OwnerKeyAuthenticator, Scope, ScopedAuthenticator,
    ScopedPrincipal,
};
pub use server::{Gateway, GatewayConfig, PauseFor, RemoteStatus};
pub use telemetry::{
    plan_vram_from, GpuSample, HostMetrics, SystemTelemetry, TelemetrySnapshot, TelemetrySource,
    VramPlan,
};
