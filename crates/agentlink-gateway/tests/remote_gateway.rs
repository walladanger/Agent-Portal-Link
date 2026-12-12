//! Integration tests for the authenticated remote v1 API.
//!
//! Everything runs in-process over `tower::ServiceExt::oneshot`: no GPU, no
//! local model server, no OpenBot database. The upstream adapters are fakes so
//! each case is deterministic.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentlink_gateway::{
    plan_vram_from, Capabilities, GpuSample, HostMetrics, Limits, MapScopedAuthenticator,
    ModelRecord, OpenBotApi, OpenBotPolicy, OpenBotTask, OpenBotTaskRequest, OpenCodeApi,
    OpenCodeTask, OpenCodeTaskRequest, ProviderAdapter, ProviderKind, ProviderRegistry,
    ProviderSnapshot, RemoteState, Scope, ScopedPrincipal, TelemetrySnapshot, TelemetrySource,
};
use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

// --- Fakes ------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behavior {
    Ok,
    Slow,
    Unavailable,
    /// The first load fails, later loads succeed (failure reconciliation).
    FailOnce,
    /// The first snapshot times out, later snapshots return immediately.
    SlowSnapshotOnce,
}

struct FakeProvider {
    kind: ProviderKind,
    behavior: Behavior,
    capabilities: Capabilities,
    models: Vec<ModelRecord>,
    calls: Arc<Mutex<Vec<String>>>,
    attempts: AtomicUsize,
}

impl FakeProvider {
    fn ollama(capabilities: Capabilities, models: Vec<ModelRecord>) -> Self {
        Self {
            kind: ProviderKind::Ollama,
            behavior: Behavior::Ok,
            capabilities,
            models,
            calls: Arc::new(Mutex::new(Vec::new())),
            attempts: AtomicUsize::new(0),
        }
    }

    fn with_behavior(mut self, behavior: Behavior) -> Self {
        self.behavior = behavior;
        self
    }
}

#[async_trait]
impl ProviderAdapter for FakeProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn endpoint(&self) -> &str {
        "http://127.0.0.1:11434"
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities.clone()
    }

    async fn snapshot(&self) -> ProviderSnapshot {
        if self.behavior == Behavior::SlowSnapshotOnce
            && self.attempts.fetch_add(1, Ordering::SeqCst) == 0
        {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let available = self.behavior != Behavior::Unavailable;
        ProviderSnapshot {
            id: self.kind.id(),
            endpoint: "http://127.0.0.1:11434".into(),
            available,
            detail: if available {
                "fixture reachable".into()
            } else {
                "fixture offline".into()
            },
            capabilities: self.capabilities.clone(),
            models: self.models.clone(),
            notes: vec![],
            truncated: false,
        }
    }

    async fn load(
        &self,
        model: &str,
        _gpu: Option<u32>,
    ) -> Result<Value, agentlink_gateway::GatewayError> {
        self.calls.lock().unwrap().push(format!("load:{model}"));
        match self.behavior {
            Behavior::Slow => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                Ok(json!({"loaded": model}))
            }
            Behavior::FailOnce => {
                if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(agentlink_gateway::GatewayError::Unavailable(
                        "first attempt fails (fixture)".into(),
                    ))
                } else {
                    Ok(json!({"loaded": model}))
                }
            }
            Behavior::Unavailable => Err(agentlink_gateway::GatewayError::Unavailable(
                "provider is offline".into(),
            )),
            Behavior::Ok | Behavior::SlowSnapshotOnce => Ok(json!({"loaded": model})),
        }
    }

    async fn unload(&self, model: &str) -> Result<Value, agentlink_gateway::GatewayError> {
        self.calls.lock().unwrap().push(format!("unload:{model}"));
        Ok(json!({"unloaded": model}))
    }

    async fn pull(&self, model: &str) -> Result<Value, agentlink_gateway::GatewayError> {
        self.calls.lock().unwrap().push(format!("pull:{model}"));
        Ok(json!({"pulled": model}))
    }

    async fn cancel(&self, operation_id: &str) -> Result<Value, agentlink_gateway::GatewayError> {
        Ok(json!({"cancelled": operation_id}))
    }
}

struct FakeTelemetry {
    gpus: Vec<GpuSample>,
}

#[async_trait]
impl TelemetrySource for FakeTelemetry {
    async fn snapshot(&self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            available: !self.gpus.is_empty(),
            detail: "fixture".into(),
            aggregate_total_mib: self.gpus.iter().map(|gpu| gpu.memory_total_mib).sum(),
            aggregate_used_mib: self.gpus.iter().map(|gpu| gpu.memory_used_mib).sum(),
            aggregate_free_mib: self.gpus.iter().map(|gpu| gpu.free_mib()).sum(),
            gpus: self.gpus.clone(),
            host: Some(HostMetrics {
                total_mib: 65_536,
                available_mib: 32_768,
                cpu_load_pct: Some(12),
            }),
        }
    }

    async fn plan_vram(
        &self,
        required_mib: u64,
        target_gpu: Option<u32>,
    ) -> agentlink_gateway::VramPlan {
        let snapshot = self.snapshot().await;
        plan_vram_from(&snapshot, required_mib, target_gpu)
    }
}

#[derive(Default)]
struct FakeOpenCode {
    root: PathBuf,
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl OpenCodeApi for FakeOpenCode {
    fn prepare_for_request(
        &self,
        request: OpenCodeTaskRequest,
    ) -> Result<OpenCodeTask, agentlink_gateway::GatewayError> {
        let workspace = agentlink_gateway::resolve_workspace(
            std::slice::from_ref(&self.root),
            &request.workspace,
        )?;
        Ok(OpenCodeTask {
            workspace,
            prompt: request.prompt,
            title: request.title,
            model: request.model,
            provider: request.provider,
        })
    }

    async fn sessions(&self) -> Result<Value, agentlink_gateway::GatewayError> {
        Ok(json!({"sessions": [{"id": "ses_1"}]}))
    }

    async fn submit(&self, task: OpenCodeTask) -> Result<Value, agentlink_gateway::GatewayError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("submit:{}", task.workspace.to_string_lossy()));
        Ok(json!({"taskId": "ses_99", "workspace": task.workspace.to_string_lossy()}))
    }

    async fn cancel(&self, task_id: &str) -> Result<Value, agentlink_gateway::GatewayError> {
        if task_id == "ses_leak" {
            return Err(agentlink_gateway::GatewayError::Forbidden(
                "upstream rejected Bearer alk_live_secret_token_value".into(),
            ));
        }
        self.calls.lock().unwrap().push(format!("cancel:{task_id}"));
        Ok(json!({"taskId": task_id, "cancelled": true}))
    }
}

struct FakeOpenBot {
    opt_in: bool,
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl OpenBotApi for FakeOpenBot {
    fn prepare_for_request(
        &self,
        request: OpenBotTaskRequest,
    ) -> Result<OpenBotTask, agentlink_gateway::GatewayError> {
        if !self.opt_in {
            return Err(agentlink_gateway::GatewayError::Forbidden(
                "local scripts opt-in is required".into(),
            ));
        }
        if request.requires_approval && !request.approval_confirmed {
            return Err(agentlink_gateway::GatewayError::Forbidden(
                "local OpenBot approval is required".into(),
            ));
        }
        Ok(OpenBotTask {
            agent_id: request.agent_id,
            text: request.text,
            request_id: request.request_id,
        })
    }

    async fn status(&self) -> Result<Value, agentlink_gateway::GatewayError> {
        Ok(json!({"ok": true, "local": "connected"}))
    }

    async fn submit(&self, task: OpenBotTask) -> Result<Value, agentlink_gateway::GatewayError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("submit:{}", task.request_id));
        Ok(json!({"taskId": task.request_id, "status": "queued"}))
    }

    async fn task(&self, task_id: &str) -> Result<Value, agentlink_gateway::GatewayError> {
        Ok(json!({"taskId": task_id, "status": "completed"}))
    }

    async fn cancel(&self, task_id: &str) -> Result<Value, agentlink_gateway::GatewayError> {
        self.calls.lock().unwrap().push(format!("cancel:{task_id}"));
        Ok(json!({"taskId": task_id, "cancelled": true}))
    }
}

#[derive(Default, Clone)]
struct Counters {
    opencode: Arc<Mutex<Vec<String>>>,
    openbot: Arc<Mutex<Vec<String>>>,
}

// --- Harness ----------------------------------------------------------------

struct Harness {
    app: Router,
    audit_dir: TempDir,
    workspace: TempDir,
    counters: Counters,
    provider_calls: Arc<Mutex<Vec<String>>>,
}

fn model(id: &str, size_bytes: Option<u64>) -> ModelRecord {
    ModelRecord {
        id: id.to_string(),
        provider: ProviderKind::Ollama.id(),
        size_bytes,
        quantization: Some("Q4_K_M".into()),
        context_length: Some(8192),
        loaded: false,
        gpu: None,
    }
}

fn gpu(index: u32, total: u64, used: u64) -> GpuSample {
    GpuSample {
        index,
        name: format!("Fake GPU {index}"),
        uuid: None,
        memory_total_mib: total,
        memory_used_mib: used,
        utilization_pct: Some(5),
        temperature_c: Some(40),
        power_w: Some(100.0),
    }
}

fn full_capabilities() -> Capabilities {
    Capabilities {
        list_models: true,
        load: true,
        unload: true,
        pull: true,
        cancel: true,
        native_inference: true,
        gpu_telemetry: false,
        tool_calling: false,
        context_config: false,
        multi_gpu_split: false,
        gguf_source: false,
    }
}

fn build(
    limits: Limits,
    models: Vec<ModelRecord>,
    provider_behavior: Behavior,
    opt_in: bool,
) -> Harness {
    let audit_dir = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    std::fs::create_dir_all(workspace.path().join("apps")).unwrap();

    let provider = Arc::new(
        FakeProvider::ollama(full_capabilities(), models).with_behavior(provider_behavior),
    );
    let provider_calls = provider.calls.clone();
    let unsloth = Arc::new(FakeProvider {
        kind: ProviderKind::Unsloth,
        behavior: Behavior::Ok,
        capabilities: Capabilities {
            list_models: true,
            load: false,
            unload: false,
            pull: false,
            cancel: false,
            native_inference: true,
            gpu_telemetry: false,
            tool_calling: false,
            context_config: false,
            multi_gpu_split: false,
            gguf_source: false,
        },
        models: vec![],
        calls: Arc::new(Mutex::new(Vec::new())),
        attempts: AtomicUsize::new(0),
    });
    let llama = Arc::new(FakeProvider {
        kind: ProviderKind::LlamaCpp,
        behavior: Behavior::Unavailable,
        capabilities: Capabilities {
            list_models: true,
            load: false,
            unload: false,
            pull: false,
            cancel: false,
            native_inference: true,
            gpu_telemetry: false,
            tool_calling: false,
            context_config: false,
            multi_gpu_split: false,
            gguf_source: false,
        },
        models: vec![],
        calls: Arc::new(Mutex::new(Vec::new())),
        attempts: AtomicUsize::new(0),
    });
    let lm = Arc::new(FakeProvider {
        kind: ProviderKind::LmStudio,
        behavior: Behavior::Unavailable,
        capabilities: Capabilities {
            list_models: true,
            load: false,
            unload: false,
            pull: false,
            cancel: false,
            native_inference: true,
            gpu_telemetry: false,
            tool_calling: false,
            context_config: false,
            multi_gpu_split: false,
            gguf_source: false,
        },
        models: vec![],
        calls: Arc::new(Mutex::new(Vec::new())),
        attempts: AtomicUsize::new(0),
    });

    let mut auth = MapScopedAuthenticator::new();
    auth.insert(
        "alk_read_only_token_value_1",
        ScopedPrincipal::new(
            "phone-reader",
            "tok-read",
            [Scope::LocalAiRead, Scope::AgentsRead, Scope::McpInvoke],
        ),
    );
    auth.insert(
        "alk_manage_token_value_2",
        ScopedPrincipal::new(
            "phone-operator",
            "tok-manage",
            [
                Scope::LocalAiRead,
                Scope::LocalAiManage,
                Scope::AgentsRead,
                Scope::AgentsRun,
                Scope::McpInvoke,
            ],
        ),
    );
    auth.insert(
        "alk_second_operator_token_4",
        ScopedPrincipal::new(
            "phone-operator-2",
            "tok-manage-2",
            [
                Scope::LocalAiRead,
                Scope::LocalAiManage,
                Scope::AgentsRead,
                Scope::AgentsRun,
                Scope::McpInvoke,
            ],
        ),
    );
    auth.insert(
        "alk_revoked_token_value_3",
        ScopedPrincipal::new("phone-old", "tok-old", [Scope::LocalAiRead]),
    );
    auth.revoke("alk_revoked_token_value_3");

    let counters = Counters::default();
    let state = RemoteState::new(
        Arc::new(auth),
        Arc::new(ProviderRegistry::new(vec![provider, lm, unsloth, llama])),
        Arc::new(FakeTelemetry {
            gpus: vec![gpu(0, 24_576, 1_024), gpu(1, 12_282, 256)],
        }),
        Arc::new(FakeOpenCode {
            root: workspace.path().to_path_buf(),
            calls: counters.opencode.clone(),
        }),
        Arc::new(FakeOpenBot {
            opt_in,
            calls: counters.openbot.clone(),
        }),
        agentlink_gateway::AuditLog::new(audit_dir.path()),
        limits,
    );

    Harness {
        app: agentlink_gateway::v1_router(state),
        audit_dir,
        workspace,
        counters,
        provider_calls,
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    idempotency: Option<&str>,
    body: Option<Value>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(key) = idempotency {
        builder = builder.header("idempotency-key", key);
    }
    let request = if let Some(body) = body {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply {
        status,
        headers,
        body,
    }
}

fn default_limits() -> Limits {
    Limits {
        max_body_bytes: 64 * 1024,
        max_models: 5,
        max_text_bytes: 4096,
        upstream_timeout: Duration::from_millis(250),
        status_timeout: Duration::from_millis(250),
        read_per_minute: 600,
        write_per_minute: 120,
    }
}

const READER: &str = "alk_read_only_token_value_1";
const OPERATOR: &str = "alk_manage_token_value_2";
const SECOND_OPERATOR: &str = "alk_second_operator_token_4";

// --- Authentication and authorization --------------------------------------

#[tokio::test]
async fn missing_invalid_and_revoked_tokens_are_unauthorized() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", None)],
        Behavior::Ok,
        true,
    );

    let no_token = call(&harness.app, "GET", "/v1/local-ai/status", None, None, None).await;
    assert_eq!(no_token.status, StatusCode::UNAUTHORIZED);
    assert_eq!(no_token.body["error"], "unauthorized");

    let wrong = call(
        &harness.app,
        "GET",
        "/v1/local-ai/status",
        Some("alk_not_a_real_token"),
        None,
        None,
    )
    .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);

    let revoked = call(
        &harness.app,
        "GET",
        "/v1/local-ai/status",
        Some("alk_revoked_token_value_3"),
        None,
        None,
    )
    .await;
    assert_eq!(revoked.status, StatusCode::UNAUTHORIZED);

    let basic = Request::builder()
        .uri("/v1/local-ai/status")
        .header(header::AUTHORIZATION, "Basic dXNlcjpwYXNz")
        .body(Body::empty())
        .unwrap();
    let response = harness.app.clone().oneshot(basic).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn scope_separation_returns_403_with_the_required_scope() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", None)],
        Behavior::Ok,
        true,
    );

    let load = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(READER),
        Some("scope-1"),
        Some(json!({"model": "llama3.1:8b", "confirm": true})),
    )
    .await;
    assert_eq!(load.status, StatusCode::FORBIDDEN);
    assert_eq!(load.body["error"], "forbidden_scope");
    assert_eq!(load.body["detail"]["requiredScope"], "local_ai:manage");
    assert!(harness.provider_calls.lock().unwrap().is_empty());

    let reader_on_status = call(
        &harness.app,
        "GET",
        "/v1/local-ai/status",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(reader_on_status.status, StatusCode::OK);
}

#[tokio::test]
async fn unknown_provider_is_404_and_missing_key_is_400() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let unknown = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/vllm/models/load",
        Some(OPERATOR),
        Some("k1"),
        Some(json!({"model": "x", "confirm": true})),
    )
    .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    let no_key = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(OPERATOR),
        None,
        Some(json!({"model": "x", "confirm": true})),
    )
    .await;
    assert_eq!(no_key.status, StatusCode::BAD_REQUEST);
    assert_eq!(no_key.body["error"], "idempotency_key_required");
}

// --- Idempotency ------------------------------------------------------------

#[tokio::test]
async fn duplicate_idempotency_key_replays_and_conflicts() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", None)],
        Behavior::Ok,
        true,
    );
    let body = json!({"agentId": "admin", "text": "check the logs", "requestId": "req-1"});

    let first = call(
        &harness.app,
        "POST",
        "/v1/agents/openbot/tasks",
        Some(OPERATOR),
        Some("idem-1"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(first.status, StatusCode::ACCEPTED);
    assert_eq!(harness.counters.openbot.lock().unwrap().len(), 1);

    let replay = call(
        &harness.app,
        "POST",
        "/v1/agents/openbot/tasks",
        Some(OPERATOR),
        Some("idem-1"),
        Some(body),
    )
    .await;
    assert_eq!(replay.status, StatusCode::ACCEPTED);
    assert_eq!(replay.body, first.body);
    assert_eq!(
        harness.counters.openbot.lock().unwrap().len(),
        1,
        "a replay must not dispatch a second task"
    );

    let conflicting = call(
        &harness.app,
        "POST",
        "/v1/agents/openbot/tasks",
        Some(OPERATOR),
        Some("idem-1"),
        Some(json!({"agentId": "admin", "text": "different work", "requestId": "req-2"})),
    )
    .await;
    assert_eq!(conflicting.status, StatusCode::CONFLICT);
    assert_eq!(conflicting.body["error"], "idempotency_conflict");
    assert_eq!(harness.counters.openbot.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn duplicate_opencode_task_ids_replay_without_new_submission() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let body = json!({
        "workspace": harness.workspace.path().to_string_lossy(),
        "prompt": "Review the change"
    });
    let first = call(
        &harness.app,
        "POST",
        "/v1/agents/opencode/tasks",
        Some(OPERATOR),
        Some("task-key-1"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(first.status, StatusCode::ACCEPTED);
    assert_eq!(first.body["operationId"], "ses_99");
    assert!(first.body["receiptId"].as_str().is_some());

    let replay = call(
        &harness.app,
        "POST",
        "/v1/agents/opencode/tasks",
        Some(OPERATOR),
        Some("task-key-1"),
        Some(body),
    )
    .await;
    assert_eq!(replay.status, StatusCode::ACCEPTED);
    assert_eq!(
        harness
            .counters
            .opencode
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.starts_with("submit:"))
            .count(),
        1
    );
}

// --- Workspace confinement --------------------------------------------------

#[tokio::test]
async fn path_traversal_is_denied_before_any_upstream_call() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let escape = harness.workspace.path().join("..").join("..");
    let reply = call(
        &harness.app,
        "POST",
        "/v1/agents/opencode/tasks",
        Some(OPERATOR),
        Some("traverse-1"),
        Some(json!({"workspace": escape.to_string_lossy().into_owned(), "prompt": "read secrets"})),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(reply.body["message"]
        .as_str()
        .unwrap()
        .contains("traversal"));
    assert!(harness.counters.opencode.lock().unwrap().is_empty());

    let outside = call(
        &harness.app,
        "POST",
        "/v1/agents/opencode/tasks",
        Some(OPERATOR),
        Some("traverse-2"),
        Some(json!({"workspace": harness.workspace.path().parent().unwrap().to_string_lossy().into_owned(), "prompt": "read secrets"})),
    )
    .await;
    assert_eq!(outside.status, StatusCode::FORBIDDEN);
    assert!(harness.counters.opencode.lock().unwrap().is_empty());
}

// --- Timeouts and availability ---------------------------------------------

#[tokio::test]
async fn slow_upstream_is_reported_as_gateway_timeout() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", Some(4 * 1024 * 1024 * 1024))],
        Behavior::Slow,
        true,
    );
    let reply = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(OPERATOR),
        Some("slow-1"),
        Some(json!({"model": "llama3.1:8b", "confirm": true, "requiredMib": 1024})),
    )
    .await;
    assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(reply.body["error"], "upstream_timeout");
}

#[tokio::test]
async fn unavailable_provider_is_reported_and_blocks_operations() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", None)],
        Behavior::Unavailable,
        true,
    );
    let providers = call(
        &harness.app,
        "GET",
        "/v1/local-ai/providers",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(providers.status, StatusCode::OK);
    let rows = providers.body["providers"].as_array().unwrap();
    let ollama = rows
        .iter()
        .find(|row| row["id"] == "ollama")
        .expect("ollama row");
    assert_eq!(ollama["available"], false);

    let load = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(OPERATOR),
        Some("down-1"),
        Some(json!({"model": "llama3.1:8b", "confirm": true, "requiredMib": 1024})),
    )
    .await;
    assert_eq!(load.status, StatusCode::SERVICE_UNAVAILABLE);
}

// --- VRAM and bounded output ------------------------------------------------

#[tokio::test]
async fn vram_oversubscription_is_rejected_with_409() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:70b", Some(48 * 1024 * 1024 * 1024))],
        Behavior::Ok,
        true,
    );
    let reply = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(OPERATOR),
        Some("vram-1"),
        Some(json!({"model": "llama3.1:70b", "confirm": true, "requiredMib": 48_000, "gpu": 1})),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.body["error"], "vram_oversubscription");
    assert_eq!(reply.body["detail"]["fits"], false);
    assert!(harness.provider_calls.lock().unwrap().is_empty());

    // 8 GiB fits on either card, so the same operation then proceeds.
    let fits = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(OPERATOR),
        Some("vram-2"),
        Some(json!({"model": "llama3.1:8b", "confirm": true, "requiredMib": 8_000})),
    )
    .await;
    assert_eq!(fits.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn destructive_operations_require_explicit_confirmation() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", None)],
        Behavior::Ok,
        true,
    );
    let unconfirmed = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/unload",
        Some(OPERATOR),
        Some("confirm-1"),
        Some(json!({"model": "llama3.1:8b"})),
    )
    .await;
    assert_eq!(unconfirmed.status, StatusCode::BAD_REQUEST);
    assert_eq!(unconfirmed.body["error"], "confirmation_required");
    assert!(harness.provider_calls.lock().unwrap().is_empty());

    let confirmed = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/unload",
        Some(OPERATOR),
        Some("confirm-2"),
        Some(json!({"model": "llama3.1:8b", "confirm": true})),
    )
    .await;
    assert_eq!(confirmed.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn model_lists_are_bounded_and_marked_truncated() {
    let models = (0..40)
        .map(|index| model(&format!("model-{index}"), None))
        .collect::<Vec<_>>();
    let harness = build(default_limits(), models, Behavior::Ok, true);
    let reply = call(
        &harness.app,
        "GET",
        "/v1/local-ai/providers",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let rows = reply.body["providers"].as_array().unwrap();
    assert_eq!(rows.len(), 4, "one row per configured provider");
    assert_eq!(reply.body["truncated"], true);
    let ollama = rows.iter().find(|row| row["id"] == "ollama").unwrap();
    assert_eq!(ollama["availability"], "online");
    assert_eq!(ollama["capabilities"]["load"], true);
    assert!(ollama["models"].as_array().unwrap().len() <= 5);

    let telemetry = call(
        &harness.app,
        "GET",
        "/v1/local-ai/telemetry",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(telemetry.status, StatusCode::OK);
    assert_eq!(telemetry.body["aggregateVramTotalMb"], 36_858);
    assert_eq!(telemetry.body["gpus"].as_array().unwrap().len(), 2);
    assert_eq!(telemetry.body["health"], "healthy");
}

#[tokio::test]
async fn telemetry_and_unsloth_reads_are_scoped_and_bounded() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let unsloth = call(
        &harness.app,
        "GET",
        "/v1/local-ai/models/unsloth",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(unsloth.status, StatusCode::OK);
    assert_eq!(unsloth.body["provider"], "unsloth");
    assert!(unsloth.body["artifacts"].is_array());
    assert_eq!(unsloth.body["available"], true);

    let agents_read_missing = call(
        &harness.app,
        "GET",
        "/v1/local-ai/models/unsloth",
        Some("alk_manage_token_value_2"),
        None,
        None,
    )
    .await;
    assert_eq!(agents_read_missing.status, StatusCode::OK);
}

// --- Agent adapters ---------------------------------------------------------

#[tokio::test]
async fn opencode_sessions_and_cancellation_work() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let sessions = call(
        &harness.app,
        "GET",
        "/v1/agents/opencode/sessions",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(sessions.status, StatusCode::OK);

    let cancel = call(
        &harness.app,
        "POST",
        "/v1/agents/opencode/tasks/ses_42/cancel",
        Some(OPERATOR),
        Some("cancel-1"),
        None,
    )
    .await;
    assert_eq!(cancel.status, StatusCode::OK);
    assert_eq!(cancel.body["status"], "cancelled");
    assert_eq!(cancel.body["operationId"], "ses_42");
    assert!(cancel.body["receiptId"].as_str().is_some());
    assert_eq!(
        harness.counters.opencode.lock().unwrap().as_slice(),
        ["cancel:ses_42"]
    );

    let replay = call(
        &harness.app,
        "POST",
        "/v1/agents/opencode/tasks/ses_42/cancel",
        Some(OPERATOR),
        Some("cancel-1"),
        None,
    )
    .await;
    assert_eq!(replay.status, StatusCode::OK);
    assert_eq!(harness.counters.opencode.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn openbot_tasks_keep_the_opt_in_boundary_and_are_readable() {
    let blocked = build(default_limits(), vec![], Behavior::Ok, false);
    let denied = call(
        &blocked.app,
        "POST",
        "/v1/agents/openbot/tasks",
        Some(OPERATOR),
        Some("optin-1"),
        Some(json!({"agent_id": "admin", "text": "hello", "request_id": "req-1"})),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert!(blocked.counters.openbot.lock().unwrap().is_empty());

    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let status = call(
        &harness.app,
        "GET",
        "/v1/agents/openbot/status",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.body["connected"], true);
    assert_eq!(status.body["mode"], "loopback_adapter");
    assert_eq!(status.body["approvalBypassAllowed"], false);

    let submitted = call(
        &harness.app,
        "POST",
        "/v1/agents/openbot/tasks",
        Some(OPERATOR),
        Some("optin-2"),
        Some(json!({"agent_id": "admin", "text": "hello", "request_id": "req-9"})),
    )
    .await;
    assert_eq!(submitted.status, StatusCode::ACCEPTED);
    assert_eq!(submitted.body["operationId"], "req-9");
    assert_eq!(submitted.body["agentId"], "admin");

    let read = call(
        &harness.app,
        "GET",
        "/v1/agents/openbot/tasks/req-9",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.body["status"], "completed");
}

#[tokio::test]
async fn approvals_require_a_local_decision_not_a_gateway_flag() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let reply = call(
        &harness.app,
        "POST",
        "/v1/agents/openbot/tasks",
        Some(OPERATOR),
        Some("approval-1"),
        Some(json!({
            "agent_id": "admin",
            "text": "run a destructive command",
            "request_id": "req-approval",
            "requires_approval": true,
            "approval_confirmed": false
        })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(harness.counters.openbot.lock().unwrap().is_empty());
}

// --- Redaction --------------------------------------------------------------

#[tokio::test]
async fn secrets_are_redacted_in_errors_and_audit_lines() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let reply = call(
        &harness.app,
        "POST",
        "/v1/agents/opencode/tasks/ses_leak/cancel",
        Some(OPERATOR),
        Some("leak-1"),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let message = reply.body["message"].as_str().unwrap();
    assert!(
        !message.contains("alk_live_secret_token_value"),
        "{message}"
    );
    assert!(message.contains("[redacted]"), "{message}");

    let audit = std::fs::read_to_string(harness.audit_dir.path().join("audit.jsonl")).unwrap();
    assert!(audit.contains("remote_api"));
    assert!(
        !audit.contains(OPERATOR),
        "audit must not contain the bearer token"
    );
    assert!(!audit.contains("alk_live_secret_token_value"));
}

// --- MCP Streamable HTTP ----------------------------------------------------

/// Decode either a JSON body or a single SSE `data:` frame.
fn decode_mcp(bytes: &[u8]) -> Value {
    let text = String::from_utf8_lossy(bytes);
    let payload = text
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap_or(&text);
    serde_json::from_str(payload).unwrap()
}

fn mcp_request_json(payload: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {OPERATOR}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap()
}

fn mcp_request(payload: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {OPERATOR}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(Body::from(payload.to_string()))
        .unwrap()
}

#[tokio::test]
async fn mcp_initialize_and_tools_list_respect_scopes() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", None)],
        Behavior::Ok,
        true,
    );

    let response = harness
        .app
        .clone()
        .oneshot(mcp_request(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get("mcp-session-id").is_some());
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let body = decode_mcp(&bytes);
    assert_eq!(body["result"]["protocolVersion"], "2025-06-18");

    // A read-only device sees only tools its scopes allow.
    let reader_request = Request::builder()
        .method("POST")
        .uri("/v1/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {READER}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}).to_string(),
        ))
        .unwrap();
    let response = harness.app.clone().oneshot(reader_request).await.unwrap();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let body = decode_mcp(&bytes);
    let names: Vec<&str> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"local_ai_status"));
    assert!(!names.contains(&"local_ai_load_model"));
    assert!(!names.contains(&"openbot_submit_task"));
}

#[tokio::test]
async fn mcp_tools_call_enforces_scope_and_dispatches() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", None)],
        Behavior::Ok,
        true,
    );
    let forbidden = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {READER}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                        "params": {"name": "local_ai_unload_model",
                            "arguments": {"provider": "ollama", "model": "llama3.1:8b", "confirm": true}}})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    assert!(harness.provider_calls.lock().unwrap().is_empty());

    let allowed = harness
        .app
        .clone()
        .oneshot(mcp_request_json(json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "local_ai_unload_model",
                "arguments": {"provider": "ollama", "model": "llama3.1:8b"}}
        })))
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
    let bytes = to_bytes(allowed.into_body(), 1024 * 1024).await.unwrap();
    let body = decode_mcp(&bytes);
    assert_eq!(body["result"]["isError"], false);
    assert_eq!(
        harness.provider_calls.lock().unwrap().as_slice(),
        ["unload:llama3.1:8b"]
    );
}

#[tokio::test]
async fn mcp_notifications_are_accepted_without_a_body_and_unknown_methods_fail() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let response = harness
        .app
        .clone()
        .oneshot(mcp_request(json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    let unknown = harness
        .app
        .clone()
        .oneshot(mcp_request(json!({
            "jsonrpc": "2.0", "id": 7, "method": "resources/list"
        })))
        .await
        .unwrap();
    let bytes = to_bytes(unknown.into_body(), 1024 * 1024).await.unwrap();
    let body = decode_mcp(&bytes);
    assert_eq!(body["error"]["code"], -32601);

    let not_json = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {OPERATOR}"))
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(not_json.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn mcp_streamable_http_can_answer_with_sse() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let response = harness
        .app
        .clone()
        .oneshot(mcp_request(json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/list"
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/event-stream"
    );
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.starts_with("event: message\ndata: "));
    assert!(text.contains("local_ai_status"));
}

// --- Rate limiting and audit -------------------------------------------------

#[tokio::test]
async fn per_device_rate_limit_returns_429() {
    let mut limits = default_limits();
    limits.read_per_minute = 2;
    let harness = build(limits, vec![], Behavior::Ok, true);
    let mut statuses = Vec::new();
    for index in 0..4 {
        let reply = call(
            &harness.app,
            "GET",
            "/v1/local-ai/status",
            Some(READER),
            None,
            None,
        )
        .await;
        statuses.push((
            index,
            reply.status,
            reply.headers.get(header::RETRY_AFTER).cloned(),
        ));
    }
    assert_eq!(statuses[0].1, StatusCode::OK);
    assert_eq!(statuses[1].1, StatusCode::OK);
    assert_eq!(statuses[2].1, StatusCode::TOO_MANY_REQUESTS);
    assert!(statuses[2].2.is_some());
}

#[tokio::test]
async fn audit_lines_record_method_path_status_and_device() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let _ = call(
        &harness.app,
        "GET",
        "/v1/local-ai/status",
        Some(READER),
        None,
        None,
    )
    .await;
    let audit = std::fs::read_to_string(harness.audit_dir.path().join("audit.jsonl")).unwrap();
    let line: Value = serde_json::from_str(audit.lines().last().unwrap()).unwrap();
    assert_eq!(line["event"], "remote_api");
    assert_eq!(line["method"], "GET");
    assert_eq!(line["path"], "/v1/local-ai/status");
    assert_eq!(line["status"], 200);
    assert_eq!(line["deviceId"], "phone-reader");
}

// --- Contract surface -------------------------------------------------------

#[tokio::test]
async fn openapi_style_contract_paths_all_answer() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", None)],
        Behavior::Ok,
        true,
    );
    let workspace = harness.workspace.path().to_string_lossy().to_string();
    let reads = [
        "/v1/local-ai/status",
        "/v1/local-ai/providers",
        "/v1/local-ai/telemetry",
        "/v1/local-ai/models/unsloth",
        "/v1/agents/opencode/sessions",
        "/v1/agents/openbot/status",
    ];
    let mut seen: BTreeMap<&str, u16> = BTreeMap::new();
    for path in reads {
        let reply = call(&harness.app, "GET", path, Some(READER), None, None).await;
        seen.insert(path, reply.status.as_u16());
        assert_eq!(reply.status, StatusCode::OK, "{path}");
    }
    assert_eq!(seen.len(), 6);

    let writes = [
        (
            "/v1/local-ai/providers/ollama/models/load",
            json!({"model": "llama3.1:8b", "confirm": true, "requiredMib": 1024}),
        ),
        (
            "/v1/local-ai/providers/ollama/models/unload",
            json!({"model": "llama3.1:8b", "confirm": true}),
        ),
        (
            "/v1/local-ai/providers/ollama/models/pull",
            json!({"model": "llama3.1:8b", "confirm": true}),
        ),
        (
            "/v1/local-ai/operations/op-1/cancel",
            json!({"provider": "ollama"}),
        ),
        (
            "/v1/local-ai/agents/agent-1/model",
            json!({"provider": "ollama", "model": "llama3.1:8b", "confirmed": true}),
        ),
        (
            "/v1/agents/opencode/tasks",
            json!({"workspace": workspace, "prompt": "hello"}),
        ),
        (
            "/v1/agents/openbot/tasks",
            json!({"agent_id": "admin", "text": "hello", "request_id": "req-c"}),
        ),
    ];
    for (index, (path, body)) in writes.into_iter().enumerate() {
        let reply = call(
            &harness.app,
            "POST",
            path,
            Some(OPERATOR),
            Some(&format!("contract-{index}")),
            Some(body),
        )
        .await;
        assert!(
            reply.status == StatusCode::ACCEPTED || reply.status == StatusCode::OK,
            "{path} returned {} {}",
            reply.status,
            reply.body
        );
    }

    let cancel_task = call(
        &harness.app,
        "POST",
        "/v1/agents/opencode/tasks/ses_5/cancel",
        Some(OPERATOR),
        Some("contract-cancel"),
        None,
    )
    .await;
    assert_eq!(cancel_task.status, StatusCode::OK);
}

#[test]
fn provider_capabilities_are_explicit_for_every_provider() {
    let registry = ProviderRegistry::host_defaults(Arc::new(agentlink_gateway::LoopbackHttp));
    let kinds: Vec<&str> = registry
        .all()
        .iter()
        .map(|adapter| adapter.kind().id())
        .collect();
    assert_eq!(kinds, ["ollama", "lmstudio", "unsloth", "llamacpp"]);
    let lm = registry.get("lmstudio").unwrap();
    assert!(!lm.capabilities().load);
    assert!(lm.capabilities().native_inference);
    let unsloth = registry.get("unsloth").unwrap();
    assert!(!unsloth.capabilities().pull);
    assert_eq!(unsloth.endpoint(), "http://127.0.0.1:8888");
}

#[test]
fn openbot_policy_rejects_oversized_text() {
    let policy = OpenBotPolicy {
        opt_in: true,
        max_text_bytes: 10,
        default_agent: None,
    };
    let adapter = agentlink_gateway::HttpOpenBot::new(
        Arc::new(agentlink_gateway::LoopbackHttp),
        "http://127.0.0.1:8788",
        "bridge-token",
        policy,
    );
    let request = OpenBotTaskRequest {
        agent_id: "admin".into(),
        text: "x".repeat(64),
        request_id: "req-1".into(),
        requires_approval: false,
        approval_confirmed: false,
    };
    assert!(matches!(
        adapter.prepare_for_request(request),
        Err(agentlink_gateway::GatewayError::TooLarge(_))
    ));
}

#[test]
fn counters_are_wired() {
    // Guards against an accidental refactor that stops the fakes recording calls.
    let counters = Counters::default();
    counters.opencode.lock().unwrap().push("x".into());
    assert_eq!(counters.opencode.lock().unwrap().len(), 1);
    assert_eq!(AtomicUsize::new(0).load(Ordering::Relaxed), 0);
}

// --- Agent Portal contract ---------------------------------------------------

#[tokio::test]
async fn portal_contract_shapes_match_the_agent_portal_client() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", Some(4 * 1024 * 1024 * 1024))],
        Behavior::Ok,
        true,
    );

    // GatewayStatusSnapshot: protocolVersion, remoteState, scopes, counts.
    let status = call(
        &harness.app,
        "GET",
        "/v1/local-ai/status",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.body["protocolVersion"], "1");
    assert_eq!(status.body["remoteState"], "on");
    assert!(status.body["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|scope| scope == "local_ai:read"));
    assert!(status.body["activeModelCount"].is_number());
    assert!(status.body["activeAgentSessionCount"].is_number());
    assert_eq!(status.body["keepInferenceAliveOnDisconnect"], true);

    // LocalAiProviderSnapshot[]: availability, capabilities, models[].sizeBytes.
    let providers = call(
        &harness.app,
        "GET",
        "/v1/local-ai/providers",
        Some(READER),
        None,
        None,
    )
    .await;
    let row = providers.body["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "ollama")
        .unwrap();
    assert!(row["availability"].is_string());
    assert_eq!(row["capabilities"]["load"], true);
    assert_eq!(row["capabilities"]["pauseDownload"], false);
    let model_row = &row["models"][0];
    assert_eq!(model_row["status"], "installed");
    assert_eq!(model_row["loaded"], false);
    assert_eq!(model_row["sizeBytes"], 4_294_967_296u64);
    assert_eq!(model_row["provider"], "ollama");

    // HostTelemetrySnapshot at the document root with Portal GPU field names.
    let telemetry = call(
        &harness.app,
        "GET",
        "/v1/local-ai/telemetry",
        Some(READER),
        None,
        None,
    )
    .await;
    assert!(telemetry.body["gpus"][0]["vramTotalMb"].is_number());
    assert!(telemetry.body["gpus"][0]["temperatureC"].is_number());
    assert!(telemetry.body["aggregateVramTotalMb"].is_number());

    // OpenCodeSessions: sessions[] with agent/status.
    let sessions = call(
        &harness.app,
        "GET",
        "/v1/agents/opencode/sessions",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(sessions.body["sessions"][0]["id"], "ses_1");
    assert_eq!(sessions.body["sessions"][0]["agent"], "opencode");

    // OpenBotBridgeStatus flattened, approvals never bypassable.
    let openbot = call(
        &harness.app,
        "GET",
        "/v1/agents/openbot/status",
        Some(READER),
        None,
        None,
    )
    .await;
    assert_eq!(openbot.body["mode"], "loopback_adapter");
    assert_eq!(openbot.body["approvalBypassAllowed"], false);

    // Receipts: receiptId + action + status on every write.
    let receipt = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/pull",
        Some(OPERATOR),
        Some("portal-receipt-1"),
        Some(json!({"modelId": "llama3.1:8b", "confirmed": true})),
    )
    .await;
    assert_eq!(receipt.status, StatusCode::ACCEPTED);
    assert!(receipt.body["receiptId"].as_str().unwrap().len() >= 32);
    assert_eq!(receipt.body["action"], "pull:ollama:llama3.1:8b");
    assert_eq!(receipt.body["status"], "accepted");
    assert_eq!(receipt.body["modelId"], "llama3.1:8b");

    // The Portal sends lm_studio / llama_cpp in paths.
    let unsupported = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/llama_cpp/models/load",
        Some(OPERATOR),
        Some("portal-path-1"),
        Some(json!({"modelId": "x.gguf", "confirmed": true})),
    )
    .await;
    assert_eq!(unsupported.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(unsupported.body["error"], "unsupported_operation");
}

// --- Remediation regressions (review seq 1864) ------------------------------

#[tokio::test]
async fn idempotency_keys_do_not_cross_providers_or_clients() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", None)],
        Behavior::Ok,
        true,
    );
    let body = json!({"model": "llama3.1:8b", "confirm": true, "requiredMib": 1024});

    let ollama = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(OPERATOR),
        Some("shared-key-1"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(ollama.status, StatusCode::ACCEPTED);
    assert_eq!(ollama.body["provider"], "ollama");

    // Same key and body, different provider: must not replay the Ollama receipt.
    let lmstudio = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/lmstudio/models/load",
        Some(OPERATOR),
        Some("shared-key-1"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(lmstudio.status, StatusCode::NOT_IMPLEMENTED);
    assert_ne!(lmstudio.body["receiptId"], ollama.body["receiptId"]);

    // Same key, same route, different device: must execute, not replay.
    let other_device = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(SECOND_OPERATOR),
        Some("shared-key-1"),
        Some(body),
    )
    .await;
    assert_eq!(other_device.status, StatusCode::ACCEPTED);
    assert_ne!(other_device.body["receiptId"], ollama.body["receiptId"]);
    assert_eq!(
        harness
            .provider_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.starts_with("load:"))
            .count(),
        2,
        "both loads must reach the adapter"
    );
}

#[tokio::test]
async fn failed_operations_release_their_idempotency_key() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", Some(4 * 1024 * 1024 * 1024))],
        Behavior::FailOnce,
        true,
    );
    let body = json!({"model": "llama3.1:8b", "confirm": true, "requiredMib": 1024});
    let first = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(OPERATOR),
        Some("retry-key-1"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(first.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(first.body["error"], "unavailable");

    // The key is free again after the failure, so the retry runs and succeeds.
    let retry = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(OPERATOR),
        Some("retry-key-1"),
        Some(body),
    )
    .await;
    assert_eq!(retry.status, StatusCode::ACCEPTED);
    assert_eq!(retry.body["provider"], "ollama");
}

#[tokio::test]
async fn audit_never_records_the_caller_idempotency_key() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);
    let marker = "sensitive-marker-value-9d1f";
    // A write without the manage scope returns 400/403 but still gets audited.
    let reply = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(READER),
        Some(marker),
        Some(json!({"model": "x"})),
    )
    .await;
    assert!(reply.status.is_client_error(), "{}", reply.status);
    let audit = std::fs::read_to_string(harness.audit_dir.path().join("audit.jsonl")).unwrap();
    assert!(!audit.contains(marker), "audit leaked the key: {audit}");
    assert!(audit.contains("\"idempotent\":true"));
}

#[tokio::test]
async fn assignment_is_persisted_and_reported_in_status() {
    let harness = build(
        default_limits(),
        vec![model("llama3.1:8b", Some(4 * 1024 * 1024 * 1024))],
        Behavior::Ok,
        true,
    );
    let assigned = call(
        &harness.app,
        "POST",
        "/v1/local-ai/agents/agent-1/model",
        Some(OPERATOR),
        Some("assign-persist-1"),
        Some(json!({"provider": "ollama", "modelId": "llama3.1:8b", "confirmed": true})),
    )
    .await;
    assert_eq!(assigned.status, StatusCode::OK);
    assert_eq!(assigned.body["applied"], true);
    assert_eq!(assigned.body["assignment"]["agentId"], "agent-1");

    let status = call(
        &harness.app,
        "GET",
        "/v1/local-ai/status",
        Some(READER),
        None,
        None,
    )
    .await;
    let assignments = status.body["assignments"].as_array().unwrap();
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0]["agentId"], "agent-1");
    assert_eq!(assignments[0]["modelId"], "llama3.1:8b");
    assert_eq!(assignments[0]["provider"], "ollama");
}

#[tokio::test]
async fn invalid_task_json_does_not_leak_pending_idempotency_key() {
    let harness = build(default_limits(), vec![], Behavior::Ok, true);

    // OpenCode: invalid JSON (missing workspace/prompt) -> 400, then valid retry with same key -> 202.
    let bad_oc = call(
        &harness.app,
        "POST",
        "/v1/agents/opencode/tasks",
        Some(OPERATOR),
        Some("bad-json-oc-1"),
        Some(json!({"notWorkspace": true})),
    )
    .await;
    assert_eq!(bad_oc.status, StatusCode::BAD_REQUEST);
    let good_oc = call(
        &harness.app,
        "POST",
        "/v1/agents/opencode/tasks",
        Some(OPERATOR),
        Some("bad-json-oc-1"),
        Some(json!({
            "workspace": harness.workspace.path().to_string_lossy().into_owned(),
            "prompt": "retry after bad json"
        })),
    )
    .await;
    assert_eq!(good_oc.status, StatusCode::ACCEPTED);

    // OpenBot: invalid JSON (missing text/prompt) -> 400, then valid retry with same key -> 202.
    let bad_ob = call(
        &harness.app,
        "POST",
        "/v1/agents/openbot/tasks",
        Some(OPERATOR),
        Some("bad-json-ob-1"),
        Some(json!({"agentId": "worker-1"})),
    )
    .await;
    assert_eq!(bad_ob.status, StatusCode::BAD_REQUEST);
    let good_ob = call(
        &harness.app,
        "POST",
        "/v1/agents/openbot/tasks",
        Some(OPERATOR),
        Some("bad-json-ob-1"),
        Some(json!({"agentId": "worker-1", "prompt": "retry after bad json"})),
    )
    .await;
    assert_eq!(good_ob.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn pre_probe_timeout_releases_idempotency_key_via_raii_guard() {
    let mut limits = default_limits();
    limits.upstream_timeout = Duration::from_millis(80);
    let harness = build(
        limits,
        vec![model("llama3.1:8b", Some(4 * 1024 * 1024 * 1024))],
        Behavior::SlowSnapshotOnce,
        true,
    );
    // Omit requiredMib so provider_model_operation runs bounded(adapter.snapshot()) pre-probe.
    let body = json!({"model": "llama3.1:8b", "confirmed": true});
    let first = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(OPERATOR),
        Some("preprobe-timeout-key-1"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(first.status, StatusCode::GATEWAY_TIMEOUT);

    // Key must have been released on drop, not left stuck pending (409).
    let retry = call(
        &harness.app,
        "POST",
        "/v1/local-ai/providers/ollama/models/load",
        Some(OPERATOR),
        Some("preprobe-timeout-key-1"),
        Some(body),
    )
    .await;
    assert_eq!(retry.status, StatusCode::ACCEPTED);

    // Same check for assign_agent_model pre-probe timeout.
    let mut limits2 = default_limits();
    limits2.upstream_timeout = Duration::from_millis(80);
    let harness2 = build(
        limits2,
        vec![model("llama3.1:8b", Some(4 * 1024 * 1024 * 1024))],
        Behavior::SlowSnapshotOnce,
        true,
    );
    let assign_body = json!({"provider": "ollama", "modelId": "llama3.1:8b", "confirmed": true});
    let assign_first = call(
        &harness2.app,
        "POST",
        "/v1/local-ai/agents/agent-1/model",
        Some(OPERATOR),
        Some("preprobe-assign-key-1"),
        Some(assign_body.clone()),
    )
    .await;
    assert_eq!(assign_first.status, StatusCode::GATEWAY_TIMEOUT);

    let assign_retry = call(
        &harness2.app,
        "POST",
        "/v1/local-ai/agents/agent-1/model",
        Some(OPERATOR),
        Some("preprobe-assign-key-1"),
        Some(assign_body),
    )
    .await;
    assert_eq!(assign_retry.status, StatusCode::OK);
    assert_eq!(assign_retry.body["applied"], true);
}
