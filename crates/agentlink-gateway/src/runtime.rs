//! One ACP runtime: handshake, phone relay, replay, permissions, and reaping.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex};

use crate::agent::{AgentFactory, AgentSpawn, SpawnedAgent};
use crate::audit::AuditLog;
use crate::error::GatewayError;
use crate::events::{GatewayEvent, PermissionAudience};
use crate::fs::{self, FsError};
use crate::protocol_shim::RuntimeState;
use crate::replay::{ReplayBuffer, SequencedFrame};
use crate::terminal::TerminalSet;

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOptionInfo {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPermissionInfo {
    pub request_id: String,
    pub session_id: Option<String>,
    pub options: Vec<PermissionOptionInfo>,
    pub tool_call: Value,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeInfo {
    pub id: String,
    pub agent_id: String,
    pub cwd: String,
    pub mode: String,
    pub state: RuntimeState,
    pub owner_device: String,
    pub last_seq: u64,
    pub load_session: bool,
    pub pending_permissions: Vec<PendingPermissionInfo>,
}

#[derive(Clone)]
pub(crate) struct RuntimeSnapshot {
    pub info: RuntimeInfo,
    pub idle_since: Option<tokio::time::Instant>,
}

pub(crate) enum Cmd {
    Attach(u64),
    Detach(u64),
    Client(Value),
    Ack(u64),
    Approve {
        request_id: String,
        option_id: String,
        reply: oneshot::Sender<Result<(), GatewayError>>,
    },
    Stop {
        reply: oneshot::Sender<()>,
    },
    Reap,
    ToAgent(Value),
}

#[derive(Clone)]
pub(crate) struct RuntimeEntry {
    pub cmds: mpsc::Sender<Cmd>,
    pub frames: broadcast::Sender<Arc<SequencedFrame>>,
    pub buffer: Arc<Mutex<ReplayBuffer>>,
    pub snapshot: watch::Receiver<RuntimeSnapshot>,
    attach_gen: Arc<AtomicU64>,
}

impl RuntimeEntry {
    pub fn next_gen(&self) -> u64 {
        self.attach_gen.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn info(&self) -> RuntimeInfo {
        self.snapshot.borrow().info.clone()
    }
}

#[cfg(test)]
impl RuntimeEntry {
    /// Test-only entry with an already-exited snapshot and an opened spill
    /// path, for exercising the exit watcher's lag reconciliation.
    pub(crate) fn exited_for_test(id: &str, replay_dir: &std::path::Path) -> Self {
        let (cmd_tx, _cmd_rx) = mpsc::channel(128);
        let (frame_tx, _frame_rx) = broadcast::channel(1024);
        let buffer = Arc::new(Mutex::new(ReplayBuffer::open(
            replay_dir.join(format!("{id}.replay.jsonl")),
            2,
            1000,
            1000,
        )));
        let (_snap_tx, snap_rx) = watch::channel(RuntimeSnapshot {
            info: RuntimeInfo {
                id: id.to_string(),
                agent_id: "fake".into(),
                cwd: ".".into(),
                mode: "acp".into(),
                state: RuntimeState::Exited,
                owner_device: "dev".into(),
                last_seq: 0,
                load_session: false,
                pending_permissions: Vec::new(),
            },
            idle_since: None,
        });
        Self {
            cmds: cmd_tx,
            frames: frame_tx,
            buffer,
            snapshot: snap_rx,
            attach_gen: Arc::new(AtomicU64::new(0)),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateBody {
    pub agent_id: String,
    pub cwd: String,
    pub mode: String,
}

pub(crate) struct StartedRuntime {
    pub entry: RuntimeEntry,
    pub ready: oneshot::Receiver<()>,
}

pub(crate) struct OpenParams {
    pub runtime_id: String,
    pub owner: String,
    pub replay_path: PathBuf,
    pub stderr_log: Option<PathBuf>,
    pub max_frames: usize,
    pub max_bytes: usize,
    /// Total spill-file bytes a runtime may hold on disk before the oldest
    /// spilled records are dropped (F5).
    pub max_spill_bytes: usize,
    pub initialize_timeout: Duration,
    /// Test seam: delay before the session task publishes its first state.
    /// Zero in production; tests use it to outlast `ready_timeout` and prove
    /// that a create request fails instead of returning an unready runtime (F3).
    pub session_start_delay: Duration,
    pub hub_version: String,
    pub audience: PermissionAudience,
    pub log_methods: bool,
}

pub(crate) async fn open_runtime(
    body: &CreateBody,
    agents: &Arc<dyn AgentFactory>,
    allowed_roots: Option<&[PathBuf]>,
    params: OpenParams,
    audit: AuditLog,
    events: broadcast::Sender<GatewayEvent>,
) -> Result<StartedRuntime, GatewayError> {
    if body.mode != "acp" {
        if body.mode == "pty" {
            return Err(GatewayError::PtyUnavailable);
        }
        return Err(GatewayError::BadRequest("mode must be acp or pty".into()));
    }
    let cwd = resolve_cwd(&body.cwd, allowed_roots)?;
    let spawned = agents
        .spawn(&AgentSpawn {
            agent_id: body.agent_id.clone(),
            runtime_id: params.runtime_id.clone(),
            cwd: cwd.clone(),
            stderr_log: params.stderr_log,
        })
        .await?;
    let handshake = handshake(spawned, params.initialize_timeout, &params.hub_version).await?;
    Ok(launch(Launch {
        runtime_id: params.runtime_id,
        agent_id: body.agent_id.clone(),
        cwd,
        owner: params.owner,
        handshake,
        replay_path: params.replay_path,
        max_frames: params.max_frames,
        max_bytes: params.max_bytes,
        max_spill_bytes: params.max_spill_bytes,
        session_start_delay: params.session_start_delay,
        audience: params.audience,
        log_methods: params.log_methods,
        audit,
        events,
    }))
}

pub(crate) fn resolve_cwd(
    raw: &str,
    allowed_roots: Option<&[PathBuf]>,
) -> Result<PathBuf, GatewayError> {
    if raw.is_empty() {
        return Err(GatewayError::BadRequest("cwd is required".into()));
    }
    let path = PathBuf::from(raw);
    let canon = std::fs::canonicalize(&path)
        .map_err(|_| GatewayError::BadRequest(format!("cwd does not exist: {raw}")))?;
    if !canon.is_dir() {
        return Err(GatewayError::BadRequest("cwd is not a directory".into()));
    }
    if let Some(roots) = allowed_roots {
        let allowed = roots.iter().any(|root| {
            let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            canon.starts_with(&root)
        });
        if !allowed {
            return Err(GatewayError::Forbidden(
                "cwd outside allowed project roots".into(),
            ));
        }
    }
    Ok(canon)
}

struct Handshake {
    agent: SpawnedAgent,
    cached_init: Value,
    load_session: bool,
    early: VecDeque<Value>,
}

async fn handshake(
    mut agent: SpawnedAgent,
    timeout_dur: Duration,
    hub_version: &str,
) -> Result<Handshake, GatewayError> {
    let init = json!({
        "jsonrpc": "2.0",
        "id": "hub:initialize",
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientInfo": { "name": "agentlink-hub", "version": hub_version },
            "clientCapabilities": {
                "fs": { "readTextFile": true, "writeTextFile": true },
                "terminal": true
            }
        }
    });
    if agent.to_agent.send(init).await.is_err() {
        return Err(GatewayError::Agent("agent closed before initialize".into()));
    }
    let mut early = VecDeque::new();
    let response = match tokio::time::timeout(timeout_dur, async {
        loop {
            let msg = agent
                .from_agent
                .recv()
                .await
                .ok_or_else(|| GatewayError::Agent("agent exited during initialize".into()))?;
            if msg.get("id").and_then(|id| id.as_str()) == Some("hub:initialize") {
                return Ok::<_, GatewayError>(msg);
            }
            early.push_back(msg);
        }
    })
    .await
    {
        Ok(Ok(msg)) => msg,
        Ok(Err(err)) => {
            agent.shutdown().await;
            return Err(err);
        }
        Err(_) => {
            agent.shutdown().await;
            return Err(GatewayError::Agent("initialize timed out".into()));
        }
    };
    if response.get("error").is_some() {
        let message = response["error"]["message"]
            .as_str()
            .unwrap_or("initialize failed")
            .to_string();
        agent.shutdown().await;
        return Err(GatewayError::Agent(message));
    }
    let cached_init = response.get("result").cloned().unwrap_or(Value::Null);
    let load_session = cached_init
        .pointer("/agentCapabilities/loadSession")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(Handshake {
        agent,
        cached_init,
        load_session,
        early,
    })
}

struct Launch {
    runtime_id: String,
    agent_id: String,
    cwd: PathBuf,
    owner: String,
    handshake: Handshake,
    replay_path: PathBuf,
    max_frames: usize,
    max_bytes: usize,
    max_spill_bytes: usize,
    session_start_delay: Duration,
    audience: PermissionAudience,
    log_methods: bool,
    audit: AuditLog,
    events: broadcast::Sender<GatewayEvent>,
}

fn launch(launch: Launch) -> StartedRuntime {
    let (cmd_tx, cmd_rx) = mpsc::channel(128);
    let (frame_tx, _) = broadcast::channel(1024);
    let buffer = Arc::new(Mutex::new(ReplayBuffer::open(
        launch.replay_path,
        launch.max_frames,
        launch.max_bytes,
        launch.max_spill_bytes,
    )));
    let (snap_tx, snap_rx) = watch::channel(RuntimeSnapshot {
        info: RuntimeInfo {
            id: launch.runtime_id.clone(),
            agent_id: launch.agent_id.clone(),
            cwd: launch.cwd.display().to_string(),
            mode: "acp".into(),
            state: RuntimeState::Idle,
            owner_device: launch.owner.clone(),
            last_seq: 0,
            load_session: launch.handshake.load_session,
            pending_permissions: Vec::new(),
        },
        idle_since: None,
    });
    let (ready_tx, ready_rx) = oneshot::channel();
    let entry = RuntimeEntry {
        cmds: cmd_tx.clone(),
        frames: frame_tx.clone(),
        buffer: buffer.clone(),
        snapshot: snap_rx,
        attach_gen: Arc::new(AtomicU64::new(0)),
    };
    tokio::spawn(async move {
        let mut session = Session {
            id: launch.runtime_id,
            agent_id: launch.agent_id,
            cwd_text: launch.cwd.display().to_string(),
            root: launch.cwd,
            owner: launch.owner,
            agent: Some(launch.handshake.agent),
            buffer,
            frames: frame_tx,
            cmds: cmd_rx,
            cmd_tx,
            snap_tx,
            events: launch.events,
            audit: launch.audit,
            clients: HashSet::new(),
            activity: Activity::Idle,
            state: RuntimeState::Idle,
            emitted: None,
            pending: HashMap::new(),
            prompt_id: None,
            cached_init: launch.handshake.cached_init,
            load_session: launch.handshake.load_session,
            early: launch.handshake.early,
            terminals: TerminalSet::new(),
            idle_since: None,
            audience: launch.audience,
            log_methods: launch.log_methods,
            exited: false,
        };
        if !launch.session_start_delay.is_zero() {
            tokio::time::sleep(launch.session_start_delay).await;
        }
        session.publish().await;
        let _ = ready_tx.send(());
        session.run().await;
    });
    StartedRuntime {
        entry,
        ready: ready_rx,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity {
    Idle,
    InTurn,
    AwaitingPermission,
}

struct Pending {
    rpc_id: Value,
    info: PendingPermissionInfo,
}

struct Session {
    id: String,
    agent_id: String,
    cwd_text: String,
    root: PathBuf,
    owner: String,
    agent: Option<SpawnedAgent>,
    buffer: Arc<Mutex<ReplayBuffer>>,
    frames: broadcast::Sender<Arc<SequencedFrame>>,
    cmds: mpsc::Receiver<Cmd>,
    cmd_tx: mpsc::Sender<Cmd>,
    snap_tx: watch::Sender<RuntimeSnapshot>,
    events: broadcast::Sender<GatewayEvent>,
    audit: AuditLog,
    /// Live sockets, keyed by attach generation. This is the single source of
    /// truth for attachment: a generation is removed when its socket ends, and
    /// the runtime is attached exactly while the set is non-empty.
    clients: HashSet<u64>,
    activity: Activity,
    state: RuntimeState,
    emitted: Option<RuntimeState>,
    pending: HashMap<String, Pending>,
    prompt_id: Option<String>,
    cached_init: Value,
    load_session: bool,
    early: VecDeque<Value>,
    terminals: TerminalSet,
    idle_since: Option<tokio::time::Instant>,
    audience: PermissionAudience,
    log_methods: bool,
    exited: bool,
}

impl Session {
    async fn run(&mut self) {
        loop {
            if self.exited {
                break;
            }
            if let Some(msg) = self.early.pop_front() {
                self.on_agent(msg).await;
                continue;
            }
            let agent_closed = self.agent.is_none();
            tokio::select! {
                cmd = self.cmds.recv() => {
                    match cmd {
                        Some(cmd) => self.on_cmd(cmd).await,
                        None => break,
                    }
                }
                msg = recv_agent(self.agent.as_mut()), if !agent_closed => {
                    match msg {
                        Some(msg) => self.on_agent(msg).await,
                        None => {
                            self.finish(None).await;
                            break;
                        }
                    }
                }
            }
        }
    }

    async fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Attach(gen) => {
                self.clients.insert(gen);
                self.publish().await;
            }
            Cmd::Detach(gen) => {
                // Removing only this generation leaves every other live socket attached.
                self.clients.remove(&gen);
                self.publish().await;
            }
            Cmd::Client(msg) => self.on_client(msg).await,
            Cmd::Ack(seq) => {
                self.buffer.lock().await.ack(seq);
            }
            Cmd::Approve {
                request_id,
                option_id,
                reply,
            } => {
                let result = self.approve(&request_id, &option_id).await;
                let _ = reply.send(result);
            }
            Cmd::Stop { reply } => {
                self.finish(Some(0)).await;
                let _ = reply.send(());
            }
            Cmd::Reap => {
                if self.state == RuntimeState::Idle {
                    self.audit.record(json!({
                        "kind": "idle_reap",
                        "runtimeId": self.id,
                        "agentId": self.agent_id
                    }));
                    self.finish(Some(0)).await;
                }
            }
            Cmd::ToAgent(msg) => self.send_agent(msg).await,
        }
    }

    async fn on_client(&mut self, msg: Value) {
        if self.log_methods {
            if let Some(method) = msg.get("method").and_then(|m| m.as_str()) {
                tracing::debug!(
                    target = "agentlink_gateway::acp",
                    runtime_id = %self.id,
                    method,
                    "phone message"
                );
            }
        }
        let method = msg
            .get("method")
            .and_then(|m| m.as_str())
            .map(str::to_string);
        if let Some(method) = method {
            if method == "initialize" && msg.get("id").is_some() {
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": self.cached_init.clone()
                });
                self.push_acp(reply).await;
                return;
            }
            if method == "session/cancel" {
                self.cancel_pending().await;
            } else if method == "session/prompt" && msg.get("id").is_some() {
                let key = id_key(&msg["id"]);
                self.prompt_id = Some(key);
                self.activity = Activity::InTurn;
                self.publish().await;
            }
            self.send_agent(msg).await;
            return;
        }
        if msg.get("id").is_some() && (msg.get("result").is_some() || msg.get("error").is_some()) {
            let key = id_key(&msg["id"]);
            if self.pending.contains_key(&key) {
                if !self.audience.allows_phone() {
                    tracing::warn!(
                        target = "agentlink_gateway::permission",
                        runtime_id = %self.id,
                        "ignored a phone permission answer because the audience is tray-only"
                    );
                    return;
                }
                let option = msg
                    .pointer("/result/outcome/optionId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                self.pending.remove(&key);
                self.note_resolved(&key, &option, "phone").await;
            }
            self.send_agent(msg).await;
        }
    }

    async fn on_agent(&mut self, msg: Value) {
        if self.log_methods {
            if let Some(method) = msg.get("method").and_then(|m| m.as_str()) {
                tracing::debug!(
                    target = "agentlink_gateway::acp",
                    runtime_id = %self.id,
                    method,
                    "agent message"
                );
            }
        }
        let method = msg
            .get("method")
            .and_then(|m| m.as_str())
            .map(str::to_string);
        let has_id = msg.get("id").is_some();
        if let Some(method) = method {
            if has_id {
                self.on_agent_request(method, msg).await;
            } else {
                self.push_acp(msg).await;
            }
            return;
        }
        if !has_id {
            return;
        }
        if msg.get("id").and_then(|id| id.as_str()) == Some("hub:initialize") {
            return;
        }
        let key = id_key(&msg["id"]);
        if self.prompt_id.as_deref() == Some(key.as_str()) {
            self.prompt_id = None;
            if self.activity != Activity::Idle {
                self.activity = Activity::Idle;
                self.publish().await;
            }
        }
        self.push_acp(msg).await;
    }

    async fn on_agent_request(&mut self, method: String, msg: Value) {
        match method.as_str() {
            "fs/read_text_file" | "fs/write_text_file" => self.spawn_fs(method, msg),
            "terminal/create"
            | "terminal/output"
            | "terminal/wait_for_exit"
            | "terminal/kill"
            | "terminal/release" => self.spawn_terminal(method, msg),
            "session/request_permission" => self.on_permission(msg).await,
            _ => self.push_acp(msg).await,
        }
    }

    fn spawn_fs(&self, method: String, msg: Value) {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let root = self.root.clone();
        let tx = self.cmd_tx.clone();
        let audit = self.audit.clone();
        let runtime_id = self.id.clone();
        let owner = self.owner.clone();
        let events = self.events.clone();
        tokio::spawn(async move {
            if params.get("sessionId").and_then(|v| v.as_str()).is_none() {
                let _ = tx
                    .send(Cmd::ToAgent(rpc_error(
                        &id,
                        -32602,
                        "sessionId is required",
                    )))
                    .await;
                return;
            }
            let method_for_task = method.clone();
            let outcome =
                tokio::task::spawn_blocking(move || fs::perform(&method_for_task, &params, &root))
                    .await;
            let reply = match outcome {
                Ok(Ok(result)) => rpc_result(&id, result),
                Ok(Err(FsError::Outside(path))) => {
                    audit.record(json!({
                        "kind": "fs_refusal",
                        "runtimeId": runtime_id,
                        "method": method,
                        "path": path,
                        "message": "path outside session root"
                    }));
                    tracing::warn!(
                        target = "agentlink_gateway::fs",
                        runtime_id = %runtime_id,
                        method = %method,
                        path = %path,
                        "refused path outside session root"
                    );
                    let _ = events.send(GatewayEvent::Refusal {
                        runtime_id,
                        method,
                        path,
                        owner_device: owner,
                    });
                    rpc_error(&id, -32001, "path outside session root")
                }
                Ok(Err(FsError::NotFound)) => rpc_error(&id, -32002, "file not found"),
                Ok(Err(FsError::Invalid(message))) => rpc_error(&id, -32602, &message),
                Ok(Err(FsError::Io(message))) => rpc_error(&id, -32603, &message),
                Err(_) => rpc_error(&id, -32603, "fs task failed"),
            };
            let _ = tx.send(Cmd::ToAgent(reply)).await;
        });
    }

    fn spawn_terminal(&self, method: String, msg: Value) {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let terminals = self.terminals.clone();
        let root = self.root.clone();
        let audit = self.audit.clone();
        let runtime_id = self.id.clone();
        let tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            let reply = terminals
                .handle(&method, &id, &params, &root, &audit, &runtime_id)
                .await;
            let _ = tx.send(Cmd::ToAgent(reply)).await;
        });
    }

    async fn on_permission(&mut self, msg: Value) {
        let rpc_id = msg.get("id").cloned().unwrap_or(Value::Null);
        let request_id = id_key(&rpc_id);
        let request_id_for_log = request_id.clone();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let info = PendingPermissionInfo {
            request_id: request_id.clone(),
            session_id: params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            options: parse_options(&params),
            tool_call: params.get("toolCall").cloned().unwrap_or(Value::Null),
        };
        self.pending
            .insert(request_id.clone(), Pending { rpc_id, info });
        self.activity = Activity::AwaitingPermission;
        self.push_acp(msg).await;
        self.publish().await;
        let _ = self.events.send(GatewayEvent::PermissionWaiting {
            runtime_id: self.id.clone(),
            request_id,
            owner_device: self.owner.clone(),
            params,
        });
        self.audit.record(json!({
            "kind": "permission_waiting",
            "runtimeId": self.id,
            "requestId": request_id_for_log
        }));
    }

    async fn approve(&mut self, request_id: &str, option_id: &str) -> Result<(), GatewayError> {
        if !self.audience.allows_tray() {
            return Err(GatewayError::Forbidden(
                "tray is not allowed to answer permission prompts".into(),
            ));
        }
        let Some(pending) = self.pending.remove(request_id) else {
            return Err(GatewayError::PermissionNotFound);
        };
        if !pending.info.options.is_empty()
            && !pending
                .info
                .options
                .iter()
                .any(|option| option.option_id == option_id)
        {
            self.pending.insert(request_id.to_string(), pending);
            return Err(GatewayError::BadRequest("unknown optionId".into()));
        }
        let reply = json!({
            "jsonrpc": "2.0",
            "id": pending.rpc_id,
            "result": { "outcome": { "outcome": "selected", "optionId": option_id } }
        });
        self.send_agent(reply).await;
        self.note_resolved(request_id, option_id, "tray").await;
        Ok(())
    }

    async fn note_resolved(&mut self, request_id: &str, option_id: &str, source: &str) {
        self.audit.record(json!({
            "kind": "permission",
            "runtimeId": self.id,
            "requestId": request_id,
            "optionId": option_id,
            "source": source
        }));
        let _ = self.events.send(GatewayEvent::PermissionResolved {
            runtime_id: self.id.clone(),
            request_id: request_id.to_string(),
            option_id: option_id.to_string(),
            source: source.to_string(),
            owner_device: self.owner.clone(),
        });
        if self.activity == Activity::AwaitingPermission {
            self.activity = if self.prompt_id.is_some() {
                Activity::InTurn
            } else {
                Activity::Idle
            };
            self.publish().await;
        }
    }

    async fn cancel_pending(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        for (request_id, pending) in pending {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": pending.rpc_id,
                "result": { "outcome": { "outcome": "cancelled" } }
            });
            self.send_agent(reply).await;
            self.note_resolved(&request_id, "", "cancel").await;
        }
        if self.prompt_id.is_some() {
            self.activity = Activity::InTurn;
        } else {
            self.activity = Activity::Idle;
        }
        self.publish().await;
    }

    async fn send_agent(&mut self, msg: Value) {
        let Some(agent) = self.agent.as_ref() else {
            return;
        };
        if agent.to_agent.send(msg).await.is_err() {
            self.finish(None).await;
        }
    }

    async fn finish(&mut self, code_hint: Option<i32>) {
        if self.exited {
            return;
        }
        self.exited = true;
        self.activity = Activity::Idle;
        self.clients.clear();
        self.pending.clear();
        self.prompt_id = None;
        let code = if let Some(agent) = self.agent.take() {
            agent.shutdown().await.or(code_hint).unwrap_or(0)
        } else {
            code_hint.unwrap_or(0)
        };
        self.publish().await;
        self.push_exit(code).await;
    }

    fn desired(&self) -> RuntimeState {
        if self.exited {
            return RuntimeState::Exited;
        }
        if self.clients.is_empty() {
            return match self.activity {
                Activity::Idle => RuntimeState::Idle,
                Activity::InTurn | Activity::AwaitingPermission => RuntimeState::Detached,
            };
        }
        match self.activity {
            Activity::Idle => RuntimeState::Ready,
            Activity::InTurn => RuntimeState::Busy,
            Activity::AwaitingPermission => RuntimeState::AwaitingPermission,
        }
    }

    async fn publish(&mut self) {
        let desired = self.desired();
        if self.emitted != Some(desired) {
            if desired == RuntimeState::Idle {
                self.idle_since = Some(tokio::time::Instant::now());
            } else {
                self.idle_since = None;
            }
            self.state = desired;
            self.emitted = Some(desired);
            self.push_state(desired).await;
            let last_seq = self.buffer.lock().await.last_seq();
            let _ = self.events.send(GatewayEvent::RuntimeState {
                runtime_id: self.id.clone(),
                state: desired,
                last_seq,
                owner_device: self.owner.clone(),
            });
        }
        self.refresh_snapshot().await;
    }

    async fn push_acp(&mut self, msg: Value) {
        let frame = self.buffer.lock().await.push_acp(msg);
        self.push(frame).await;
    }

    async fn push_state(&mut self, state: RuntimeState) {
        let frame = self.buffer.lock().await.push_state(state.as_str());
        self.push(frame).await;
    }

    async fn push_exit(&mut self, code: i32) {
        let frame = self.buffer.lock().await.push_exit(code);
        self.push(frame).await;
    }

    async fn push(&mut self, frame: SequencedFrame) {
        let _ = self.frames.send(Arc::new(frame));
        self.refresh_snapshot().await;
    }

    async fn refresh_snapshot(&mut self) {
        let last_seq = self.buffer.lock().await.last_seq();
        let pending_permissions = self
            .pending
            .values()
            .map(|pending| pending.info.clone())
            .collect();
        let info = RuntimeInfo {
            id: self.id.clone(),
            agent_id: self.agent_id.clone(),
            cwd: self.cwd_text.clone(),
            mode: "acp".into(),
            state: self.state,
            owner_device: self.owner.clone(),
            last_seq,
            load_session: self.load_session,
            pending_permissions,
        };
        let _ = self.snap_tx.send(RuntimeSnapshot {
            info,
            idle_since: self.idle_since,
        });
    }
}

async fn recv_agent(agent: Option<&mut SpawnedAgent>) -> Option<Value> {
    match agent {
        Some(agent) => agent.from_agent.recv().await,
        None => std::future::pending().await,
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

fn parse_options(params: &Value) -> Vec<PermissionOptionInfo> {
    params
        .get("options")
        .and_then(|v| v.as_array())
        .map(|options| {
            options
                .iter()
                .filter_map(|option| {
                    Some(PermissionOptionInfo {
                        option_id: option.get("optionId")?.as_str()?.to_string(),
                        name: option
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        kind: option
                            .get("kind")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}
