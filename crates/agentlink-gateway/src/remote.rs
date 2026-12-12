//! Authenticated remote v1 API for the Agent Portal.
//!
//! Design rules enforced here:
//! - `401` for a missing, unknown or revoked bearer token; `403` for a live
//!   token without the route's scope.
//! - Writes require an `Idempotency-Key`; a replay returns the stored response,
//!   a different payload for the same key is `409`.
//! - Per-device rate limiting, upstream timeouts, bounded output and redacted
//!   audit lines.
//! - All upstream traffic stays on loopback (`127.0.0.1`); there is no shell or
//!   unconfined filesystem endpoint.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::net::TcpListener;

use crate::agents::{OpenBotApi, OpenBotTaskRequest, OpenCodeApi, OpenCodeTaskRequest};
use crate::assignments::{AgentAssignment, AssignmentStore, MemoryAssignmentStore};
use crate::audit::AuditLog;
use crate::error::GatewayError;
use crate::mcp::{self, McpBackend, McpOutcome};
use crate::portal;
use crate::providers::{ProviderAdapter, ProviderRegistry};
use crate::redact::redact;
use crate::scope::{Scope, ScopedAuthenticator, ScopedPrincipal};
use crate::telemetry::TelemetrySource;

#[derive(Debug, Clone)]
pub struct Limits {
    pub max_body_bytes: usize,
    pub max_models: usize,
    pub max_text_bytes: usize,
    pub upstream_timeout: Duration,
    /// Deadline for the aggregate status view, which must stay responsive.
    pub status_timeout: Duration,
    pub read_per_minute: u32,
    pub write_per_minute: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_body_bytes: 256 * 1024,
            max_models: 200,
            max_text_bytes: 1024 * 1024,
            upstream_timeout: Duration::from_secs(20),
            status_timeout: Duration::from_secs(6),
            read_per_minute: 600,
            write_per_minute: 120,
        }
    }
}

#[derive(Clone)]
pub struct RemoteState {
    auth: Arc<dyn ScopedAuthenticator>,
    providers: Arc<ProviderRegistry>,
    telemetry: Arc<dyn TelemetrySource>,
    opencode: Arc<dyn OpenCodeApi>,
    openbot: Arc<dyn OpenBotApi>,
    audit: AuditLog,
    idempotency: Arc<IdempotencyStore>,
    assignments: Arc<dyn AssignmentStore>,
    openbot_default_agent: Option<String>,
    read_limiter: Arc<RateLimiter>,
    write_limiter: Arc<RateLimiter>,
    limits: Limits,
}

impl RemoteState {
    pub fn new(
        auth: Arc<dyn ScopedAuthenticator>,
        providers: Arc<ProviderRegistry>,
        telemetry: Arc<dyn TelemetrySource>,
        opencode: Arc<dyn OpenCodeApi>,
        openbot: Arc<dyn OpenBotApi>,
        audit: AuditLog,
        limits: Limits,
    ) -> Self {
        let read_limiter = Arc::new(RateLimiter::new(
            limits.read_per_minute,
            Duration::from_secs(60),
        ));
        let write_limiter = Arc::new(RateLimiter::new(
            limits.write_per_minute,
            Duration::from_secs(60),
        ));
        Self {
            auth,
            providers,
            telemetry,
            opencode,
            openbot,
            audit,
            idempotency: Arc::new(IdempotencyStore::new(Duration::from_secs(3600))),
            assignments: Arc::new(MemoryAssignmentStore::new()),
            openbot_default_agent: None,
            read_limiter,
            write_limiter,
            limits,
        }
    }

    /// Durable store for agent model routing (file-backed in the hub).
    pub fn with_assignment_store(mut self, assignments: Arc<dyn AssignmentStore>) -> Self {
        self.assignments = assignments;
        self
    }

    /// Agent used when an OpenBot task omits the agent id (Portal payloads do).
    pub fn with_openbot_default_agent(mut self, agent_id: impl Into<String>) -> Self {
        self.openbot_default_agent = Some(agent_id.into());
        self
    }

    pub fn with_limiters(
        mut self,
        read_limiter: Arc<RateLimiter>,
        write_limiter: Arc<RateLimiter>,
    ) -> Self {
        self.read_limiter = read_limiter;
        self.write_limiter = write_limiter;
        self
    }

    fn provider(&self, id: &str) -> Result<Arc<dyn ProviderAdapter>, ApiError> {
        let canonical = portal::canonical_provider_id(id)
            .ok_or_else(|| ApiError::not_found(format!("unknown provider {id}")))?;
        self.providers
            .get(canonical)
            .ok_or_else(|| ApiError::not_found(format!("unknown provider {id}")))
    }

    /// Like [`Self::bounded`] but with the aggregate-status deadline and a
    /// fallback value, so a slow host probe never fails the whole status call.
    async fn bounded_or<T>(
        &self,
        future: impl std::future::Future<Output = Result<T, GatewayError>>,
        fallback: T,
    ) -> T {
        match tokio::time::timeout(self.limits.status_timeout, future).await {
            Ok(Ok(value)) => value,
            Ok(Err(_)) | Err(_) => fallback,
        }
    }

    async fn bounded<T>(
        &self,
        future: impl std::future::Future<Output = Result<T, GatewayError>>,
    ) -> Result<T, ApiError> {
        match tokio::time::timeout(self.limits.upstream_timeout, future).await {
            Ok(result) => result.map_err(ApiError::from),
            Err(_) => Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "upstream_timeout",
                "the local service did not answer in time",
            )),
        }
    }
}

// --- Errors -----------------------------------------------------------------

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    extra: Option<Value>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: redact(&message.into()),
            extra: None,
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    fn with_extra(mut self, extra: Value) -> Self {
        self.extra = Some(extra);
        self
    }
}

impl From<GatewayError> for ApiError {
    fn from(error: GatewayError) -> Self {
        let (status, code) = match &error {
            GatewayError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            GatewayError::Forbidden(_) => (StatusCode::FORBIDDEN, "forbidden"),
            GatewayError::NotFound | GatewayError::UnknownAgent => {
                (StatusCode::NOT_FOUND, "not_found")
            }
            GatewayError::BadRequest(_) => (StatusCode::BAD_REQUEST, "bad_request"),
            GatewayError::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
            GatewayError::Unsupported(_) => (StatusCode::NOT_IMPLEMENTED, "unsupported"),
            GatewayError::Timeout(_) => (StatusCode::GATEWAY_TIMEOUT, "timeout"),
            GatewayError::TooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
            GatewayError::Unavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
            GatewayError::Paused => (StatusCode::SERVICE_UNAVAILABLE, "paused"),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        };
        let message = match &error {
            GatewayError::Forbidden(detail)
            | GatewayError::BadRequest(detail)
            | GatewayError::Conflict(detail)
            | GatewayError::Unsupported(detail)
            | GatewayError::Timeout(detail)
            | GatewayError::TooLarge(detail)
            | GatewayError::Unavailable(detail) => detail.clone(),
            other => other.to_string(),
        };
        Self::new(status, code, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.code, "message": self.message });
        if let (Some(extra), Some(object)) = (self.extra, body.as_object_mut()) {
            object.insert("detail".into(), extra);
        }
        (self.status, Json(body)).into_response()
    }
}

// --- Authentication, rate limiting, audit -----------------------------------

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() || token.len() > 512 {
        return None;
    }
    Some(token.to_string())
}

async fn authorize(State(state): State<RemoteState>, mut request: Request, next: Next) -> Response {
    let Some(token) = bearer_token(request.headers()) else {
        return ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a bearer token is required",
        )
        .into_response();
    };
    let principal = match state.auth.authenticate_scoped(&token).await {
        Ok(principal) => principal,
        Err(_) => {
            return ApiError::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "the bearer token is unknown or revoked",
            )
            .into_response()
        }
    };
    let is_read = matches!(
        request.method(),
        &axum::http::Method::GET | &axum::http::Method::HEAD
    );
    let limiter = if is_read {
        &state.read_limiter
    } else {
        &state.write_limiter
    };
    if !limiter.check(&principal.device_id) {
        state.audit.record(json!({
            "event": "rate_limited",
            "deviceId": principal.device_id,
            "path": request.uri().path(),
        }));
        let mut response = ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many requests for this device",
        )
        .into_response();
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        return response;
    }

    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    // The Idempotency-Key is caller-supplied and may itself be sensitive, so
    // only its presence is recorded, never its value.
    let idempotent = request.headers().contains_key("idempotency-key");
    request.extensions_mut().insert(principal.clone());
    let started = Instant::now();
    let response = next.run(request).await;
    let status = response.status().as_u16();
    state.audit.record(json!({
        "event": "remote_api",
        "deviceId": principal.device_id,
        "tokenId": principal.token_id,
        "method": method,
        "path": path,
        "status": status,
        "durationMs": started.elapsed().as_millis() as u64,
        "idempotent": idempotent,
    }));
    response
}

fn principal_of(request: &Request) -> Result<ScopedPrincipal, ApiError> {
    request
        .extensions()
        .get::<ScopedPrincipal>()
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "authentication context is missing",
            )
        })
}

fn require(principal: &ScopedPrincipal, scope: Scope) -> Result<(), ApiError> {
    principal.require(scope).map_err(|_| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden_scope",
            format!("missing required scope {}", scope.as_str()),
        )
        .with_extra(json!({ "requiredScope": scope.as_str() }))
    })
}

#[derive(Debug)]
pub struct RateLimiter {
    inner: Mutex<HashMap<String, (Instant, u32)>>,
    limit: u32,
    window: Duration,
}

impl RateLimiter {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            limit,
            window,
        }
    }

    pub fn check(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let entry = guard.entry(key.to_string()).or_insert((now, 0));
        if now.duration_since(entry.0) >= self.window {
            *entry = (now, 0);
        }
        entry.1 = entry.1.saturating_add(1);
        entry.1 <= self.limit
    }
}

// --- Idempotency ------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Reservation {
    Reserved,
    Replay { status: u16, body: Value },
    Conflict(String),
}

#[derive(Debug, Clone)]
struct IdempotentEntry {
    fingerprint: u64,
    status: u16,
    body: Value,
    created: Instant,
    pending: bool,
}

#[derive(Debug)]
pub struct IdempotencyStore {
    inner: Mutex<HashMap<String, IdempotentEntry>>,
    ttl: Duration,
}

impl IdempotencyStore {
    pub fn new(ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            ttl,
        }
    }

    pub fn reserve(&self, key: &str, fingerprint: u64) -> Reservation {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        guard.retain(|_, entry| now.duration_since(entry.created) < self.ttl);
        match guard.get(key) {
            Some(entry) if entry.fingerprint != fingerprint => Reservation::Conflict(
                "Idempotency-Key already belongs to a different request".into(),
            ),
            Some(entry) if entry.pending => Reservation::Conflict(
                "an identical request with this Idempotency-Key is still running".into(),
            ),
            Some(entry) => Reservation::Replay {
                status: entry.status,
                body: entry.body.clone(),
            },
            None => {
                guard.insert(
                    key.to_string(),
                    IdempotentEntry {
                        fingerprint,
                        status: 0,
                        body: Value::Null,
                        created: now,
                        pending: true,
                    },
                );
                Reservation::Reserved
            }
        }
    }

    pub fn complete(&self, key: &str, fingerprint: u64, status: u16, body: Value) {
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        guard.insert(
            key.to_string(),
            IdempotentEntry {
                fingerprint,
                status,
                body,
                created: Instant::now(),
                pending: false,
            },
        );
    }

    pub fn release(&self, key: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if guard.get(key).map(|entry| entry.pending).unwrap_or(false) {
            guard.remove(key);
        }
    }
}

/// RAII guard that releases a pending idempotency reservation on drop unless
/// [`Self::complete`] records the finished response, so early `?` returns
/// (including pre-probe timeouts) cannot leave a key stuck `pending`.
struct IdempotencyGuard<'a> {
    store: &'a IdempotencyStore,
    key: String,
    fingerprint: u64,
    completed: bool,
}

impl<'a> IdempotencyGuard<'a> {
    fn new(store: &'a IdempotencyStore, key: String, fingerprint: u64) -> Self {
        Self {
            store,
            key,
            fingerprint,
            completed: false,
        }
    }

    fn complete(mut self, status: u16, body: Value) {
        self.store
            .complete(&self.key, self.fingerprint, status, body);
        self.completed = true;
    }
}

impl Drop for IdempotencyGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.store.release(&self.key);
        }
    }
}

/// FNV-1a over the route and raw body. This only needs to distinguish request
/// payloads for one client key, not to be a cryptographic digest.
pub fn fingerprint(route: &str, body: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in route.as_bytes().iter().chain(body.iter()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    hash
}

/// One token's key on one exact route. Two providers, two agents or two
/// devices can never replay each other's receipt, and a failed request frees
/// its key because the store entry is released on error.
fn reservation_key(principal: &ScopedPrincipal, route: &str, header_key: &str) -> String {
    format!("{}\u{1f}{}\u{1f}{}", principal.token_id, route, header_key)
}

fn idempotency_key(headers: &HeaderMap) -> Result<String, ApiError> {
    match headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
    {
        Some(key) if !key.trim().is_empty() && key.len() <= 200 => Ok(key.trim().to_string()),
        Some(_) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
            "Idempotency-Key must be 1-200 characters",
        )),
        None => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "idempotency_key_required",
            "this operation requires an Idempotency-Key header",
        )),
    }
}

// --- Request helpers --------------------------------------------------------

fn parse_body(body: &Bytes, limits: &Limits) -> Result<Value, ApiError> {
    if body.len() > limits.max_body_bytes {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "request body exceeds the configured limit",
        ));
    }
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "request body must be a JSON object",
        )
    })
}

fn text_field<'a>(body: &'a Value, key: &str) -> Result<&'a str, ApiError> {
    body.get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                format!("{key} is required"),
            )
        })
}

fn bool_field(body: &Value, key: &str) -> bool {
    body.get(key)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

fn bool_field_any(body: &Value, keys: &[&str]) -> bool {
    keys.iter().any(|key| bool_field(body, key))
}

/// Accept the gateway's own field name and the Portal's (`model` / `modelId`).
fn text_field_any<'a>(body: &'a Value, keys: &[&str]) -> Result<&'a str, ApiError> {
    for key in keys {
        if let Ok(value) = text_field(body, key) {
            return Ok(value);
        }
    }
    Err(ApiError::new(
        StatusCode::BAD_REQUEST,
        "invalid_body",
        format!("{} is required", keys.join(" or ")),
    ))
}

// --- Handlers ---------------------------------------------------------------

async fn local_ai_status(
    State(state): State<RemoteState>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::LocalAiRead)?;
    let snapshots = state
        .bounded_or(
            async { Ok::<_, GatewayError>(state.providers.snapshots().await) },
            Vec::new(),
        )
        .await;
    let offline = crate::telemetry::TelemetrySnapshot {
        available: false,
        detail: "telemetry did not answer in time".into(),
        gpus: Vec::new(),
        host: None,
        aggregate_total_mib: 0,
        aggregate_used_mib: 0,
        aggregate_free_mib: 0,
    };
    let telemetry = state
        .bounded_or(
            async { Ok::<_, GatewayError>(state.telemetry.snapshot().await) },
            offline,
        )
        .await;
    let sessions = state
        .bounded_or(state.opencode.sessions(), serde_json::Value::Null)
        .await
        .get("data")
        .or(None)
        .and_then(|rows| rows.as_array())
        .map(|rows| rows.len())
        .unwrap_or(0);
    let granted: Vec<Scope> = Scope::ALL
        .into_iter()
        .filter(|scope| principal.has(*scope))
        .collect();
    let assignments = state.assignments.list();
    Ok(Json(portal::status(
        &snapshots,
        &telemetry,
        &granted,
        sessions,
        &assignments,
    )))
}

async fn local_ai_providers(
    State(state): State<RemoteState>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::LocalAiRead)?;
    let snapshots = state
        .bounded(async { Ok::<_, GatewayError>(state.providers.snapshots().await) })
        .await?;
    let total = snapshots.len();
    let rows: Vec<Value> = snapshots
        .iter()
        .map(|snapshot| portal::provider_row_bounded(snapshot, state.limits.max_models))
        .collect();
    Ok(Json(portal::providers(&rows, total)))
}

async fn local_ai_telemetry(
    State(state): State<RemoteState>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::LocalAiRead)?;
    let snapshot = state
        .bounded(async { Ok::<_, GatewayError>(state.telemetry.snapshot().await) })
        .await?;
    Ok(Json(portal::telemetry(&snapshot)))
}

async fn unsloth_models(
    State(state): State<RemoteState>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::LocalAiRead)?;
    let adapter = state.provider("unsloth")?;
    let snapshot = state
        .bounded(async { Ok::<_, GatewayError>(adapter.snapshot().await) })
        .await?;
    let python_native = snapshot
        .notes
        .iter()
        .any(|note| note.contains("Native Unsloth Python package detected"));
    Ok(Json(portal::unsloth_artifacts(&snapshot, python_native)))
}

async fn provider_model_operation(
    State(state): State<RemoteState>,
    request: Request,
    provider_id: String,
    operation: String,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::LocalAiManage)?;
    let adapter = state.provider(&provider_id)?;
    let header_key = idempotency_key(request.headers())?;
    let body = axum::body::to_bytes(request.into_body(), state.limits.max_body_bytes)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "request body exceeds the configured limit",
            )
        })?;
    // The route carries the provider and the operation so the same key cannot
    // replay an Ollama receipt for an LM Studio request.
    let route = format!(
        "/v1/local-ai/providers/{}/models/{operation}",
        adapter.kind().id()
    );
    let key = reservation_key(&principal, &route, &header_key);
    let print = fingerprint(&route, &body);
    let parsed = parse_body(&body, &state.limits)?;
    let model = text_field_any(&parsed, &["model", "modelId"])?.to_string();
    let confirmed = bool_field_any(&parsed, &["confirm", "confirmed"]);

    let reservation = match state.idempotency.reserve(&key, print) {
        Reservation::Replay { status, body } => return Ok((status_code(status), Json(body))),
        Reservation::Conflict(message) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_conflict",
                message,
            ))
        }
        Reservation::Reserved => IdempotencyGuard::new(&state.idempotency, key, print),
    };

    let capabilities = adapter.capabilities();
    let supported = match operation.as_str() {
        "load" => capabilities.load,
        "unload" => capabilities.unload,
        "pull" => capabilities.pull,
        _ => false,
    };
    if !supported {
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported_operation",
            format!(
                "{} does not expose {operation} over HTTP; use its own app or CLI",
                adapter.kind().id()
            ),
        ));
    }
    if !confirmed {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "confirmation_required",
            "set confirmed:true to acknowledge a disruptive or large operation",
        ));
    }

    if operation == "load" {
        let required_mib = match parsed.get("requiredMib").and_then(|value| value.as_u64()) {
            Some(value) => value,
            None => {
                let snapshot = state
                    .bounded(async { Ok::<_, GatewayError>(adapter.snapshot().await) })
                    .await?;
                snapshot
                    .models
                    .iter()
                    .find(|record| record.id == model)
                    .and_then(|record| record.size_bytes)
                    .map(|bytes| bytes / (1024 * 1024))
                    .unwrap_or(0)
            }
        };
        let target = placement_gpu(&parsed);
        let plan = state
            .bounded(async { Ok(state.telemetry.plan_vram(required_mib, target).await) })
            .await?;
        if !plan.fits {
            state.audit.record(json!({
                "event": "vram_oversubscription",
                "deviceId": principal.device_id,
                "provider": provider_id,
                "model": model,
                "requiredMib": required_mib,
            }));
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "vram_oversubscription",
                plan.reason.clone(),
            )
            .with_extra(json!(plan)));
        }
        let result = state
            .bounded(async { adapter.load(&model, target).await })
            .await?;
        let action = format!("load:{}:{model}", adapter.kind().id());
        let mut body = portal::receipt(
            &action,
            "accepted",
            None,
            format!("{model} accepted for load on {}", adapter.kind().id()),
        );
        if let Some(object) = body.as_object_mut() {
            object.insert("provider".into(), json!(adapter.kind().id()));
            object.insert("operation".into(), json!("load"));
            object.insert("model".into(), json!(model));
            object.insert("modelId".into(), json!(model));
            object.insert("vram".into(), json!(plan));
            object.insert("result".into(), result);
        }
        reservation.complete(202, body.clone());
        return Ok((StatusCode::ACCEPTED, Json(body)));
    }

    let result = match operation.as_str() {
        "unload" => {
            state
                .bounded(async { adapter.unload(&model).await })
                .await?
        }
        "pull" => state.bounded(async { adapter.pull(&model).await }).await?,
        other => {
            return Err(ApiError::not_found(format!("unknown operation {other}")));
        }
    };
    let action = format!("{operation}:{}:{model}", adapter.kind().id());
    let mut body = portal::receipt(
        &action,
        "accepted",
        None,
        format!(
            "{model} accepted for {operation} on {}",
            adapter.kind().id()
        ),
    );
    if let Some(object) = body.as_object_mut() {
        object.insert("provider".into(), json!(adapter.kind().id()));
        object.insert("operation".into(), json!(operation));
        object.insert("model".into(), json!(model));
        object.insert("modelId".into(), json!(model));
        object.insert("result".into(), result);
    }
    reservation.complete(202, body.clone());
    Ok((StatusCode::ACCEPTED, Json(body)))
}

async fn provider_load(
    State(state): State<RemoteState>,
    Path(provider): Path<String>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    provider_model_operation(State(state), request, provider, "load".into()).await
}

async fn provider_unload(
    State(state): State<RemoteState>,
    Path(provider): Path<String>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    provider_model_operation(State(state), request, provider, "unload".into()).await
}

async fn provider_pull(
    State(state): State<RemoteState>,
    Path(provider): Path<String>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    provider_model_operation(State(state), request, provider, "pull".into()).await
}

async fn cancel_operation(
    State(state): State<RemoteState>,
    Path(operation_id): Path<String>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::LocalAiManage)?;
    let header_key = idempotency_key(request.headers())?;
    let body = axum::body::to_bytes(request.into_body(), state.limits.max_body_bytes)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "request body exceeds the configured limit",
            )
        })?;
    let parsed = parse_body(&body, &state.limits)?;
    let provider_id = text_field_any(&parsed, &["provider", "providerId"])?.to_string();
    let action = parsed
        .get("action")
        .and_then(|value| value.as_str())
        .unwrap_or("cancel");
    let adapter = state.provider(&provider_id)?;
    let route = format!(
        "/v1/local-ai/operations/{operation_id}/cancel:{}",
        adapter.kind().id()
    );
    let key = reservation_key(&principal, &route, &header_key);
    let print = fingerprint(&route, &body);
    let reservation = match state.idempotency.reserve(&key, print) {
        Reservation::Replay { status: _, body } => return Ok(Json(body)),
        Reservation::Conflict(message) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_conflict",
                message,
            ))
        }
        Reservation::Reserved => IdempotencyGuard::new(&state.idempotency, key, print),
    };
    if action == "pause" {
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported_operation",
            format!("{provider_id} cannot pause a download; only cancel is supported"),
        ));
    }
    let result = state
        .bounded(async { adapter.cancel(&operation_id).await })
        .await?;
    let mut value = portal::receipt(
        &format!("cancel:{operation_id}"),
        "cancelled",
        Some(operation_id.clone()),
        format!("operation {operation_id} cancelled on {provider_id}"),
    );
    if let Some(object) = value.as_object_mut() {
        object.insert("provider".into(), json!(provider_id));
        object.insert("result".into(), result);
    }
    reservation.complete(200, value.clone());
    Ok(Json(value))
}

async fn assign_agent_model(
    State(state): State<RemoteState>,
    Path(agent_id): Path<String>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::LocalAiManage)?;
    let header_key = idempotency_key(request.headers())?;
    let body = axum::body::to_bytes(request.into_body(), state.limits.max_body_bytes)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "request body exceeds the configured limit",
            )
        })?;
    let parsed = parse_body(&body, &state.limits)?;
    let provider_id = text_field_any(&parsed, &["provider", "providerId"])?.to_string();
    let model = text_field_any(&parsed, &["model", "modelId"])?.to_string();
    let confirmed = bool_field_any(&parsed, &["confirm", "confirmed"]);
    let adapter = state.provider(&provider_id)?;
    let route = format!(
        "/v1/local-ai/agents/{agent_id}/model:{}",
        adapter.kind().id()
    );
    let key = reservation_key(&principal, &route, &header_key);
    let print = fingerprint(&route, &body);
    let reservation = match state.idempotency.reserve(&key, print) {
        Reservation::Replay { status: _, body } => return Ok((StatusCode::OK, Json(body))),
        Reservation::Conflict(message) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_conflict",
                message,
            ))
        }
        Reservation::Reserved => IdempotencyGuard::new(&state.idempotency, key, print),
    };

    let gpu = placement_gpu(&parsed);
    let snapshot = state
        .bounded(async { Ok::<_, GatewayError>(adapter.snapshot().await) })
        .await?;
    let record = snapshot.models.iter().find(|record| record.id == model);
    if record.is_none() {
        return Err(ApiError::not_found(format!(
            "model {model} is not advertised by {provider_id}"
        )));
    }
    let required_mib = record
        .and_then(|record| record.size_bytes)
        .map(|bytes| bytes / (1024 * 1024))
        .unwrap_or(0);
    let plan = state
        .bounded(async { Ok(state.telemetry.plan_vram(required_mib, gpu).await) })
        .await?;
    if !plan.fits {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "vram_oversubscription",
            plan.reason.clone(),
        )
        .with_extra(json!(plan)));
    }
    if !snapshot.capabilities.load {
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported_operation",
            format!("{provider_id} does not expose model load over HTTP"),
        ));
    }
    if !confirmed {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "confirmation_required",
            "set confirmed:true to move an agent onto a different model",
        ));
    }
    let result = state
        .bounded(async { adapter.load(&model, gpu).await })
        .await?;
    // Only report the routing as applied once it is actually stored.
    let assignment = AgentAssignment::new(
        agent_id.clone(),
        adapter.kind().id(),
        model.clone(),
        plan.target_gpu,
    );
    if let Err(error) = state.assignments.put(assignment.clone()) {
        state.audit.record(json!({
            "event": "assignment_persist_failed",
            "deviceId": principal.device_id,
            "agentId": agent_id,
            "model": model,
        }));
        return Err(ApiError::from(error));
    }
    let mut value = portal::receipt(
        &format!("assign:{agent_id}:{model}"),
        "completed",
        None,
        format!("agent {agent_id} assigned to {model} on {provider_id}"),
    );
    if let Some(object) = value.as_object_mut() {
        object.insert("agentId".into(), json!(agent_id));
        object.insert("provider".into(), json!(adapter.kind().id()));
        object.insert("model".into(), json!(model));
        object.insert("modelId".into(), json!(model));
        object.insert("gpu".into(), json!(plan.target_gpu));
        object.insert("vram".into(), json!(plan));
        object.insert("result".into(), result);
        object.insert("assignment".into(), json!(assignment));
        object.insert("applied".into(), json!(true));
    }
    reservation.complete(200, value.clone());
    Ok((StatusCode::OK, Json(value)))
}

async fn opencode_sessions(
    State(state): State<RemoteState>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::AgentsRead)?;
    let sessions = state.bounded(state.opencode.sessions()).await?;
    Ok(Json(portal::opencode_sessions(&sessions)))
}

async fn opencode_task(
    State(state): State<RemoteState>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::AgentsRun)?;
    let header_key = idempotency_key(request.headers())?;
    let body = axum::body::to_bytes(request.into_body(), state.limits.max_body_bytes)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "request body exceeds the configured limit",
            )
        })?;
    let parsed: OpenCodeTaskRequest = serde_json::from_slice(&body).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "workspace and prompt are required",
        )
    })?;
    let route = "/v1/agents/opencode/tasks";
    let key = reservation_key(&principal, route, &header_key);
    let print = fingerprint(route, &body);
    let reservation = match state.idempotency.reserve(&key, print) {
        Reservation::Replay { status, body } => return Ok((status_code(status), Json(body))),
        Reservation::Conflict(message) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_conflict",
                message,
            ))
        }
        Reservation::Reserved => IdempotencyGuard::new(&state.idempotency, key, print),
    };
    let result = state
        .bounded(async {
            let prepared = state.opencode.prepare_for_request(parsed)?;
            state.opencode.submit(prepared).await
        })
        .await?;
    let mut value = portal::receipt(
        "opencode:task:submit",
        "accepted",
        result
            .get("taskId")
            .and_then(|task| task.as_str())
            .map(str::to_string),
        result
            .get("taskId")
            .and_then(|task| task.as_str())
            .map(|task| format!("OpenCode task {task} queued"))
            .unwrap_or_else(|| "OpenCode task queued".to_string()),
    );
    if let Some(object) = value.as_object_mut() {
        object.insert("provider".into(), json!("opencode"));
        object.insert("payload".into(), result);
    }
    reservation.complete(202, value.clone());
    Ok((StatusCode::ACCEPTED, Json(value)))
}

async fn opencode_cancel(
    State(state): State<RemoteState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::AgentsRun)?;
    let header_key = idempotency_key(request.headers())?;
    let route = format!("/v1/agents/opencode/tasks/{task_id}/cancel");
    let key = reservation_key(&principal, &route, &header_key);
    let print = fingerprint(&route, b"");
    let reservation = match state.idempotency.reserve(&key, print) {
        Reservation::Replay { status: _, body } => return Ok(Json(body)),
        Reservation::Conflict(message) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_conflict",
                message,
            ))
        }
        Reservation::Reserved => IdempotencyGuard::new(&state.idempotency, key, print),
    };
    let result = state.bounded(state.opencode.cancel(&task_id)).await?;
    let mut value = portal::receipt(
        &format!("opencode:task:cancel:{task_id}"),
        "cancelled",
        Some(task_id.clone()),
        format!("OpenCode task {task_id} cancelled"),
    );
    if let Some(object) = value.as_object_mut() {
        object.insert("payload".into(), result);
    }
    reservation.complete(200, value.clone());
    Ok(Json(value))
}

async fn openbot_status(
    State(state): State<RemoteState>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::AgentsRead)?;
    let status = state.bounded(state.openbot.status()).await?;
    let opt_in = status
        .get("optIn")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    Ok(Json(portal::openbot_status(&status, opt_in)))
}

async fn openbot_task(
    State(state): State<RemoteState>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::AgentsRun)?;
    let header_key = idempotency_key(request.headers())?;
    let body = axum::body::to_bytes(request.into_body(), state.limits.max_body_bytes)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "request body exceeds the configured limit",
            )
        })?;
    let mut parsed: OpenBotTaskRequest = serde_json::from_slice(&body).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "text (or prompt) is required",
        )
    })?;
    let route = "/v1/agents/openbot/tasks";
    let key = reservation_key(&principal, route, &header_key);
    let print = fingerprint(route, &body);
    let reservation = match state.idempotency.reserve(&key, print) {
        Reservation::Replay { status, body } => return Ok((status_code(status), Json(body))),
        Reservation::Conflict(message) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "idempotency_conflict",
                message,
            ))
        }
        Reservation::Reserved => IdempotencyGuard::new(&state.idempotency, key, print),
    };
    if parsed.agent_id.trim().is_empty() {
        if let Some(default_agent) = &state.openbot_default_agent {
            parsed.agent_id = default_agent.clone();
        }
    }
    let prepared = state
        .openbot
        .prepare_for_request(parsed)
        .map_err(ApiError::from)?;
    let task_id = prepared.request_id.clone();
    let agent_id = prepared.agent_id.clone();
    let result = state.bounded(state.openbot.submit(prepared)).await?;
    let mut value = portal::receipt(
        "openbot:task:submit",
        "accepted",
        result
            .get("taskId")
            .and_then(|task| task.as_str())
            .map(str::to_string)
            .or(Some(task_id)),
        format!("OpenBot task queued for agent {agent_id}"),
    );
    if let Some(object) = value.as_object_mut() {
        object.insert("agentId".into(), json!(agent_id));
        object.insert("payload".into(), result);
    }
    reservation.complete(202, value.clone());
    Ok((StatusCode::ACCEPTED, Json(value)))
}

async fn openbot_task_status(
    State(state): State<RemoteState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    let principal = principal_of(&request)?;
    require(&principal, Scope::AgentsRead)?;
    let task = state.bounded(state.openbot.task(&task_id)).await?;
    Ok(Json(task))
}

/// Accept `gpu: 0` and the Portal's `gpuPlacement: {gpuIndices: [0]}`.
fn placement_gpu(body: &Value) -> Option<u32> {
    body.get("gpu")
        .and_then(|value| value.as_u64())
        .or_else(|| {
            body.get("gpuPlacement")
                .or_else(|| body.get("gpu_placement"))
                .and_then(|placement| {
                    placement
                        .get("gpuIndices")
                        .or_else(|| placement.get("gpu_indices"))
                })
                .and_then(|indices| indices.as_array())
                .and_then(|indices| indices.first())
                .and_then(|value| value.as_u64())
        })
        .map(|value| value as u32)
}

fn status_code(status: u16) -> StatusCode {
    StatusCode::from_u16(status).unwrap_or(StatusCode::OK)
}

// --- MCP --------------------------------------------------------------------

fn mcp_response(outcome: McpOutcome, accept_sse: bool, session_id: &str) -> Response {
    match outcome {
        McpOutcome::NoContent => {
            let mut response = StatusCode::ACCEPTED.into_response();
            if let Ok(value) = HeaderValue::from_str(session_id) {
                response.headers_mut().insert("mcp-session-id", value);
            }
            response
        }
        McpOutcome::Json(value) => {
            if accept_sse {
                let payload = serde_json::to_string(&value).unwrap_or_else(|_| "{}".into());
                let body = format!("event: message\ndata: {payload}\n\n");
                let mut response = (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
                    .into_response();
                if let Ok(value) = HeaderValue::from_str(session_id) {
                    response.headers_mut().insert("mcp-session-id", value);
                }
                response
            } else {
                let mut response = Json(value).into_response();
                if let Ok(value) = HeaderValue::from_str(session_id) {
                    response.headers_mut().insert("mcp-session-id", value);
                }
                response
            }
        }
    }
}

async fn mcp_endpoint(State(state): State<RemoteState>, request: Request) -> Response {
    let principal = match principal_of(&request) {
        Ok(principal) => principal,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require(&principal, Scope::McpInvoke) {
        return error.into_response();
    }
    let accept = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let accept_sse = accept.contains("text/event-stream");
    let is_json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.starts_with("application/json"))
        .unwrap_or(false);
    if !is_json {
        return ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "MCP requests must be application/json",
        )
        .into_response();
    }
    let session_id = request
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let body = match axum::body::to_bytes(request.into_body(), state.limits.max_body_bytes).await {
        Ok(body) => body,
        Err(_) => {
            return ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "request body exceeds the configured limit",
            )
            .into_response()
        }
    };
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            let body = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": "parse error" }
            });
            return (StatusCode::BAD_REQUEST, Json(body)).into_response();
        }
    };

    match mcp::handle_message(&state, &principal, &payload).await {
        Ok(outcome) => mcp_response(outcome, accept_sse, &session_id),
        Err((status, body)) => (status_code(status), Json(body)).into_response(),
    }
}

#[async_trait]
impl McpBackend for RemoteState {
    async fn local_ai_status(&self) -> Result<Value, GatewayError> {
        let snapshots = self.providers.snapshots().await;
        Ok(crate::providers::ProviderRegistry::summarize(&snapshots))
    }

    async fn providers(&self) -> Result<Value, GatewayError> {
        Ok(json!({ "providers": self.providers.snapshots().await }))
    }

    async fn telemetry(&self) -> Result<Value, GatewayError> {
        Ok(json!({ "telemetry": self.telemetry.snapshot().await }))
    }

    async fn unsloth_models(&self) -> Result<Value, GatewayError> {
        let adapter = self
            .providers
            .get("unsloth")
            .ok_or_else(|| GatewayError::NotFound)?;
        let snapshot = adapter.snapshot().await;
        Ok(json!({ "provider": "unsloth", "models": snapshot.models }))
    }

    async fn provider_operation(
        &self,
        provider: &str,
        operation: &str,
        model: &str,
    ) -> Result<Value, GatewayError> {
        let adapter = self
            .providers
            .get(provider)
            .ok_or_else(|| GatewayError::NotFound)?;
        match operation {
            "load" => adapter.load(model, None).await,
            "unload" => adapter.unload(model).await,
            "pull" => adapter.pull(model).await,
            other => Err(GatewayError::Unsupported(format!(
                "unknown operation {other}"
            ))),
        }
    }

    async fn opencode_sessions(&self) -> Result<Value, GatewayError> {
        self.opencode.sessions().await
    }

    async fn opencode_task(&self, workspace: &str, prompt: &str) -> Result<Value, GatewayError> {
        let request = OpenCodeTaskRequest {
            workspace: workspace.to_string(),
            prompt: prompt.to_string(),
            title: None,
            model: None,
            provider: None,
        };
        let prepared = self.opencode.prepare_for_request(request)?;
        self.opencode.submit(prepared).await
    }

    async fn openbot_status(&self) -> Result<Value, GatewayError> {
        self.openbot.status().await
    }

    async fn openbot_task(
        &self,
        agent_id: &str,
        text: &str,
        request_id: &str,
    ) -> Result<Value, GatewayError> {
        let request = OpenBotTaskRequest {
            agent_id: agent_id.to_string(),
            text: text.to_string(),
            request_id: request_id.to_string(),
            requires_approval: false,
            approval_confirmed: false,
        };
        let prepared = self.openbot.prepare_for_request(request)?;
        self.openbot.submit(prepared).await
    }
}

// --- Router -----------------------------------------------------------------

async fn health() -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "agent-link-v1",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

pub fn router(state: RemoteState) -> Router {
    let api = Router::new()
        .route("/v1/local-ai/status", get(local_ai_status))
        .route("/v1/local-ai/providers", get(local_ai_providers))
        .route("/v1/local-ai/telemetry", get(local_ai_telemetry))
        .route("/v1/local-ai/models/unsloth", get(unsloth_models))
        .route(
            "/v1/local-ai/providers/{provider}/models/load",
            post(provider_load),
        )
        .route(
            "/v1/local-ai/providers/{provider}/models/unload",
            post(provider_unload),
        )
        .route(
            "/v1/local-ai/providers/{provider}/models/pull",
            post(provider_pull),
        )
        .route(
            "/v1/local-ai/operations/{op_id}/cancel",
            post(cancel_operation),
        )
        .route(
            "/v1/local-ai/agents/{agent_id}/model",
            post(assign_agent_model),
        )
        .route("/v1/agents/opencode/sessions", get(opencode_sessions))
        .route("/v1/agents/opencode/tasks", post(opencode_task))
        .route(
            "/v1/agents/opencode/tasks/{task_id}/cancel",
            post(opencode_cancel),
        )
        .route("/v1/agents/openbot/status", get(openbot_status))
        .route("/v1/agents/openbot/tasks", post(openbot_task))
        .route(
            "/v1/agents/openbot/tasks/{task_id}",
            get(openbot_task_status),
        )
        .route("/v1/mcp", post(mcp_endpoint))
        .with_state(state.clone());
    // `/v1/health` is the only unauthenticated route: it carries no device,
    // host or model data and lets a tunnel probe tell "up" from "paused".
    Router::new()
        .route("/v1/health", get(health))
        .merge(api.layer(middleware::from_fn_with_state(state, authorize)))
}

/// Add service-owned routes to the remote API, such as device pairing.
///
/// The extra routes are merged outside the gateway authorization middleware;
/// each added route must enforce its own authentication and authorization.
pub fn router_with_routes(state: RemoteState, routes: Router) -> Router {
    router(state).merge(routes)
}

pub async fn serve_loopback(
    addr: std::net::SocketAddr,
    state: RemoteState,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), GatewayError> {
    if !addr.ip().is_loopback() {
        return Err(GatewayError::Forbidden(
            "the v1 API must bind to a loopback address".into(),
        ));
    }
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|error| GatewayError::Internal(format!("failed to bind {addr}: {error}")))?;
    serve_loopback_listener(listener, state, shutdown).await
}

/// Serve on an already-bound listener, so the caller can report the real port.
pub async fn serve_loopback_listener(
    listener: TcpListener,
    state: RemoteState,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), GatewayError> {
    serve_loopback_listener_with_routes(listener, state, Router::new(), shutdown).await
}

/// Serve the remote API and additional service routes on an already-bound listener.
pub async fn serve_loopback_listener_with_routes(
    listener: TcpListener,
    state: RemoteState,
    routes: Router,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), GatewayError> {
    if !listener
        .local_addr()
        .map(|addr| addr.ip().is_loopback())
        .unwrap_or(false)
    {
        return Err(GatewayError::Forbidden(
            "the v1 API must bind to a loopback address".into(),
        ));
    }
    let app = router_with_routes(state, routes);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = shutdown.wait_for(|stop| *stop).await;
    })
    .await
    .map_err(|error| GatewayError::Internal(format!("http server: {error}")))?;
    Ok(())
}
