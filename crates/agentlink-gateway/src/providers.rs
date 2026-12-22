//! Local AI provider adapters: Ollama, LM Studio, Unsloth and llama.cpp.
//!
//! Each provider is a first-class adapter with its own honest capability set.
//! Nothing here downloads weights by itself, restarts an existing server, or
//! pretends one runtime behaves like another: an unsupported operation returns
//! [`GatewayError::Unsupported`].
//!
//! All traffic goes through [`HttpTransport`], which only permits
//! `http://127.0.0.1:<port>` and enforces timeouts and byte caps.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value};

use crate::error::GatewayError;
use crate::http_client::{HttpRequest, HttpTransport};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    Ollama,
    LmStudio,
    Unsloth,
    LlamaCpp,
}

impl ProviderKind {
    pub const ALL: [ProviderKind; 4] = [
        ProviderKind::Ollama,
        ProviderKind::LmStudio,
        ProviderKind::Unsloth,
        ProviderKind::LlamaCpp,
    ];

    pub fn id(self) -> &'static str {
        match self {
            ProviderKind::Ollama => "ollama",
            ProviderKind::LmStudio => "lmstudio",
            ProviderKind::Unsloth => "unsloth",
            ProviderKind::LlamaCpp => "llamacpp",
        }
    }

    pub fn default_endpoint(self) -> &'static str {
        match self {
            ProviderKind::Ollama => "http://127.0.0.1:11434",
            ProviderKind::LmStudio => "http://127.0.0.1:1234",
            ProviderKind::Unsloth => "http://127.0.0.1:8888",
            // The host's llama-server listens on 8787 (verified on this machine).
            ProviderKind::LlamaCpp => "http://127.0.0.1:8787",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        ProviderKind::ALL
            .into_iter()
            .find(|kind| kind.id() == value)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Capabilities {
    pub list_models: bool,
    pub load: bool,
    pub unload: bool,
    pub pull: bool,
    pub cancel: bool,
    pub native_inference: bool,
    pub gpu_telemetry: bool,
    /// The gateway exposes a tool-calling surface for this provider.
    pub tool_calling: bool,
    /// The gateway can set a model's context length at load time.
    pub context_config: bool,
    /// The gateway can split one model across several GPUs.
    pub multi_gpu_split: bool,
    /// The provider serves GGUF weights (llama.cpp family).
    pub gguf_source: bool,
}

impl Capabilities {
    fn read_only() -> Self {
        Self {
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
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelRecord {
    pub id: String,
    pub provider: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    pub loaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderSnapshot {
    pub id: &'static str,
    pub endpoint: String,
    pub available: bool,
    pub detail: String,
    pub capabilities: Capabilities,
    pub models: Vec<ModelRecord>,
    pub notes: Vec<String>,
    pub truncated: bool,
}

impl ProviderSnapshot {
    fn unavailable(
        kind: ProviderKind,
        endpoint: &str,
        capabilities: Capabilities,
        detail: impl Into<String>,
        notes: Vec<String>,
    ) -> Self {
        Self {
            id: kind.id(),
            endpoint: redact_endpoint(endpoint),
            available: false,
            detail: detail.into(),
            capabilities,
            models: Vec::new(),
            notes,
            truncated: false,
        }
    }
}

/// Endpoints are loopback only, so there is no credential to leak; keep the
/// shape stable and never echo a token that a caller put in the URL.
pub fn redact_endpoint(endpoint: &str) -> String {
    match endpoint.split_once('@') {
        Some((scheme, _)) => format!("{scheme}@[redacted]"),
        None => endpoint.to_string(),
    }
}

#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn endpoint(&self) -> &str;
    fn capabilities(&self) -> Capabilities;

    async fn snapshot(&self) -> ProviderSnapshot;

    async fn load(&self, _model: &str, _gpu: Option<u32>) -> Result<Value, GatewayError> {
        Err(GatewayError::Unsupported(format!(
            "{} does not expose model load over HTTP in this gateway",
            self.kind().id()
        )))
    }

    async fn unload(&self, _model: &str) -> Result<Value, GatewayError> {
        Err(GatewayError::Unsupported(format!(
            "{} does not expose model unload over HTTP in this gateway",
            self.kind().id()
        )))
    }

    async fn pull(&self, _model: &str) -> Result<Value, GatewayError> {
        Err(GatewayError::Unsupported(format!(
            "{} does not expose model pull over HTTP in this gateway",
            self.kind().id()
        )))
    }

    async fn cancel(&self, _operation_id: &str) -> Result<Value, GatewayError> {
        Err(GatewayError::Unsupported(format!(
            "{} has no cancellable operation channel in this gateway",
            self.kind().id()
        )))
    }
}

fn build_url(endpoint: &str, path: &str) -> String {
    format!("{}{}", endpoint.trim_end_matches('/'), path)
}

fn u64_field(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(|item| item.as_u64())
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|item| item.as_str())
        .map(|item| item.to_string())
}

fn bool_field(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(|item| item.as_bool())
}

// --- Ollama -----------------------------------------------------------------

pub struct OllamaAdapter {
    http: Arc<dyn HttpTransport>,
    endpoint: String,
}

impl OllamaAdapter {
    pub fn new(http: Arc<dyn HttpTransport>, endpoint: impl Into<String>) -> Self {
        Self {
            http,
            endpoint: endpoint.into(),
        }
    }

    fn capabilities() -> Capabilities {
        Capabilities {
            list_models: true,
            load: true,
            unload: true,
            pull: true,
            cancel: false,
            native_inference: true,
            gpu_telemetry: false,
            // Ollama can chat with tools, but this gateway exposes no
            // tool-calling route, so the capability stays false here.
            tool_calling: false,
            context_config: false,
            multi_gpu_split: false,
            gguf_source: true,
        }
    }
}

#[async_trait]
impl ProviderAdapter for OllamaAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Ollama
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn capabilities(&self) -> Capabilities {
        Self::capabilities()
    }

    async fn snapshot(&self) -> ProviderSnapshot {
        let capabilities = Self::capabilities();
        let tags = match self
            .http
            .send(HttpRequest::get(build_url(&self.endpoint, "/api/tags")))
            .await
        {
            Ok(response) if response.is_success() => response,
            Ok(response) => {
                return ProviderSnapshot::unavailable(
                    ProviderKind::Ollama,
                    &self.endpoint,
                    capabilities,
                    format!("GET /api/tags returned HTTP {}", response.status),
                    vec!["Existing Ollama server is never restarted by the gateway.".into()],
                );
            }
            Err(err) => {
                return ProviderSnapshot::unavailable(
                    ProviderKind::Ollama,
                    &self.endpoint,
                    capabilities,
                    err.to_string(),
                    vec!["Start Ollama; the gateway only talks to the running server.".into()],
                );
            }
        };

        let mut models = Vec::new();
        if let Ok(value) = tags.json() {
            for item in value
                .get("models")
                .and_then(|item| item.as_array())
                .into_iter()
                .flatten()
            {
                let Some(name) = string_field(item, "name").or_else(|| string_field(item, "model"))
                else {
                    continue;
                };
                let details = item.get("details").cloned().unwrap_or(Value::Null);
                models.push(ModelRecord {
                    id: name,
                    provider: ProviderKind::Ollama.id(),
                    size_bytes: u64_field(item, "size"),
                    quantization: string_field(&details, "quantization_level"),
                    context_length: None,
                    loaded: false,
                    gpu: None,
                });
            }
        }

        if let Ok(response) = self
            .http
            .send(HttpRequest::get(build_url(&self.endpoint, "/api/ps")))
            .await
        {
            if response.is_success() {
                if let Ok(value) = response.json() {
                    for item in value
                        .get("models")
                        .and_then(|item| item.as_array())
                        .into_iter()
                        .flatten()
                    {
                        let Some(name) =
                            string_field(item, "name").or_else(|| string_field(item, "model"))
                        else {
                            continue;
                        };
                        if let Some(model) = models.iter_mut().find(|model| model.id == name) {
                            model.loaded = true;
                        } else {
                            models.push(ModelRecord {
                                id: name,
                                provider: ProviderKind::Ollama.id(),
                                size_bytes: u64_field(item, "size"),
                                quantization: None,
                                context_length: None,
                                loaded: true,
                                gpu: None,
                            });
                        }
                    }
                }
            }
        }

        ProviderSnapshot {
            id: ProviderKind::Ollama.id(),
            endpoint: redact_endpoint(&self.endpoint),
            available: true,
            detail: "Ollama HTTP API reachable".into(),
            capabilities,
            models,
            notes: vec![
                "Pull is streamed as one bounded response; the running server is not restarted."
                    .into(),
            ],
            truncated: false,
        }
    }

    async fn load(&self, model: &str, _gpu: Option<u32>) -> Result<Value, GatewayError> {
        let request = HttpRequest::post_json(
            build_url(&self.endpoint, "/api/generate"),
            json!({ "model": model, "prompt": "", "stream": false, "keep_alive": "10m" }),
        )
        .with_timeout(Duration::from_secs(120));
        bounded_json(self.http.as_ref(), request, Some("load")).await
    }

    async fn unload(&self, model: &str) -> Result<Value, GatewayError> {
        let request = HttpRequest::post_json(
            build_url(&self.endpoint, "/api/generate"),
            json!({ "model": model, "prompt": "", "stream": false, "keep_alive": 0 }),
        );
        bounded_json(self.http.as_ref(), request, Some("unload")).await
    }

    async fn pull(&self, model: &str) -> Result<Value, GatewayError> {
        let request = HttpRequest::post_json(
            build_url(&self.endpoint, "/api/pull"),
            json!({ "name": model, "stream": false }),
        )
        .with_timeout(Duration::from_secs(600))
        .with_max_bytes(512 * 1024);
        bounded_json(self.http.as_ref(), request, Some("pull")).await
    }
}

// --- LM Studio --------------------------------------------------------------

pub struct LmStudioAdapter {
    http: Arc<dyn HttpTransport>,
    endpoint: String,
}

impl LmStudioAdapter {
    pub fn new(http: Arc<dyn HttpTransport>, endpoint: impl Into<String>) -> Self {
        Self {
            http,
            endpoint: endpoint.into(),
        }
    }
}

#[async_trait]
impl ProviderAdapter for LmStudioAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::LmStudio
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::read_only()
    }

    async fn snapshot(&self) -> ProviderSnapshot {
        let capabilities = Capabilities::read_only();
        let notes = vec![
            "LM Studio serves the OpenAI-compatible API only; model load, unload and download \
             stay in the LM Studio app or `lms` CLI."
                .into(),
            "Availability reflects the OpenAI-compatible endpoint, not HTTP parity with Ollama."
                .into(),
        ];
        match self
            .http
            .send(HttpRequest::get(build_url(&self.endpoint, "/v1/models")))
            .await
        {
            Ok(response) if response.is_success() => {
                let mut models = Vec::new();
                if let Ok(value) = response.json() {
                    for item in value
                        .get("data")
                        .and_then(|item| item.as_array())
                        .into_iter()
                        .flatten()
                    {
                        let Some(id) = string_field(item, "id") else {
                            continue;
                        };
                        models.push(ModelRecord {
                            id,
                            provider: ProviderKind::LmStudio.id(),
                            size_bytes: None,
                            quantization: None,
                            context_length: u64_field(item, "max_context_length"),
                            loaded: true,
                            gpu: None,
                        });
                    }
                }
                ProviderSnapshot {
                    id: ProviderKind::LmStudio.id(),
                    endpoint: redact_endpoint(&self.endpoint),
                    available: true,
                    detail: "OpenAI-compatible endpoint reachable".into(),
                    capabilities,
                    models,
                    notes,
                    truncated: false,
                }
            }
            Ok(response) => ProviderSnapshot::unavailable(
                ProviderKind::LmStudio,
                &self.endpoint,
                capabilities,
                format!("GET /v1/models returned HTTP {}", response.status),
                notes,
            ),
            Err(err) => ProviderSnapshot::unavailable(
                ProviderKind::LmStudio,
                &self.endpoint,
                capabilities,
                err.to_string(),
                notes,
            ),
        }
    }
}

// --- Unsloth ----------------------------------------------------------------

/// Probes for a native Unsloth Python install. Kept behind a trait so tests do
/// not need a Python runtime.
#[async_trait]
pub trait CapabilityProbe: Send + Sync {
    async fn has_python_module(&self, module: &str) -> bool;
}

#[derive(Debug, Default, Clone)]
pub struct PythonProbe;

#[async_trait]
impl CapabilityProbe for PythonProbe {
    async fn has_python_module(&self, module: &str) -> bool {
        let program = if cfg!(windows) { "python" } else { "python3" };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::process::Command::new(program)
                .args(["-c", &format!("import {module}")])
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await;
        matches!(result, Ok(Ok(output)) if output.status.success())
    }
}

pub struct UnslothAdapter {
    http: Arc<dyn HttpTransport>,
    probe: Arc<dyn CapabilityProbe>,
    endpoint: String,
}

impl UnslothAdapter {
    pub fn new(
        http: Arc<dyn HttpTransport>,
        probe: Arc<dyn CapabilityProbe>,
        endpoint: impl Into<String>,
    ) -> Self {
        Self {
            http,
            probe,
            endpoint: endpoint.into(),
        }
    }
}

#[async_trait]
impl ProviderAdapter for UnslothAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Unsloth
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn capabilities(&self) -> Capabilities {
        // Unsloth is not an Ollama-compatible server: model load, unload and
        // pull are unsupported unless a Studio endpoint adds them.
        Capabilities {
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
        }
    }

    async fn snapshot(&self) -> ProviderSnapshot {
        let capabilities = self.capabilities();
        let python_native = self.probe.has_python_module("unsloth").await;
        let mut notes = vec![
            "Unsloth is an independent provider: FastLanguageModel runs in-process, not through \
             an Ollama-compatible server."
                .into(),
            "Model load, unload and pull are not exposed over HTTP by this gateway.".into(),
        ];
        notes.push(if python_native {
            "Native Unsloth Python package detected on this host.".into()
        } else {
            "No native Unsloth Python package detected on this host.".into()
        });

        match self
            .http
            .send(HttpRequest::get(build_url(&self.endpoint, "/v1/models")))
            .await
        {
            Ok(response) if response.is_success() => {
                let mut models = Vec::new();
                if let Ok(value) = response.json() {
                    for item in value
                        .get("data")
                        .and_then(|item| item.as_array())
                        .into_iter()
                        .flatten()
                    {
                        let Some(id) = string_field(item, "id") else {
                            continue;
                        };
                        models.push(ModelRecord {
                            id,
                            provider: ProviderKind::Unsloth.id(),
                            size_bytes: None,
                            // Unsloth Studio reports the quantization as `quant`
                            // on its OpenAI-compatible model list; older Studio
                            // builds used `quantization`.
                            quantization: string_field(item, "quant")
                                .or_else(|| string_field(item, "quantization")),
                            context_length: u64_field(item, "context_length"),
                            loaded: bool_field(item, "loaded").unwrap_or(false),
                            gpu: None,
                        });
                    }
                }
                ProviderSnapshot {
                    id: ProviderKind::Unsloth.id(),
                    endpoint: redact_endpoint(&self.endpoint),
                    available: true,
                    detail: "Unsloth Studio/OpenAI-compatible endpoint reachable".into(),
                    capabilities,
                    models,
                    notes,
                    truncated: false,
                }
            }
            Ok(response) => ProviderSnapshot::unavailable(
                ProviderKind::Unsloth,
                &self.endpoint,
                capabilities,
                format!("GET /v1/models returned HTTP {}", response.status),
                notes,
            ),
            Err(err) => ProviderSnapshot::unavailable(
                ProviderKind::Unsloth,
                &self.endpoint,
                capabilities,
                err.to_string(),
                notes,
            ),
        }
    }
}

// --- llama.cpp --------------------------------------------------------------

pub struct LlamaCppAdapter {
    http: Arc<dyn HttpTransport>,
    endpoint: String,
    api_key: Option<String>,
}

impl LlamaCppAdapter {
    pub fn new(http: Arc<dyn HttpTransport>, endpoint: impl Into<String>) -> Self {
        Self {
            http,
            endpoint: endpoint.into(),
            api_key: None,
        }
    }

    /// llama-server is started with `--api-key-file`, so `/health` is open and
    /// `/v1/models` needs the bearer key. The key stays in memory.
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        let key = api_key.into();
        self.api_key = if key.is_empty() { None } else { Some(key) };
        self
    }

    fn authorized(&self, request: HttpRequest) -> HttpRequest {
        match &self.api_key {
            Some(key) => request.with_bearer(key),
            None => request,
        }
    }
}

#[async_trait]
impl ProviderAdapter for LlamaCppAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::LlamaCpp
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::read_only()
    }

    async fn snapshot(&self) -> ProviderSnapshot {
        let capabilities = self.capabilities();
        let notes = vec![
            "llama-server owns model loading through its command line; the gateway does not \
             restart or reconfigure a running server."
                .into(),
        ];
        let health = self
            .http
            .send(HttpRequest::get(build_url(&self.endpoint, "/health")))
            .await;
        let available = matches!(&health, Ok(response) if response.is_success());
        if !available {
            let detail = match health {
                Ok(response) => format!("GET /health returned HTTP {}", response.status),
                Err(err) => err.to_string(),
            };
            return ProviderSnapshot::unavailable(
                ProviderKind::LlamaCpp,
                &self.endpoint,
                capabilities,
                detail,
                notes,
            );
        }

        let mut models = Vec::new();
        if let Ok(response) = self
            .http
            .send(self.authorized(HttpRequest::get(build_url(&self.endpoint, "/v1/models"))))
            .await
        {
            if response.is_success() {
                if let Ok(value) = response.json() {
                    for item in value
                        .get("data")
                        .and_then(|item| item.as_array())
                        .into_iter()
                        .flatten()
                    {
                        let Some(id) = string_field(item, "id") else {
                            continue;
                        };
                        models.push(ModelRecord {
                            id,
                            provider: ProviderKind::LlamaCpp.id(),
                            size_bytes: None,
                            quantization: None,
                            context_length: None,
                            loaded: true,
                            gpu: None,
                        });
                    }
                }
            }
        }

        ProviderSnapshot {
            id: ProviderKind::LlamaCpp.id(),
            endpoint: redact_endpoint(&self.endpoint),
            available: true,
            detail: "llama-server health endpoint reachable".into(),
            capabilities,
            models,
            notes,
            truncated: false,
        }
    }
}

async fn bounded_json(
    http: &dyn HttpTransport,
    request: HttpRequest,
    action: Option<&str>,
) -> Result<Value, GatewayError> {
    let response = http.send(request).await?;
    let label = action.unwrap_or("request");
    if !response.is_success() {
        return Err(GatewayError::Unavailable(format!(
            "{label} returned HTTP {}",
            response.status
        )));
    }
    let mut value = response.json()?;
    if let Some(object) = value.as_object_mut() {
        object.insert("action".into(), json!(label));
    }
    Ok(value)
}

// --- Registry ---------------------------------------------------------------

pub struct ProviderRegistry {
    adapters: Vec<Arc<dyn ProviderAdapter>>,
}

impl ProviderRegistry {
    pub fn new(adapters: Vec<Arc<dyn ProviderAdapter>>) -> Self {
        Self { adapters }
    }

    /// Windows/host defaults. Nothing is contacted until a request arrives.
    pub fn host_defaults(http: Arc<dyn HttpTransport>) -> Self {
        Self::host_defaults_with(http, None)
    }

    /// Host defaults with an explicit llama.cpp bearer key.
    pub fn host_defaults_with(http: Arc<dyn HttpTransport>, llamacpp_key: Option<String>) -> Self {
        Self::new(vec![
            Arc::new(OllamaAdapter::new(
                http.clone(),
                ProviderKind::Ollama.default_endpoint(),
            )),
            Arc::new(LmStudioAdapter::new(
                http.clone(),
                ProviderKind::LmStudio.default_endpoint(),
            )),
            Arc::new(UnslothAdapter::new(
                http.clone(),
                Arc::new(PythonProbe),
                ProviderKind::Unsloth.default_endpoint(),
            )),
            Arc::new(match llamacpp_key {
                Some(key) => LlamaCppAdapter::new(http, ProviderKind::LlamaCpp.default_endpoint())
                    .with_api_key(key),
                None => LlamaCppAdapter::new(http, ProviderKind::LlamaCpp.default_endpoint()),
            }),
        ])
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn ProviderAdapter>> {
        self.adapters
            .iter()
            .find(|adapter| adapter.kind().id() == id)
            .cloned()
    }

    pub fn all(&self) -> &[Arc<dyn ProviderAdapter>] {
        &self.adapters
    }

    pub fn summarize(snapshots: &[ProviderSnapshot]) -> Value {
        let available: Vec<&str> = snapshots
            .iter()
            .filter(|snapshot| snapshot.available)
            .map(|snapshot| snapshot.id)
            .collect();
        let models: usize = snapshots.iter().map(|snapshot| snapshot.models.len()).sum();
        json!({
            "ok": true,
            "providers": { "available": available, "count": snapshots.len() },
            "models": models,
        })
    }

    /// Probe every provider concurrently so one slow runtime cannot delay the
    /// whole status view.
    pub async fn snapshots(&self) -> Vec<ProviderSnapshot> {
        let probes = self
            .adapters
            .iter()
            .map(|adapter| adapter.snapshot())
            .collect::<Vec<_>>();
        futures::future::join_all(probes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::GatewayError;
    use std::collections::HashMap;

    #[derive(Default)]
    struct StubHttp {
        responses: HashMap<String, (u16, Value)>,
    }

    impl StubHttp {
        fn with(mut self, url: &str, status: u16, body: Value) -> Self {
            self.responses.insert(url.to_string(), (status, body));
            self
        }
    }

    #[async_trait]
    impl HttpTransport for StubHttp {
        async fn send(
            &self,
            request: HttpRequest,
        ) -> Result<crate::http_client::HttpResponse, GatewayError> {
            match self.responses.get(&request.url) {
                Some((status, body)) => Ok(crate::http_client::HttpResponse {
                    status: *status,
                    content_type: Some("application/json".into()),
                    body: serde_json::to_vec(body).unwrap(),
                }),
                None => Err(GatewayError::Unavailable("connection refused".into())),
            }
        }
    }

    struct FalseProbe;

    #[async_trait]
    impl CapabilityProbe for FalseProbe {
        async fn has_python_module(&self, _module: &str) -> bool {
            false
        }
    }

    fn ollama() -> OllamaAdapter {
        let http = Arc::new(
            StubHttp::default()
                .with(
                    "http://127.0.0.1:11434/api/tags",
                    200,
                    json!({"models": [{"name": "llama3.1:8b", "size": 4_920_000_000u64,
                        "details": {"quantization_level": "Q4_K_M"}}]}),
                )
                .with(
                    "http://127.0.0.1:11434/api/ps",
                    200,
                    json!({"models": [{"name": "llama3.1:8b", "size": 4_920_000_000u64}]}),
                ),
        );
        OllamaAdapter::new(http, "http://127.0.0.1:11434")
    }

    #[tokio::test]
    async fn ollama_reports_installed_and_loaded_models() {
        let snapshot = ollama().snapshot().await;
        assert!(snapshot.available);
        assert_eq!(snapshot.models.len(), 1);
        assert!(snapshot.models[0].loaded);
        assert_eq!(snapshot.models[0].quantization.as_deref(), Some("Q4_K_M"));
        assert!(snapshot.capabilities.load);
    }

    #[tokio::test]
    async fn unavailable_provider_is_reported_not_fabricated() {
        let adapter = LlamaCppAdapter::new(Arc::new(StubHttp::default()), "http://127.0.0.1:8080");
        let snapshot = adapter.snapshot().await;
        assert!(!snapshot.available);
        assert!(snapshot.models.is_empty());
        assert!(snapshot.detail.contains("connection refused"));
    }

    #[tokio::test]
    async fn lm_studio_and_unsloth_are_not_ollama_parity() {
        let lm = LmStudioAdapter::new(
            Arc::new(StubHttp::default().with(
                "http://127.0.0.1:1234/v1/models",
                200,
                json!({"data": [{"id": "qwen2.5-7b-instruct"}]}),
            )),
            "http://127.0.0.1:1234",
        );
        let snapshot = lm.snapshot().await;
        assert!(snapshot.available);
        assert_eq!(snapshot.models.len(), 1);
        assert!(!snapshot.capabilities.load);
        assert!(!snapshot.capabilities.pull);
        assert!(matches!(
            snapshot_unsupported(&lm).await,
            Err(GatewayError::Unsupported(_))
        ));

        let unsloth = UnslothAdapter::new(
            Arc::new(StubHttp::default()),
            Arc::new(FalseProbe),
            "http://127.0.0.1:8888",
        );
        let snapshot = unsloth.snapshot().await;
        assert!(!snapshot.available);
        assert!(!snapshot.capabilities.load);
        assert!(snapshot
            .notes
            .iter()
            .any(|note| note.contains("No native Unsloth Python package")));
    }

    #[tokio::test]
    async fn unsloth_parses_studio_loaded_state_and_quant() {
        let unsloth = UnslothAdapter::new(
            Arc::new(StubHttp::default().with(
                "http://127.0.0.1:8888/v1/models",
                200,
                json!({
                    "object": "list",
                    "data": [
                        {
                            "id": "unsloth/Qwen3.5-4B-MTP-GGUF",
                            "quant": "UD-Q4_K_XL",
                            "context_length": 262144,
                            "loaded": false
                        },
                        {
                            "id": "Muse Glimer/Muse-Glimmer-1.5-30B-Uncensored-Q8_0",
                            "context_length": 123648,
                            "loaded": true
                        }
                    ]
                }),
            )),
            Arc::new(FalseProbe),
            "http://127.0.0.1:8888",
        );
        let snapshot = unsloth.snapshot().await;
        assert!(snapshot.available);
        assert_eq!(snapshot.models.len(), 2);
        assert!(!snapshot.models[0].loaded);
        assert_eq!(
            snapshot.models[0].quantization.as_deref(),
            Some("UD-Q4_K_XL")
        );
        assert_eq!(snapshot.models[0].context_length, Some(262144));
        assert!(snapshot.models[1].loaded);
        assert_eq!(snapshot.models[1].quantization, None);
    }

    async fn snapshot_unsupported(adapter: &dyn ProviderAdapter) -> Result<Value, GatewayError> {
        adapter.load("some-model", None).await
    }

    #[tokio::test]
    async fn registry_resolves_each_provider_once() {
        let registry = ProviderRegistry::host_defaults(Arc::new(StubHttp::default()));
        assert_eq!(registry.all().len(), 4);
        for kind in ProviderKind::ALL {
            assert!(registry.get(kind.id()).is_some(), "{}", kind.id());
        }
        assert!(registry.get("ollama ").is_none());
        assert!(registry.get("vllm").is_none());
    }
}
