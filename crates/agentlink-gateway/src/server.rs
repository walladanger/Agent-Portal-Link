//! Loopback phone listener, optional LAN listener, and the pausable remote listener.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::sync::{broadcast, oneshot, watch, Mutex};

use crate::agent::AgentFactory;
use crate::audit::AuditLog;
use crate::auth::Authenticator;
use crate::error::GatewayError;
use crate::events::{GatewayEvent, PermissionAudience};
use crate::paths::{default_log_dir, default_state_dir};
use crate::protocol_shim::ClientFrame;
use crate::replay::SequencedFrame;
use crate::runtime::{self, CreateBody, RuntimeEntry, RuntimeInfo};

/// How long remote ingress stays closed. `Duration` covers 15 minutes and 1 hour.
/// `UntilResumed` stays closed until [`Gateway::resume_remote`].
#[derive(Debug, Clone, Copy)]
pub enum PauseFor {
    Duration(Duration),
    UntilResumed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteStatus {
    pub paused: bool,
    /// RFC3339 timestamp, or `None` when paused until the user resumes.
    pub paused_until: Option<String>,
}

pub struct GatewayConfig {
    pub local_addr: SocketAddr,
    pub remote_addr: SocketAddr,
    pub lan_addr: Option<SocketAddr>,
    pub agents: Arc<dyn AgentFactory>,
    pub auth: Arc<dyn Authenticator>,
    pub replay_dir: PathBuf,
    pub log_dir: PathBuf,
    /// `None` means the hub has not configured project roots and any existing
    /// directory is accepted. Set `Some` in production.
    pub allowed_roots: Option<Vec<PathBuf>>,
    pub keepalive: Duration,
    pub detached_idle_ttl: Duration,
    pub initialize_timeout: Duration,
    pub auth_timeout: Duration,
    pub max_replay_frames: usize,
    pub max_replay_bytes: usize,
    /// Total spill-file bytes a runtime may hold on disk before the oldest
    /// spilled records are dropped (F5).
    pub max_replay_spill_bytes: usize,
    /// How long `POST /v1/runtimes` waits for the session task to publish its
    /// first state before failing with 502 instead of returning an unready
    /// runtime (F3).
    pub ready_timeout: Duration,
    /// Maximum inbound phone text frames per connection per window (F4);
    /// a connection over the limit is closed with code 4429.
    pub ws_frame_limit: u32,
    /// Window for [`GatewayConfig::ws_frame_limit`].
    pub ws_frame_window: Duration,
    /// Test seam forwarded to [`crate::runtime::OpenParams`]; zero in
    /// production.
    pub session_start_delay: Duration,
    pub hub_version: String,
    pub protocol: String,
    pub permission_audience: PermissionAudience,
    pub log_acp_methods: bool,
}

impl GatewayConfig {
    pub fn new(agents: Arc<dyn AgentFactory>, auth: Arc<dyn Authenticator>) -> Self {
        Self {
            local_addr: SocketAddr::from(([127, 0, 0, 1], 18765)),
            remote_addr: SocketAddr::from(([127, 0, 0, 1], 18766)),
            lan_addr: None,
            agents,
            auth,
            replay_dir: default_state_dir().join("replay"),
            log_dir: default_log_dir(),
            allowed_roots: None,
            keepalive: Duration::from_secs(25),
            detached_idle_ttl: Duration::from_secs(60 * 60),
            initialize_timeout: Duration::from_secs(10),
            auth_timeout: Duration::from_secs(5),
            max_replay_frames: 10_000,
            max_replay_bytes: 20 * 1024 * 1024,
            max_replay_spill_bytes: 64 * 1024 * 1024,
            ready_timeout: Duration::from_secs(2),
            ws_frame_limit: 500,
            ws_frame_window: Duration::from_secs(1),
            session_start_delay: Duration::ZERO,
            hub_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol: "1".to_string(),
            permission_audience: PermissionAudience::Both,
            log_acp_methods: false,
        }
    }
}

struct PauseState {
    paused: bool,
    paused_until: Option<String>,
    generation: u64,
}

struct GatewayInner {
    config: GatewayConfig,
    runtimes: Mutex<HashMap<String, RuntimeEntry>>,
    events: broadcast::Sender<GatewayEvent>,
    pause: std::sync::Mutex<PauseState>,
    shutdown: watch::Sender<bool>,
    audit: AuditLog,
    revoked: Mutex<HashSet<String>>,
}

pub struct Gateway {
    inner: Arc<GatewayInner>,
    local_addr: SocketAddr,
    remote_addr: SocketAddr,
    lan_addr: Option<SocketAddr>,
}

impl Gateway {
    pub async fn start(config: GatewayConfig) -> Result<Self, GatewayError> {
        std::fs::create_dir_all(&config.replay_dir)?;
        std::fs::create_dir_all(&config.log_dir)?;
        let (events, _) = broadcast::channel(256);
        let (shutdown, _) = watch::channel(false);
        let inner = Arc::new(GatewayInner {
            audit: AuditLog::new(&config.log_dir),
            config,
            runtimes: Mutex::new(HashMap::new()),
            events,
            pause: std::sync::Mutex::new(PauseState {
                paused: false,
                paused_until: None,
                generation: 0,
            }),
            shutdown,
            revoked: Mutex::new(HashSet::new()),
        });

        let local_addr = serve(inner.clone(), inner.config.local_addr, Ingress::Local).await?;
        let remote_addr =
            match serve(inner.clone(), inner.config.remote_addr, Ingress::Remote).await {
                Ok(addr) => addr,
                Err(err) => {
                    let _ = inner.shutdown.send(true);
                    return Err(err);
                }
            };
        let lan_addr = if let Some(addr) = inner.config.lan_addr {
            match serve(inner.clone(), addr, Ingress::Lan).await {
                Ok(bound) => Some(bound),
                Err(err) => {
                    let _ = inner.shutdown.send(true);
                    return Err(err);
                }
            }
        } else {
            None
        };

        let reaper = inner.clone();
        tokio::spawn(async move { reaper.reap_loop().await });

        // F2: exited runtimes must leave the routing map, otherwise they stay
        // listable and attachable for the life of the hub.
        let exits = inner.clone();
        tokio::spawn(async move { exits.watch_exits().await });

        Ok(Self {
            inner,
            local_addr,
            remote_addr,
            lan_addr,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    pub fn lan_addr(&self) -> Option<SocketAddr> {
        self.lan_addr
    }

    pub fn remote_status(&self) -> RemoteStatus {
        self.inner.remote_status()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
        self.inner.events.subscribe()
    }

    pub async fn pause_remote(&self, pause: PauseFor) -> RemoteStatus {
        let (until_text, deadline) = match pause {
            PauseFor::UntilResumed => (None, None),
            PauseFor::Duration(duration) => {
                let when = SystemTime::now() + duration;
                (
                    Some(rfc3339(when)),
                    Some(tokio::time::Instant::now() + duration),
                )
            }
        };
        let generation = {
            let mut state = self
                .inner
                .pause
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            state.generation = state.generation.wrapping_add(1);
            state.paused = true;
            state.paused_until = until_text.clone();
            state.generation
        };
        self.inner.audit.record(json!({
            "kind": "remote_pause",
            "pausedUntil": until_text
        }));
        let status = self.remote_status();
        let _ = self.inner.events.send(GatewayEvent::RemoteAccess {
            paused: true,
            paused_until: status.paused_until.clone(),
        });
        if let Some(deadline) = deadline {
            let inner = self.inner.clone();
            tokio::spawn(async move {
                tokio::time::sleep_until(deadline).await;
                inner.resume_if(generation);
            });
        }
        status
    }

    pub async fn resume_remote(&self) -> RemoteStatus {
        self.inner.force_resume();
        self.remote_status()
    }

    pub async fn approve_permission(
        &self,
        runtime_id: &str,
        request_id: &str,
        option_id: &str,
    ) -> Result<(), GatewayError> {
        self.inner
            .approve_permission(runtime_id, request_id, option_id)
            .await
    }

    pub async fn stop_runtime(&self, runtime_id: &str) -> Result<RuntimeInfo, GatewayError> {
        self.inner.stop_runtime(runtime_id, None).await
    }

    pub async fn runtime(&self, runtime_id: &str) -> Option<RuntimeInfo> {
        self.inner.runtime(runtime_id).await
    }

    pub async fn list_runtimes(&self) -> Vec<RuntimeInfo> {
        self.inner.list(None).await
    }

    /// WP-05 calls this when a device token is revoked. Live sockets for that
    /// device close on the next event, well inside the one-second budget.
    pub async fn revoke_device(&self, device_id: &str) {
        self.inner
            .revoked
            .lock()
            .await
            .insert(device_id.to_string());
        let _ = self.inner.events.send(GatewayEvent::Revoked {
            device_id: device_id.to_string(),
        });
        self.inner.audit.record(json!({
            "kind": "revoked",
            "deviceId": device_id
        }));
    }

    pub async fn shutdown(&self) {
        let _ = self.inner.shutdown.send(true);
        let ids: Vec<String> = self.inner.runtimes.lock().await.keys().cloned().collect();
        for id in ids {
            let _ = self.inner.stop_runtime(&id, None).await;
        }
    }
}

impl GatewayInner {
    fn remote_status(&self) -> RemoteStatus {
        let state = self.pause.lock().unwrap_or_else(|err| err.into_inner());
        RemoteStatus {
            paused: state.paused,
            paused_until: state.paused_until.clone(),
        }
    }

    fn is_paused(&self) -> bool {
        self.pause
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .paused
    }

    fn force_resume(&self) {
        let status = {
            let mut state = self.pause.lock().unwrap_or_else(|err| err.into_inner());
            state.generation = state.generation.wrapping_add(1);
            state.paused = false;
            state.paused_until = None;
            RemoteStatus {
                paused: false,
                paused_until: None,
            }
        };
        self.audit.record(json!({"kind": "remote_resume"}));
        let _ = self.events.send(GatewayEvent::RemoteAccess {
            paused: status.paused,
            paused_until: status.paused_until,
        });
    }

    fn resume_if(&self, generation: u64) {
        let resumed = {
            let mut state = self.pause.lock().unwrap_or_else(|err| err.into_inner());
            if state.generation == generation && state.paused {
                state.paused = false;
                state.paused_until = None;
                true
            } else {
                false
            }
        };
        if resumed {
            self.audit
                .record(json!({"kind": "remote_resume", "reason": "timer"}));
            let _ = self.events.send(GatewayEvent::RemoteAccess {
                paused: false,
                paused_until: None,
            });
        }
    }

    async fn reap_loop(self: Arc<Self>) {
        let mut shutdown = self.shutdown.subscribe();
        let tick = (self.config.detached_idle_ttl / 4)
            .clamp(Duration::from_millis(50), Duration::from_secs(1));
        let mut interval = tokio::time::interval(tick);
        loop {
            tokio::select! {
                _ = interval.tick() => self.reap_once().await,
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    }

    /// Removes a runtime from the routing map once its exit frame has been
    /// broadcast. The replay spill file is deleted by `ReplayBuffer`'s `Drop`
    /// once the last holder of the buffer (the session task and every draining
    /// socket) releases it. Live sockets keep their own entry clones, so they
    /// still drain the exit frame; new attaches get 404 (F2).
    async fn watch_exits(self: Arc<Self>) {
        let mut events = self.events.subscribe();
        loop {
            match events.recv().await {
                Ok(GatewayEvent::RuntimeState {
                    runtime_id,
                    state: crate::protocol_shim::RuntimeState::Exited,
                    ..
                }) => {
                    self.remove_exited(&runtime_id).await;
                }
                Ok(_) => {}
                // A lagging subscriber must not end the loop permanently: F2 map
                // removal and F5 file deletion would silently stop for the life of
                // the hub. The missed batch may itself contain an Exited event, so
                // reconcile the routing map from each entry's snapshot before
                // continuing to future events.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.reconcile_exited().await;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    /// Removes an exited runtime from the routing map. Its replay spill file is
    /// deleted by `ReplayBuffer`'s `Drop` impl once the last holder of the
    /// buffer — the session task and every draining socket — releases it, so
    /// the file is never orphaned and is never unlinked while a socket still
    /// reads spilled history from it.
    async fn remove_exited(&self, runtime_id: &str) {
        self.runtimes.lock().await.remove(runtime_id);
    }

    /// Recovers from a lagged broadcast batch: any runtime whose snapshot is
    /// already Exited left the routing map and spill file behind if its exit
    /// frame was among the dropped events.
    async fn reconcile_exited(&self) {
        let exited: Vec<String> = {
            let map = self.runtimes.lock().await;
            map.iter()
                .filter(|(_, entry)| {
                    entry.snapshot.borrow().info.state == crate::protocol_shim::RuntimeState::Exited
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in exited {
            self.remove_exited(&id).await;
        }
    }

    async fn reap_once(&self) {
        let ttl = self.config.detached_idle_ttl;
        let ids: Vec<String> = {
            let map = self.runtimes.lock().await;
            map.iter()
                .filter(|(_, entry)| {
                    let snap = entry.snapshot.borrow();
                    snap.info.state == crate::protocol_shim::RuntimeState::Idle
                        && snap
                            .idle_since
                            .map(|since| since.elapsed() >= ttl)
                            .unwrap_or(false)
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in ids {
            if let Some(entry) = self.runtimes.lock().await.get(&id).cloned() {
                let _ = entry.cmds.send(runtime::Cmd::Reap).await;
            }
        }
    }

    async fn create_runtime(
        &self,
        owner: &str,
        body: CreateBody,
    ) -> Result<RuntimeInfo, GatewayError> {
        if body.agent_id.is_empty() {
            return Err(GatewayError::BadRequest("agentId is required".into()));
        }
        let id = self.fresh_id().await;
        let stderr = self
            .config
            .log_dir
            .join("runtimes")
            .join(format!("{}-{id}.log", body.agent_id));
        let started = runtime::open_runtime(
            &body,
            &self.config.agents,
            self.config.allowed_roots.as_deref(),
            runtime::OpenParams {
                runtime_id: id.clone(),
                owner: owner.to_string(),
                replay_path: self.config.replay_dir.join(format!("{id}.replay.jsonl")),
                stderr_log: Some(stderr),
                max_frames: self.config.max_replay_frames,
                max_bytes: self.config.max_replay_bytes,
                max_spill_bytes: self.config.max_replay_spill_bytes,
                initialize_timeout: self.config.initialize_timeout,
                session_start_delay: self.config.session_start_delay,
                hub_version: self.config.hub_version.clone(),
                audience: self.config.permission_audience,
                log_methods: self.config.log_acp_methods,
            },
            self.audit.clone(),
            self.events.clone(),
        )
        .await
        .inspect_err(|err| {
            if let GatewayError::Agent(message) = err {
                tracing::warn!(error = %message, "agent initialize failed");
            }
        })?;
        self.runtimes
            .lock()
            .await
            .insert(id.clone(), started.entry.clone());
        // F3: the ready gate must actually gate. A timeout (or a session task
        // that died before its first publish) means this runtime can never
        // emit frames; stop it and fail the request instead of handing the
        // client an unready id.
        match tokio::time::timeout(self.config.ready_timeout, started.ready).await {
            Ok(Ok(())) => {}
            _ => {
                tracing::warn!(runtime = %id, "agent did not become ready; stopping the runtime");
                let _ = self.stop_runtime(&id, None).await;
                return Err(GatewayError::Agent(
                    "agent did not become ready in time".into(),
                ));
            }
        }
        Ok(started.entry.info())
    }

    async fn fresh_id(&self) -> String {
        loop {
            // Full 128-bit UUID: replay spill files are keyed by runtime id and
            // deleted by `ReplayBuffer::drop`, so ids must never be reused even
            // after an exited runtime has left the live map (a draining socket
            // may still hold its buffer). The 8-hex prefix once let a collision
            // make an old buffer delete a new runtime's spill file.
            let id = format!("rt_{}", uuid::Uuid::new_v4().simple());
            if !self.runtimes.lock().await.contains_key(&id) {
                return id;
            }
        }
    }

    async fn runtime(&self, id: &str) -> Option<RuntimeInfo> {
        self.runtimes.lock().await.get(id).map(RuntimeEntry::info)
    }

    async fn list(&self, owner: Option<&str>) -> Vec<RuntimeInfo> {
        let mut list: Vec<_> = self
            .runtimes
            .lock()
            .await
            .values()
            .filter(|entry| {
                owner
                    .map(|owner| entry.info().owner_device == owner)
                    .unwrap_or(true)
            })
            .map(RuntimeEntry::info)
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    async fn entry(&self, id: &str, owner: Option<&str>) -> Result<RuntimeEntry, GatewayError> {
        let map = self.runtimes.lock().await;
        let entry = map.get(id).cloned().ok_or(GatewayError::NotFound)?;
        if let Some(owner) = owner {
            if entry.info().owner_device != owner {
                return Err(GatewayError::NotFound);
            }
        }
        Ok(entry)
    }

    async fn stop_runtime(
        &self,
        id: &str,
        owner: Option<&str>,
    ) -> Result<RuntimeInfo, GatewayError> {
        let entry = self.entry(id, owner).await?;
        let (tx, rx) = oneshot::channel();
        entry
            .cmds
            .send(runtime::Cmd::Stop { reply: tx })
            .await
            .map_err(|_| GatewayError::NotFound)?;
        let _ = tokio::time::timeout(Duration::from_secs(3), rx).await;
        Ok(entry.info())
    }

    async fn approve_permission(
        &self,
        runtime_id: &str,
        request_id: &str,
        option_id: &str,
    ) -> Result<(), GatewayError> {
        let entry = self.entry(runtime_id, None).await?;
        let (tx, rx) = oneshot::channel();
        entry
            .cmds
            .send(runtime::Cmd::Approve {
                request_id: request_id.to_string(),
                option_id: option_id.to_string(),
                reply: tx,
            })
            .await
            .map_err(|_| GatewayError::NotFound)?;
        match tokio::time::timeout(Duration::from_secs(3), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(GatewayError::NotFound),
            Err(_) => Err(GatewayError::Internal(
                "permission approval timed out".into(),
            )),
        }
    }

    async fn is_revoked(&self, device_id: &str) -> bool {
        self.revoked.lock().await.contains(device_id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ingress {
    Local,
    Lan,
    Remote,
}

#[derive(Clone)]
struct AppState {
    inner: Arc<GatewayInner>,
    ingress: Ingress,
}

async fn serve(
    inner: Arc<GatewayInner>,
    addr: SocketAddr,
    ingress: Ingress,
) -> Result<SocketAddr, GatewayError> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    let app = router(AppState {
        inner: inner.clone(),
        ingress,
    });
    let mut shutdown = inner.shutdown.subscribe();
    tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            loop {
                if shutdown.changed().await.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        });
        if let Err(err) = server.await {
            tracing::error!(error = %err, "gateway listener stopped");
        }
    });
    Ok(bound)
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/runtimes", get(list_runtimes).post(create_runtime))
        .route("/v1/runtimes/{id}", delete(delete_runtime))
        .route("/v1/runtimes/{id}/stream", get(stream_ws))
        .route("/v1/events", get(events_ws))
        .fallback(not_found)
        .with_state(state)
}

fn remote_blocked(state: &AppState) -> Option<Response> {
    if state.ingress == Ingress::Remote && state.inner.is_paused() {
        Some(paused_response(&state.inner.remote_status()))
    } else {
        None
    }
}

async fn health(State(state): State<AppState>) -> Response {
    if let Some(response) = remote_blocked(&state) {
        return response;
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "ok": true,
            "hubVersion": state.inner.config.hub_version,
            "protocol": state.inner.config.protocol
        })),
    )
        .into_response()
}

async fn list_runtimes(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = remote_blocked(&state) {
        return response;
    }
    let device = match authenticate_headers(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let runtimes = state.inner.list(Some(&device)).await;
    Json(json!({ "runtimes": runtimes })).into_response()
}

async fn create_runtime(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateBody>,
) -> Response {
    if let Some(response) = remote_blocked(&state) {
        return response;
    }
    let device = match authenticate_headers(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    match state.inner.create_runtime(&device, body).await {
        Ok(info) => (StatusCode::CREATED, Json(info)).into_response(),
        Err(err) => error_response(err),
    }
}

async fn delete_runtime(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(response) = remote_blocked(&state) {
        return response;
    }
    let device = match authenticate_headers(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    match state.inner.stop_runtime(&id, Some(&device)).await {
        Ok(info) => Json(info).into_response(),
        Err(err) => error_response(err),
    }
}

#[derive(Deserialize)]
struct StreamQuery {
    #[serde(rename = "afterSeq")]
    after_seq: Option<u64>,
}

async fn stream_ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<StreamQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(response) = remote_blocked(&state) {
        return response;
    }
    let preset = match preset_auth(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    // 404 before the upgrade for a missing runtime regardless of how the
    // client authenticates: header-auth also enforces ownership here, while a
    // first-frame-auth client (no Authorization header) only learns existence,
    // with ownership still enforced after authentication.
    if state.inner.entry(&id, preset.as_deref()).await.is_err() {
        return error_response(GatewayError::NotFound);
    }
    let after = query.after_seq.unwrap_or(0);
    ws.on_upgrade(move |socket| async move {
        if let Err(err) = run_stream(socket, state, id, preset, after).await {
            tracing::debug!(error = %err, "runtime stream ended");
        }
    })
}

async fn events_ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(response) = remote_blocked(&state) {
        return response;
    }
    let preset = match preset_auth(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    ws.on_upgrade(move |socket| async move {
        if let Err(err) = run_events(socket, state, preset).await {
            tracing::debug!(error = %err, "event stream ended");
        }
    })
}

async fn not_found(State(state): State<AppState>) -> Response {
    if let Some(response) = remote_blocked(&state) {
        return response;
    }
    error_response(GatewayError::NotFound)
}

async fn preset_auth(state: &AppState, headers: &HeaderMap) -> Result<Option<String>, Response> {
    if !headers.contains_key(header::AUTHORIZATION) {
        return Ok(None);
    }
    authenticate_headers(state, headers).await.map(Some)
}

async fn authenticate_headers(state: &AppState, headers: &HeaderMap) -> Result<String, Response> {
    let Some(token) = bearer(headers) else {
        return Err(error_response(GatewayError::Unauthorized));
    };
    match state.inner.config.auth.authenticate(&token).await {
        Ok(device) => Ok(device.device_id),
        Err(_) => Err(error_response(GatewayError::Unauthorized)),
    }
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(|ch: char| ch.is_whitespace())?;
    if scheme.eq_ignore_ascii_case("bearer") {
        let token = token.trim();
        if token.is_empty() {
            None
        } else {
            Some(token.to_string())
        }
    } else {
        None
    }
}

async fn run_stream(
    socket: WebSocket,
    state: AppState,
    runtime_id: String,
    preset: Option<String>,
    after_seq: u64,
) -> Result<(), String> {
    let (mut sink, mut stream) = socket.split();
    let device = match preset {
        Some(device) => device,
        None => match first_frame_auth(&mut stream, &state).await {
            Ok(device) => device,
            Err(reason) => {
                let _ = sink
                    .send(Message::Close(Some(CloseFrame {
                        code: 4401,
                        reason: reason.into(),
                    })))
                    .await;
                return Err("auth failed".into());
            }
        },
    };
    if state.inner.is_revoked(&device).await {
        let _ = close_with(&mut sink, 4401, "revoked").await;
        return Err("revoked".into());
    }
    let entry = match state.inner.entry(&runtime_id, Some(&device)).await {
        Ok(entry) => entry,
        Err(_) => {
            let _ = close_with(&mut sink, 4404, "not found").await;
            return Err("not found".into());
        }
    };
    let gen = entry.next_gen();
    if entry.cmds.send(runtime::Cmd::Attach(gen)).await.is_err() {
        return Err("runtime closed".into());
    }
    let mut live = entry.frames.subscribe();
    let mut kicks = state.inner.events.subscribe();
    let historical = entry.buffer.lock().await.after(after_seq);
    let mut last = after_seq;
    let mut saw_exit = false;
    for frame in historical {
        saw_exit |= is_exit_frame(&frame);
        if send_frame(&mut sink, &frame).await.is_err() {
            let _ = entry.cmds.send(runtime::Cmd::Detach(gen)).await;
            return Err("send failed".into());
        }
        last = frame.seq;
    }
    if saw_exit {
        // The exit frame is terminal: nothing else will arrive. Close cleanly
        // so the client ends the stream and the replay buffer (and its spill
        // file) is released instead of being held open by an idle socket.
        let _ = close_with(&mut sink, 1000, "").await;
        let _ = entry.cmds.send(runtime::Cmd::Detach(gen)).await;
        return Ok(());
    }
    // F4: bound inbound phone frames per connection. Every text frame counts
    // (including malformed ones), so a flood cannot spin the parse/relay loop.
    let limiter = crate::remote::RateLimiter::new(
        state.inner.config.ws_frame_limit,
        state.inner.config.ws_frame_window,
    );
    let mut ping = tokio::time::interval(state.inner.config.keepalive);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await;
    let mut outbound = VecDeque::new();
    loop {
        if state.inner.is_revoked(&device).await {
            let _ = close_with(&mut sink, 4401, "revoked").await;
            break;
        }
        tokio::select! {
            _ = ping.tick() => {
                outbound.push_back(Message::Ping(Vec::new().into()));
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if !limiter.check("conn") {
                            state.inner.audit.record(json!({
                                "kind": "ws_rate_limited",
                                "runtimeId": runtime_id,
                                "device": device
                            }));
                            let _ = close_with(&mut sink, 4429, "rate limited").await;
                            break;
                        }
                        match serde_json::from_str::<ClientFrame>(&text) {
                            Ok(ClientFrame::Ack { seq }) => {
                                let _ = entry.cmds.send(runtime::Cmd::Ack(seq)).await;
                            }
                            Ok(ClientFrame::Ping) => {
                                outbound.push_back(Message::Text(r#"{"t":"pong"}"#.into()));
                            }
                            Ok(ClientFrame::Auth { .. }) => {}
                            Ok(ClientFrame::Acp { msg }) => {
                                let _ = entry.cmds.send(runtime::Cmd::Client(msg)).await;
                            }
                            Err(_) => {
                                tracing::debug!(
                                    target = "agentlink_gateway::ws",
                                    "ignored a malformed text frame"
                                );
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_))) => {}
                    Some(Ok(Message::Ping(payload))) => {
                        outbound.push_back(Message::Pong(payload));
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                }
            }
            live_msg = live.recv() => {
                match live_msg {
                    Ok(frame) => {
                        if frame.seq > last {
                            saw_exit |= is_exit_frame(&frame);
                            outbound.push_back(text_message(&frame.body));
                            last = frame.seq;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        for frame in entry.buffer.lock().await.after(last) {
                            saw_exit |= is_exit_frame(&frame);
                            outbound.push_back(text_message(&frame.body));
                            last = frame.seq;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            kick = kicks.recv() => {
                match kick {
                    Ok(GatewayEvent::Revoked { device_id }) if device_id == device => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {}
                    Ok(_) => {}
                }
            }
        }
        while let Some(message) = outbound.pop_front() {
            if sink.send(message).await.is_err() {
                let _ = entry.cmds.send(runtime::Cmd::Detach(gen)).await;
                return Err("send failed".into());
            }
        }
        if saw_exit {
            // Flush the terminal exit frame, then close so the client ends the
            // stream and the replay buffer (and its spill file) is released.
            let _ = close_with(&mut sink, 1000, "").await;
            break;
        }
    }
    let _ = entry.cmds.send(runtime::Cmd::Detach(gen)).await;
    Ok(())
}

async fn run_events(
    socket: WebSocket,
    state: AppState,
    preset: Option<String>,
) -> Result<(), String> {
    let (mut sink, mut stream) = socket.split();
    let device = match preset {
        Some(device) => device,
        None => match first_frame_auth(&mut stream, &state).await {
            Ok(device) => device,
            Err(reason) => {
                let _ = close_with(&mut sink, 4401, &reason).await;
                return Err("auth failed".into());
            }
        },
    };
    let mut kicks = state.inner.events.subscribe();
    // Bound inbound frames per connection: the events endpoint answers every
    // `{"t":"ping"}` with a pong, so an unthrottled client could force
    // unbounded parse/relay work. Mirrors the runtime stream limiter (F4).
    let limiter = crate::remote::RateLimiter::new(
        state.inner.config.ws_frame_limit,
        state.inner.config.ws_frame_window,
    );
    let mut ping = tokio::time::interval(state.inner.config.keepalive);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await;
    loop {
        tokio::select! {
            _ = ping.tick() => {
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if !limiter.check("conn") {
                            state.inner.audit.record(json!({
                                "kind": "events_rate_limited",
                                "device": device
                            }));
                            let _ = close_with(&mut sink, 4429, "rate limited").await;
                            break;
                        }
                        if let Ok(ClientFrame::Ping) = serde_json::from_str::<ClientFrame>(&text) {
                            if sink.send(Message::Text(r#"{"t":"pong"}"#.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
            kick = kicks.recv() => {
                match kick {
                    Ok(event) => {
                        if event.visible_to(&device) {
                            let text = serde_json::to_string(&event).unwrap_or_else(|_| "{}".into());
                            if sink.send(Message::Text(text.into())).await.is_err() {
                                break;
                            }
                        }
                        if matches!(event, GatewayEvent::Revoked { device_id } if device_id == device) {
                            let _ = close_with(&mut sink, 4401, "revoked").await;
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    Ok(())
}

async fn first_frame_auth(
    stream: &mut futures::stream::SplitStream<WebSocket>,
    state: &AppState,
) -> Result<String, String> {
    let message = tokio::time::timeout(state.inner.config.auth_timeout, stream.next())
        .await
        .map_err(|_| "auth timeout".to_string())?;
    let Some(Ok(Message::Text(text))) = message else {
        return Err("auth required".into());
    };
    let frame: ClientFrame =
        serde_json::from_str(&text).map_err(|_| "auth required".to_string())?;
    let ClientFrame::Auth { token } = frame else {
        return Err("auth required".into());
    };
    match state.inner.config.auth.authenticate(&token).await {
        Ok(device) => Ok(device.device_id),
        Err(_) => Err("unauthorized".into()),
    }
}

async fn send_frame(
    sink: &mut futures::stream::SplitSink<WebSocket, Message>,
    frame: &SequencedFrame,
) -> Result<(), axum::Error> {
    sink.send(text_message(&frame.body)).await
}

fn text_message(body: &Value) -> Message {
    Message::Text(body.to_string().into())
}

fn is_exit_frame(frame: &SequencedFrame) -> bool {
    frame.body.get("t").and_then(|t| t.as_str()) == Some("exit")
}

async fn close_with(
    sink: &mut futures::stream::SplitSink<WebSocket, Message>,
    code: u16,
    reason: &str,
) -> Result<(), axum::Error> {
    sink.send(Message::Close(Some(CloseFrame {
        code,
        reason: reason.to_string().into(),
    })))
    .await
}

fn paused_response(status: &RemoteStatus) -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ok": false,
            "error": "paused",
            "pausedUntil": status.paused_until
        })),
    )
        .into_response();
    if let Some(until) = &status.paused_until {
        if let Some(seconds) = retry_after(until) {
            if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
    }
    response
}

fn retry_after(until: &str) -> Option<u64> {
    let when = OffsetDateTime::parse(until, &Rfc3339).ok()?;
    let now = OffsetDateTime::now_utc();
    let seconds = (when - now).whole_seconds();
    Some(seconds.max(0) as u64)
}

fn error_response(err: GatewayError) -> Response {
    let status = match &err {
        GatewayError::Unauthorized => StatusCode::UNAUTHORIZED,
        GatewayError::NotFound | GatewayError::UnknownAgent | GatewayError::PermissionNotFound => {
            StatusCode::NOT_FOUND
        }
        GatewayError::Forbidden(_) => StatusCode::FORBIDDEN,
        GatewayError::BadRequest(_) => StatusCode::BAD_REQUEST,
        GatewayError::PtyUnavailable => StatusCode::NOT_IMPLEMENTED,
        GatewayError::Agent(_) => StatusCode::BAD_GATEWAY,
        GatewayError::Paused => StatusCode::SERVICE_UNAVAILABLE,
        GatewayError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
        GatewayError::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        GatewayError::Conflict(_) => StatusCode::CONFLICT,
        GatewayError::Unsupported(_) => StatusCode::NOT_IMPLEMENTED,
        GatewayError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        GatewayError::Io(_) | GatewayError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let body = match &err {
        GatewayError::Forbidden(message) => json!({"error": "forbidden", "message": message}),
        GatewayError::BadRequest(message) => json!({"error": "bad_request", "message": message}),
        GatewayError::UnknownAgent => json!({"error": "unknown_agent"}),
        GatewayError::NotFound => json!({"error": "not_found"}),
        GatewayError::PermissionNotFound => json!({"error": "permission_not_found"}),
        GatewayError::PtyUnavailable => json!({
            "error": "pty_unavailable",
            "message": "PTY runtimes are provided by the PTY adapter"
        }),
        GatewayError::Agent(_) => json!({
            "error": "agent_error",
            "message": "the agent failed to start"
        }),
        GatewayError::Unauthorized => json!({"error": "unauthorized"}),
        GatewayError::Paused => json!({"error": "paused"}),
        GatewayError::Timeout(message) => json!({"error": "timeout", "message": message}),
        GatewayError::TooLarge(message) => json!({"error": "too_large", "message": message}),
        GatewayError::Conflict(message) => json!({"error": "conflict", "message": message}),
        GatewayError::Unsupported(message) => json!({"error": "unsupported", "message": message}),
        GatewayError::Unavailable(message) => json!({"error": "unavailable", "message": message}),
        GatewayError::Io(_) | GatewayError::Internal(_) => json!({"error": "internal"}),
    };
    (status, Json(body)).into_response()
}

fn rfc3339(time: SystemTime) -> String {
    OffsetDateTime::from(time)
        .format(&Rfc3339)
        .unwrap_or_else(|_| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::MapAuthenticator;
    use crate::fake::FakeAcpAgent;

    /// F2/F5 regression: when the exit watcher lags and an Exited frame is in
    /// the dropped batch, the routing map must be reconciled from the entry
    /// snapshots — the exited runtime leaves the map and its spill file is
    /// deleted — instead of lingering forever.
    #[tokio::test]
    async fn lagged_exit_is_reconciled_from_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let replay_dir = dir.path().join("replay");
        std::fs::create_dir_all(&replay_dir).unwrap();
        let log_dir = dir.path().join("logs");

        let agents: Arc<dyn AgentFactory> = Arc::new(FakeAcpAgent::new());
        let auth: Arc<dyn Authenticator> = Arc::new(MapAuthenticator::single("tok", "dev"));
        let mut config = GatewayConfig::new(agents, auth);
        config.replay_dir = replay_dir.clone();
        config.log_dir = log_dir.clone();

        let id = "lagged-exit".to_string();
        let spill = replay_dir.join(format!("{id}.replay.jsonl"));
        std::fs::write(&spill, b"{\"t\":\"state\"}\n").unwrap();

        let (events, _) = broadcast::channel(256);
        let (shutdown, _) = watch::channel(false);
        let entry = crate::runtime::RuntimeEntry::exited_for_test(&id, &replay_dir);
        let inner = Arc::new(GatewayInner {
            config,
            runtimes: Mutex::new(HashMap::from([(id.clone(), entry)])),
            events,
            pause: std::sync::Mutex::new(PauseState {
                paused: false,
                paused_until: None,
                generation: 0,
            }),
            shutdown,
            audit: AuditLog::new(&log_dir),
            revoked: Mutex::new(HashSet::new()),
        });

        inner.reconcile_exited().await;

        assert!(
            inner.runtimes.lock().await.is_empty(),
            "exited runtime must leave the routing map"
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while spill.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "spill file was not deleted"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// F2/F5 regression (dispatch wiring): a real `RecvError::Lagged` in the
    /// exit watcher must trigger `reconcile_exited` and keep draining, not end
    /// the loop. The helper test above exercises the reconcile body directly;
    /// this one pins the `Err(Lagged) => reconcile_exited()` arm in
    /// `watch_exits` by overflowing a capacity-1 broadcast channel.
    #[tokio::test]
    async fn watch_exits_reconciles_after_a_lagged_broadcast() {
        let dir = tempfile::tempdir().unwrap();
        let replay_dir = dir.path().join("replay");
        std::fs::create_dir_all(&replay_dir).unwrap();
        let log_dir = dir.path().join("logs");

        let agents: Arc<dyn AgentFactory> = Arc::new(FakeAcpAgent::new());
        let auth: Arc<dyn Authenticator> = Arc::new(MapAuthenticator::single("tok", "dev"));
        let mut config = GatewayConfig::new(agents, auth);
        config.replay_dir = replay_dir.clone();
        config.log_dir = log_dir.clone();

        let id = "lagged-exit".to_string();
        let spill = replay_dir.join(format!("{id}.replay.jsonl"));
        std::fs::write(&spill, b"{\"t\":\"state\"}\n").unwrap();

        // Capacity 1: the watcher lags as soon as more than one event is sent
        // while it is suspended, so the Lagged arm is hit deterministically.
        let (events, _) = broadcast::channel(1);
        let (shutdown, _) = watch::channel(false);
        let entry = crate::runtime::RuntimeEntry::exited_for_test(&id, &replay_dir);
        let inner = Arc::new(GatewayInner {
            config,
            runtimes: Mutex::new(HashMap::from([(id.clone(), entry)])),
            events,
            pause: std::sync::Mutex::new(PauseState {
                paused: false,
                paused_until: None,
                generation: 0,
            }),
            shutdown,
            audit: AuditLog::new(&log_dir),
            revoked: Mutex::new(HashSet::new()),
        });

        let watcher = tokio::spawn(inner.clone().watch_exits());

        // Wait until the watcher has subscribed, then overflow the channel
        // synchronously. This test runs on a current-thread runtime, so the
        // watcher cannot run between these sends: the next `recv` returns
        // `Lagged` instead of consuming a frame.
        while inner.events.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        for i in 0..3 {
            let _ = inner.events.send(GatewayEvent::RuntimeState {
                runtime_id: format!("noise-{i}"),
                state: crate::protocol_shim::RuntimeState::Ready,
                last_seq: 0,
                owner_device: "dev".into(),
            });
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !inner.runtimes.lock().await.is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "lagged watcher did not reconcile the exited runtime"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while spill.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "spill file was not deleted"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Prove the watcher keeps draining after the lag: a `reconcile_exited();
        // break` would pass the assertions above but never process this later
        // Exited event, leaving the second runtime in the map. Insert a second
        // exited runtime and send its exit frame; the watcher must remove it.
        let second_id = "second-exit".to_string();
        let second_spill = replay_dir.join(format!("{second_id}.replay.jsonl"));
        std::fs::write(&second_spill, b"{\"t\":\"state\"}\n").unwrap();
        let second_entry = crate::runtime::RuntimeEntry::exited_for_test(&second_id, &replay_dir);
        inner
            .runtimes
            .lock()
            .await
            .insert(second_id.clone(), second_entry);
        let _ = inner.events.send(GatewayEvent::RuntimeState {
            runtime_id: second_id.clone(),
            state: crate::protocol_shim::RuntimeState::Exited,
            last_seq: 0,
            owner_device: "dev".into(),
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while inner.runtimes.lock().await.contains_key(&second_id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "watcher did not keep draining after the lag: second exited runtime was not removed"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while second_spill.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "second spill file was not deleted"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        watcher.abort();
    }
}
