//! Agent adapters: OpenCode and OpenBot.
//!
//! Both adapters are loopback-only, bounded, and workspace-confined. OpenCode
//! task submission canonicalizes the requested workspace and refuses anything
//! outside the configured roots, so a caller cannot use `..` to escape.
//! OpenBot keeps its opt-in and local approval boundaries: the gateway never
//! answers a permission prompt and never dispatches without opt-in.

use std::path::{Component, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::GatewayError;
use crate::http_client::{HttpAuth, HttpRequest, HttpTransport};

fn build_url(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

pub fn validate_identifier(value: &str, what: &str) -> Result<(), GatewayError> {
    let ok = !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if ok {
        Ok(())
    } else {
        Err(GatewayError::BadRequest(format!("invalid {what}")))
    }
}

/// Reject a requested workspace that is outside `roots`, contains a parent
/// traversal, or is not a real directory.
pub fn resolve_workspace(roots: &[PathBuf], requested: &str) -> Result<PathBuf, GatewayError> {
    if requested.is_empty() || requested.len() > 1024 {
        return Err(GatewayError::BadRequest("invalid workspace".into()));
    }
    if requested.contains('\0') || requested.contains('\n') || requested.contains('\r') {
        return Err(GatewayError::BadRequest("invalid workspace".into()));
    }
    // Reject parent traversal regardless of separator, so a Windows-style
    // `\..\` (backslash) and a Unix-style `..` are both denied before any
    // canonicalisation. `Path::components` below only recognises the native
    // separator, so this closes the cross-separator gap on non-Windows builds.
    if requested.split(['/', '\\']).any(|part| part == "..") {
        return Err(GatewayError::Forbidden(
            "workspace path traversal is not allowed".into(),
        ));
    }
    let candidate = PathBuf::from(requested);
    if candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(GatewayError::Forbidden(
            "workspace path traversal is not allowed".into(),
        ));
    }
    let canonical = candidate
        .canonicalize()
        .map_err(|_| GatewayError::BadRequest("workspace does not exist".into()))?;
    if !canonical.is_dir() {
        return Err(GatewayError::BadRequest(
            "workspace is not a directory".into(),
        ));
    }
    for root in roots {
        let root_canonical = match root.canonicalize() {
            Ok(path) => path,
            Err(_) => continue,
        };
        if canonical.starts_with(&root_canonical) {
            return Ok(canonical);
        }
    }
    Err(GatewayError::Forbidden(
        "workspace is outside the allowed roots".into(),
    ))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OpenCodeTaskRequest {
    /// The Portal sends `workingDirectory`; the gateway's own clients use `workspace`.
    #[serde(alias = "workingDirectory")]
    pub workspace: String,
    pub prompt: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, alias = "modelId")]
    pub model: Option<String>,
    /// Required with `model` when the caller pins the session model.
    #[serde(default, alias = "providerId")]
    pub provider: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpenCodeTask {
    pub workspace: PathBuf,
    pub prompt: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
}

#[async_trait]
pub trait OpenCodeApi: Send + Sync {
    /// Validate and canonicalize a request before any network call.
    fn prepare_for_request(
        &self,
        request: OpenCodeTaskRequest,
    ) -> Result<OpenCodeTask, GatewayError>;

    async fn sessions(&self) -> Result<Value, GatewayError>;
    async fn submit(&self, task: OpenCodeTask) -> Result<Value, GatewayError>;
    async fn cancel(&self, task_id: &str) -> Result<Value, GatewayError>;
}

pub struct HttpOpenCode {
    http: Arc<dyn HttpTransport>,
    base: String,
    roots: Vec<PathBuf>,
    max_prompt_bytes: usize,
    auth: HttpAuth,
}

impl HttpOpenCode {
    pub fn new(
        http: Arc<dyn HttpTransport>,
        base: impl Into<String>,
        roots: Vec<PathBuf>,
        max_prompt_bytes: usize,
    ) -> Self {
        Self {
            http,
            base: base.into(),
            roots,
            max_prompt_bytes,
            auth: HttpAuth::None,
        }
    }

    /// Attach the OpenCode server credential (HTTP Basic, user `opencode`).
    pub fn with_auth(mut self, auth: HttpAuth) -> Self {
        self.auth = auth;
        self
    }

    pub fn prepare(&self, request: OpenCodeTaskRequest) -> Result<OpenCodeTask, GatewayError> {
        if request.prompt.trim().is_empty() {
            return Err(GatewayError::BadRequest("prompt must not be empty".into()));
        }
        if request.prompt.len() > self.max_prompt_bytes {
            return Err(GatewayError::TooLarge(
                "prompt exceeds the configured limit".into(),
            ));
        }
        let workspace = resolve_workspace(&self.roots, &request.workspace)?;
        if let Some(model) = &request.model {
            if model.trim().is_empty()
                || model.len() > 200
                || model.contains('\n')
                || model.contains('\r')
                || model.contains('\0')
            {
                return Err(GatewayError::BadRequest("invalid model".into()));
            }
        }
        // OpenCode needs a provider for a pinned model; refuse half a pair
        // rather than silently ignoring the model.
        match (&request.model, &request.provider) {
            (Some(_), None) => {
                return Err(GatewayError::BadRequest(
                    "provider is required when modelId is set".into(),
                ))
            }
            (None, Some(_)) => {
                return Err(GatewayError::BadRequest(
                    "modelId is required when provider is set".into(),
                ))
            }
            (Some(_), Some(provider))
                if provider.is_empty()
                    || provider.len() > 128
                    || !provider.chars().all(|ch| {
                        ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/')
                    }) =>
            {
                return Err(GatewayError::BadRequest("invalid provider".into()))
            }
            _ => {}
        }
        Ok(OpenCodeTask {
            workspace,
            prompt: request.prompt,
            title: request.title,
            model: request.model,
            provider: request.provider,
        })
    }
}

#[async_trait]
impl OpenCodeApi for HttpOpenCode {
    fn prepare_for_request(
        &self,
        request: OpenCodeTaskRequest,
    ) -> Result<OpenCodeTask, GatewayError> {
        self.prepare(request)
    }

    async fn sessions(&self) -> Result<Value, GatewayError> {
        let response = self
            .http
            .send(HttpRequest::get(build_url(&self.base, "/api/session")).with_auth(&self.auth))
            .await?;
        if !response.is_success() {
            return Err(GatewayError::Unavailable(format!(
                "openCode session list returned HTTP {}",
                response.status
            )));
        }
        // Return the upstream document unchanged; the v1 layer normalizes it
        // into the Portal's `{sessions: [...]}` shape.
        response.json()
    }

    async fn submit(&self, task: OpenCodeTask) -> Result<Value, GatewayError> {
        let mut create_body = json!({
            "title": task.title.clone().unwrap_or_else(|| "Agent Link task".into()),
            "location": { "directory": task.workspace.to_string_lossy().to_string() },
        });
        if let (Some(model), Some(provider)) = (&task.model, &task.provider) {
            // The v2 create-session schema takes the model as
            // `{ id, providerID }`; the prompt endpoint has no model field.
            if let Some(object) = create_body.as_object_mut() {
                object.insert(
                    "model".into(),
                    json!({ "id": model, "providerID": provider }),
                );
            }
        }
        let created = self
            .http
            .send(
                HttpRequest::post_json(build_url(&self.base, "/api/session"), create_body)
                    .with_auth(&self.auth),
            )
            .await?;
        if !created.is_success() {
            return Err(GatewayError::Unavailable(format!(
                "openCode session create returned HTTP {}",
                created.status
            )));
        }
        let created_value = created.json()?;
        let session_id = created_value
            .get("id")
            .or_else(|| created_value.get("data").and_then(|data| data.get("id")))
            .and_then(|value| value.as_str())
            .ok_or_else(|| GatewayError::Unavailable("openCode returned no session id".into()))?
            .to_string();
        validate_identifier(&session_id, "session id")?;

        // The v2 prompt endpoint takes a plain `text` field. The session's
        // model is chosen on the session (or by the caller's OpenCode config);
        // a model id is recorded on the response rather than guessed into an
        // unknown request shape.
        let message = json!({ "text": task.prompt });
        let sent = self
            .http
            .send(
                HttpRequest::post_json(
                    build_url(&self.base, &format!("/api/session/{session_id}/prompt")),
                    message,
                )
                .with_auth(&self.auth),
            )
            .await?;
        if !sent.is_success() {
            return Err(GatewayError::Unavailable(format!(
                "openCode message returned HTTP {}",
                sent.status
            )));
        }
        let sent_value = sent.json()?;
        Ok(json!({
            "taskId": session_id,
            "workspace": task.workspace.to_string_lossy(),
            "model": task.model,
            "result": sent_value,
        }))
    }

    async fn cancel(&self, task_id: &str) -> Result<Value, GatewayError> {
        validate_identifier(task_id, "task id")?;
        let response = self
            .http
            .send(
                HttpRequest::post_json(
                    build_url(&self.base, &format!("/api/session/{task_id}/interrupt")),
                    json!({}),
                )
                .with_auth(&self.auth),
            )
            .await?;
        if !response.is_success() {
            return Err(GatewayError::Unavailable(format!(
                "openCode abort returned HTTP {}",
                response.status
            )));
        }
        Ok(json!({ "taskId": task_id, "cancelled": true }))
    }
}

/// OpenBot task request as the phone sends it.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OpenBotTaskRequest {
    #[serde(default, alias = "agentId")]
    pub agent_id: String,
    #[serde(alias = "prompt")]
    pub text: String,
    #[serde(default, alias = "requestId")]
    pub request_id: String,
    #[serde(default)]
    pub requires_approval: bool,
    #[serde(default)]
    pub approval_confirmed: bool,
}

#[derive(Debug, Clone)]
pub struct OpenBotTask {
    pub agent_id: String,
    pub text: String,
    pub request_id: String,
}

#[async_trait]
pub trait OpenBotApi: Send + Sync {
    /// Enforce opt-in and the local approval boundary before any network call.
    fn prepare_for_request(&self, request: OpenBotTaskRequest)
        -> Result<OpenBotTask, GatewayError>;

    async fn status(&self) -> Result<Value, GatewayError>;
    async fn submit(&self, task: OpenBotTask) -> Result<Value, GatewayError>;
    async fn task(&self, task_id: &str) -> Result<Value, GatewayError>;
    async fn cancel(&self, task_id: &str) -> Result<Value, GatewayError>;
}

pub struct HttpOpenBot {
    http: Arc<dyn HttpTransport>,
    base: String,
    token: String,
    opts: OpenBotPolicy,
}

#[derive(Debug, Clone)]
pub struct OpenBotPolicy {
    pub opt_in: bool,
    pub max_text_bytes: usize,
    /// Agent that receives a task when the caller does not name one.
    pub default_agent: Option<String>,
}

impl HttpOpenBot {
    pub fn new(
        http: Arc<dyn HttpTransport>,
        base: impl Into<String>,
        token: impl Into<String>,
        policy: OpenBotPolicy,
    ) -> Self {
        Self {
            http,
            base: base.into(),
            token: token.into(),
            opts: policy,
        }
    }

    fn authorized(&self, request: HttpRequest) -> HttpRequest {
        // The bridge token is attached here and never logged or returned.
        request.with_bearer(&self.token)
    }

    async fn send(
        &self,
        request: HttpRequest,
    ) -> Result<crate::http_client::HttpResponse, GatewayError> {
        let request = self.authorized(request);
        self.http.send(request).await
    }

    pub fn prepare(&self, request: OpenBotTaskRequest) -> Result<OpenBotTask, GatewayError> {
        if !self.opts.opt_in {
            return Err(GatewayError::Forbidden(
                "local scripts opt-in is required before dispatching OpenBot tasks".into(),
            ));
        }
        let agent_id = if request.agent_id.trim().is_empty() {
            self.opts
                .default_agent
                .clone()
                .ok_or_else(|| GatewayError::BadRequest("agent_id is required".into()))?
        } else {
            request.agent_id.clone()
        };
        validate_identifier(&agent_id, "agent id")?;
        let request_id = if request.request_id.trim().is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            request.request_id.clone()
        };
        validate_identifier(&request_id, "request id")?;
        if request.text.trim().is_empty() {
            return Err(GatewayError::BadRequest("text must not be empty".into()));
        }
        if request.text.len() > self.opts.max_text_bytes {
            return Err(GatewayError::TooLarge(
                "text exceeds the configured limit".into(),
            ));
        }
        if request.requires_approval && !request.approval_confirmed {
            return Err(GatewayError::Forbidden(
                "local OpenBot approval is required and cannot be answered by the gateway".into(),
            ));
        }
        Ok(OpenBotTask {
            agent_id,
            text: request.text,
            request_id,
        })
    }
}

#[async_trait]
impl OpenBotApi for HttpOpenBot {
    fn prepare_for_request(
        &self,
        request: OpenBotTaskRequest,
    ) -> Result<OpenBotTask, GatewayError> {
        self.prepare(request)
    }

    async fn status(&self) -> Result<Value, GatewayError> {
        let response = self
            .send(HttpRequest::get(build_url(&self.base, "/v1/status")))
            .await?;
        if !response.is_success() {
            return Err(GatewayError::Unavailable(format!(
                "openBot bridge status returned HTTP {}",
                response.status
            )));
        }
        let mut value = response.json()?;
        if let Some(object) = value.as_object_mut() {
            object.insert("optIn".into(), json!(self.opts.opt_in));
            object.insert("approvalBypassAllowed".into(), json!(false));
        }
        Ok(value)
    }

    async fn submit(&self, task: OpenBotTask) -> Result<Value, GatewayError> {
        let request = HttpRequest::post_json(
            build_url(&self.base, "/v1/tasks"),
            json!({
                "agentId": task.agent_id,
                "text": task.text,
                "requestId": task.request_id,
            }),
        );
        let response = self.send(request).await?;
        if !response.is_success() {
            return Err(GatewayError::Unavailable(format!(
                "openBot bridge task returned HTTP {}",
                response.status
            )));
        }
        let mut value = response.json()?;
        if let Some(object) = value.as_object_mut() {
            object.insert("approvalBypassAllowed".into(), json!(false));
        }
        Ok(value)
    }

    async fn task(&self, task_id: &str) -> Result<Value, GatewayError> {
        validate_identifier(task_id, "task id")?;
        let response = self
            .send(HttpRequest::get(build_url(
                &self.base,
                &format!("/v1/tasks/{task_id}"),
            )))
            .await?;
        if response.status == 404 {
            return Err(GatewayError::NotFound);
        }
        if !response.is_success() {
            return Err(GatewayError::Unavailable(format!(
                "openBot bridge task read returned HTTP {}",
                response.status
            )));
        }
        response.json()
    }

    async fn cancel(&self, task_id: &str) -> Result<Value, GatewayError> {
        validate_identifier(task_id, "task id")?;
        let response = self
            .send(HttpRequest::post_json(
                build_url(&self.base, &format!("/v1/tasks/{task_id}/cancel")),
                json!({}),
            ))
            .await?;
        if response.status == 404 {
            return Err(GatewayError::NotFound);
        }
        if !response.is_success() {
            return Err(GatewayError::Unavailable(format!(
                "openBot bridge cancel returned HTTP {}",
                response.status
            )));
        }
        response.json()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_client::HttpResponse;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct Stub {
        calls: Mutex<Vec<String>>,
        responses: HashMap<String, (u16, Value)>,
    }

    impl Stub {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                responses: HashMap::new(),
            }
        }

        fn with(mut self, url: &str, status: u16, body: Value) -> Self {
            self.responses.insert(url.to_string(), (status, body));
            self
        }
    }

    #[async_trait]
    impl HttpTransport for Stub {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, GatewayError> {
            self.calls.lock().unwrap().push(request.url.clone());
            match self.responses.get(&request.url) {
                Some((status, body)) => Ok(HttpResponse {
                    status: *status,
                    content_type: Some("application/json".into()),
                    body: serde_json::to_vec(body).unwrap(),
                }),
                None => Ok(HttpResponse {
                    status: 200,
                    content_type: Some("application/json".into()),
                    body: b"[{\"id\":\"ses_1\"}]".to_vec(),
                }),
            }
        }
    }

    fn temp_root(name: &str) -> PathBuf {
        let dir = agentlink_scratch::private_scratch_root()
            .join(format!("agentlink-agents-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("apps")).unwrap();
        dir
    }

    #[test]
    fn workspace_confines_to_allowed_roots() {
        let root = temp_root("workspace");
        let inside = root.join("apps");
        assert!(resolve_workspace(std::slice::from_ref(&root), &inside.to_string_lossy()).is_ok());
        let escape = root.join("..").join("..");
        assert!(matches!(
            resolve_workspace(std::slice::from_ref(&root), &escape.to_string_lossy()),
            Err(GatewayError::Forbidden(_))
        ));
        assert!(matches!(
            resolve_workspace(std::slice::from_ref(&inside), &root.to_string_lossy()),
            Err(GatewayError::Forbidden(_))
        ));
        assert!(matches!(
            resolve_workspace(std::slice::from_ref(&root), "relative/../escape"),
            Err(GatewayError::Forbidden(_))
        ));
        // Cross-separator traversal: a backslash `..` must be rejected even on
        // platforms where backslash is not the native separator.
        assert!(matches!(
            resolve_workspace(std::slice::from_ref(&root), r"C:\foo\..\..\bar"),
            Err(GatewayError::Forbidden(_))
        ));
        assert!(matches!(
            resolve_workspace(std::slice::from_ref(&root), ""),
            Err(GatewayError::BadRequest(_))
        ));
        assert!(matches!(
            resolve_workspace(std::slice::from_ref(&root), "\\nonexistent-dir-xyz"),
            Err(GatewayError::BadRequest(_))
        ));
    }

    #[tokio::test]
    async fn opencode_submit_rejects_traversal_before_any_request() {
        let root = temp_root("opencode");
        let stub = Arc::new(Stub::new());
        let api = HttpOpenCode::new(
            stub.clone(),
            "http://127.0.0.1:4096",
            vec![root.clone()],
            4096,
        );
        let request = OpenCodeTaskRequest {
            workspace: root.join("..").join("..").to_string_lossy().into_owned(),
            prompt: "hello".into(),
            title: None,
            model: None,
            provider: None,
        };
        assert!(matches!(
            api.prepare(request),
            Err(GatewayError::Forbidden(_))
        ));
        assert!(stub.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn opencode_submit_creates_session_then_sends_prompt() {
        let root = temp_root("opencode-ok");
        let stub = Arc::new(Stub::new().with(
            "http://127.0.0.1:4096/api/session",
            200,
            json!({"data": {"id": "ses_42"}}),
        ));
        let api = HttpOpenCode::new(
            stub.clone(),
            "http://127.0.0.1:4096",
            vec![root.clone()],
            4096,
        );
        let task = api
            .prepare(OpenCodeTaskRequest {
                workspace: root.to_string_lossy().to_string(),
                prompt: "Review the diff".into(),
                title: Some("t".into()),
                model: Some("qwen".into()),
                provider: Some("lmstudio".into()),
            })
            .unwrap();
        let result = api.submit(task).await.unwrap();
        assert_eq!(result["taskId"], "ses_42");
        let calls = stub.calls.lock().unwrap().clone();
        assert_eq!(calls[0], "http://127.0.0.1:4096/api/session");
        assert_eq!(calls[1], "http://127.0.0.1:4096/api/session/ses_42/prompt");
    }

    #[derive(Default)]
    struct RecordingHttp {
        bodies: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl HttpTransport for RecordingHttp {
        async fn send(
            &self,
            request: HttpRequest,
        ) -> Result<crate::http_client::HttpResponse, GatewayError> {
            if let Some(body) = &request.body {
                self.bodies.lock().unwrap().push((
                    request.url.clone(),
                    serde_json::from_slice(body).unwrap_or(Value::Null),
                ));
            }
            Ok(crate::http_client::HttpResponse {
                status: 200,
                content_type: Some("application/json".into()),
                body: serde_json::to_vec(&json!({"data": {"id": "ses_9"}})).unwrap(),
            })
        }
    }

    #[tokio::test]
    async fn opencode_sends_a_pinned_model_on_session_create() {
        let root = temp_root("opencode-model");
        let http = Arc::new(RecordingHttp::default());
        let api = HttpOpenCode::new(
            http.clone(),
            "http://127.0.0.1:4096",
            vec![root.clone()],
            4096,
        );
        let task = api
            .prepare(OpenCodeTaskRequest {
                workspace: root.to_string_lossy().to_string(),
                prompt: "Use the pinned model".into(),
                title: None,
                model: Some("qwen3.8-27b".into()),
                provider: Some("lmstudio".into()),
            })
            .unwrap();
        api.submit(task).await.unwrap();
        let bodies = http.bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        assert_eq!(
            bodies[0].1["model"],
            json!({"id": "qwen3.8-27b", "providerID": "lmstudio"})
        );
        // The prompt endpoint has no model field; only text is sent.
        assert_eq!(bodies[1].1, json!({"text": "Use the pinned model"}));
    }

    #[tokio::test]
    async fn opencode_refuses_half_a_model_selection() {
        let root = temp_root("opencode-half-model");
        let api = HttpOpenCode::new(
            Arc::new(RecordingHttp::default()),
            "http://127.0.0.1:4096",
            vec![root.clone()],
            4096,
        );
        let base = |model: Option<&str>, provider: Option<&str>| OpenCodeTaskRequest {
            workspace: root.to_string_lossy().to_string(),
            prompt: "work".into(),
            title: None,
            model: model.map(str::to_string),
            provider: provider.map(str::to_string),
        };
        assert!(matches!(
            api.prepare(base(Some("qwen"), None)),
            Err(GatewayError::BadRequest(_))
        ));
        assert!(matches!(
            api.prepare(base(None, Some("lmstudio"))),
            Err(GatewayError::BadRequest(_))
        ));
        assert!(api.prepare(base(Some("qwen"), Some("lmstudio"))).is_ok());
    }

    #[tokio::test]
    async fn opencode_cancel_rejects_bad_ids() {
        let api = HttpOpenCode::new(
            Arc::new(Stub::new()),
            "http://127.0.0.1:4096",
            vec![temp_root("cancel")],
            4096,
        );
        assert!(matches!(
            api.cancel("../etc").await,
            Err(GatewayError::BadRequest(_))
        ));
        assert!(api.cancel("ses_42").await.is_ok());
    }

    #[tokio::test]
    async fn openbot_requires_opt_in_and_local_approval() {
        let stub = Arc::new(Stub::new());
        let policy = OpenBotPolicy {
            opt_in: false,
            max_text_bytes: 4096,
            default_agent: None,
        };
        let api = HttpOpenBot::new(
            stub.clone(),
            "http://127.0.0.1:8788",
            "bridge-token",
            policy,
        );
        let request = OpenBotTaskRequest {
            agent_id: "admin".into(),
            text: "do work".into(),
            request_id: "req-1".into(),
            requires_approval: false,
            approval_confirmed: false,
        };
        assert!(matches!(
            api.prepare(request.clone()),
            Err(GatewayError::Forbidden(_))
        ));
        assert!(stub.calls.lock().unwrap().is_empty());

        let enabled = HttpOpenBot::new(
            stub.clone(),
            "http://127.0.0.1:8788",
            "bridge-token",
            OpenBotPolicy {
                opt_in: true,
                max_text_bytes: 4096,
                default_agent: None,
            },
        );
        let mut risky = request.clone();
        risky.requires_approval = true;
        assert!(matches!(
            enabled.prepare(risky),
            Err(GatewayError::Forbidden(_))
        ));
        assert!(enabled.prepare(request).is_ok());
    }

    #[tokio::test]
    async fn openbot_submit_and_cancel_use_the_bridge_contract() {
        let stub = Arc::new(
            Stub::new()
                .with("http://127.0.0.1:8788/v1/status", 200, json!({"ok": true}))
                .with(
                    "http://127.0.0.1:8788/v1/tasks",
                    202,
                    json!({"taskId": "req-1", "status": "queued"}),
                )
                .with(
                    "http://127.0.0.1:8788/v1/tasks/req-1",
                    200,
                    json!({"taskId": "req-1", "status": "running"}),
                ),
        );
        let api = HttpOpenBot::new(
            stub.clone(),
            "http://127.0.0.1:8788",
            "bridge-token",
            OpenBotPolicy {
                opt_in: true,
                max_text_bytes: 4096,
                default_agent: None,
            },
        );
        let task = api
            .prepare(OpenBotTaskRequest {
                agent_id: "admin".into(),
                text: "check logs".into(),
                request_id: "req-1".into(),
                requires_approval: false,
                approval_confirmed: false,
            })
            .unwrap();
        let submitted = api.submit(task).await.unwrap();
        assert_eq!(submitted["approvalBypassAllowed"], false);
        let read = api.task("req-1").await.unwrap();
        assert_eq!(read["status"], "running");
        assert!(matches!(
            api.task("../secret").await,
            Err(GatewayError::BadRequest(_))
        ));
    }

    #[test]
    fn opencode_request_accepts_provider_id_alias_and_rejects_blank_or_control_models() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let stub = Arc::new(Stub::new());
        let api = HttpOpenCode::new(stub, "http://127.0.0.1:4096", vec![root.clone()], 4096);

        let parsed: OpenCodeTaskRequest = serde_json::from_value(json!({
            "workingDirectory": root,
            "prompt": "check status",
            "modelId": "qwen3:8b",
            "providerId": "lmstudio"
        }))
        .unwrap();
        let prepared = api.prepare(parsed).unwrap();
        assert_eq!(prepared.model.as_deref(), Some("qwen3:8b"));
        assert_eq!(prepared.provider.as_deref(), Some("lmstudio"));

        for bad_model in ["", "   ", "qwen\rbad", "qwen\nbad", "qwen\0bad"] {
            let err = api.prepare(OpenCodeTaskRequest {
                workspace: root.to_string_lossy().into_owned(),
                prompt: "check".into(),
                title: None,
                model: Some(bad_model.into()),
                provider: Some("lmstudio".into()),
            });
            assert!(
                matches!(err, Err(GatewayError::BadRequest(_))),
                "expected 400 for model {bad_model:?}, got {err:?}"
            );
        }

        for bad_provider in ["", "   ", "lm\rstudio", "lm\0studio"] {
            let err = api.prepare(OpenCodeTaskRequest {
                workspace: root.to_string_lossy().into_owned(),
                prompt: "check".into(),
                title: None,
                model: Some("qwen3:8b".into()),
                provider: Some(bad_provider.into()),
            });
            assert!(
                matches!(err, Err(GatewayError::BadRequest(_))),
                "expected 400 for provider {bad_provider:?}, got {err:?}"
            );
        }
    }
}
