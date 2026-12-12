//! Startup wiring for the authenticated remote v1 API.
//!
//! The hub owns the listener and the credentials; the gateway crate owns the
//! routes. Everything stays on `127.0.0.1` so a tunnel (Tailscale Funnel or
//! Cloudflare) can forward to it without opening a LAN port.
//!
//! Configuration is environment-driven so the hub stays secret-free on disk
//! (see `docs/REMOTE-GATEWAY-TRACKER.md` for the full list):
//!
//! - `AGENTLINK_V1_LISTEN` overrides the listener (default `127.0.0.1:<remote_port>`)
//! - `AGENTLINK_V1_KEY_FILE` owner key path (default `<state dir>/v1-api.key`)
//! - `AGENTLINK_OLLAMA_URL`, `AGENTLINK_LMSTUDIO_URL`, `AGENTLINK_UNSLOTH_URL`,
//!   `AGENTLINK_LLAMACPP_URL`, `AGENTLINK_LLAMACPP_KEY_FILE`
//! - `AGENTLINK_OPENCODE_URL`, `OPENCODE_SERVER_PASSWORD`
//! - `AGENTLINK_OPENBOT_BRIDGE_URL`, `AGENTLINK_OPENBOT_BRIDGE_TOKEN_FILE`,
//!   `AGENTLINK_OPENBOT_OPT_IN`, `AGENTLINK_OPENBOT_AGENT`

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentlink_core::Paths;
use agentlink_gateway::{
    AuditLog, ChainAuthenticator, HttpAuth, HttpOpenBot, HttpOpenCode, Limits, LlamaCppAdapter,
    LmStudioAdapter, LoopbackHttp, OllamaAdapter, OpenBotPolicy, OwnerKeyAuthenticator,
    ProviderRegistry, PythonProbe, RemoteState, Scope, ScopedAuthenticator, ScopedPrincipal,
    SystemTelemetry, UnslothAdapter,
};
use agentlink_pairing::{
    AuthError, DevicePairing, FileAudit, FileLog, PairingBuilder, PairingService,
};
use async_trait::async_trait;
use tokio::sync::watch;

/// Resolved settings for one hub run. No secret value is stored in `Debug`.
pub struct RemoteApiConfig {
    pub listen: std::net::SocketAddr,
    pub key_file: PathBuf,
    pub ollama_url: String,
    pub lmstudio_url: String,
    pub unsloth_url: String,
    pub llamacpp_url: String,
    pub llamacpp_key: Option<String>,
    pub opencode_url: String,
    pub opencode_password: Option<String>,
    pub openbot_url: String,
    pub openbot_token: Option<String>,
    pub openbot_opt_in: bool,
    pub openbot_agent: Option<String>,
    pub workspace_roots: Vec<PathBuf>,
    pub assignments_file: PathBuf,
    pub pairing_database: PathBuf,
}

fn env_or(name: &str, fallback: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

/// Directory the support bridge writes its record and keys into.
fn openbot_support_dir() -> PathBuf {
    std::env::var("OPENBOT_SUPPORT_DIR")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("APPDATA")
                .ok()
                .map(|appdata| PathBuf::from(appdata).join("OpenBotSupportBridge"))
        })
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Read the bridge's published origin and owner-only key.
///
/// The bridge writes `http-bridge.json` `{origin, pid, version}` when it
/// serves, so the hub does not have to guess a port.
pub fn discover_openbot(support_dir: &Path) -> (Option<String>, Option<String>) {
    let origin = std::fs::read_to_string(support_dir.join("http-bridge.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("origin")
                .and_then(|origin| origin.as_str())
                .map(str::to_string)
        })
        .filter(|origin| origin.starts_with("http://127.0.0.1:"));
    let token = read_secret_file(&support_dir.join("http-bridge.key"));
    (origin, token)
}

fn read_secret_file(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn default_listen(remote_port: u16) -> String {
    format!("127.0.0.1:{remote_port}")
}

pub fn from_env(paths: &Paths, remote_port: u16, allowed_roots: &[String]) -> RemoteApiConfig {
    let listen = env_or("AGENTLINK_V1_LISTEN", &default_listen(remote_port));
    let listen = listen
        .parse()
        .unwrap_or_else(|_| std::net::SocketAddr::from(([127, 0, 0, 1], remote_port)));

    let key_file = std::env::var("AGENTLINK_V1_KEY_FILE")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.state_dir.join("v1-api.key"));

    let llamacpp_key = std::env::var("AGENTLINK_LLAMACPP_KEY_FILE")
        .ok()
        .and_then(|path| read_secret_file(Path::new(&path)))
        .or_else(|| {
            std::env::var("AGENTLINK_LLAMACPP_KEY")
                .ok()
                .filter(|value| !value.is_empty())
        });

    let opencode_password = std::env::var("OPENCODE_SERVER_PASSWORD")
        .ok()
        .filter(|value| !value.is_empty());

    let (discovered_origin, discovered_token) = discover_openbot(&openbot_support_dir());
    let openbot_token = std::env::var("AGENTLINK_OPENBOT_BRIDGE_TOKEN_FILE")
        .ok()
        .and_then(|path| read_secret_file(Path::new(&path)))
        .or(discovered_token);

    let workspace_roots = if allowed_roots.is_empty() {
        std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .map(PathBuf::from)
            .into_iter()
            .collect()
    } else {
        allowed_roots.iter().map(PathBuf::from).collect()
    };

    RemoteApiConfig {
        listen,
        key_file,
        assignments_file: std::env::var("AGENTLINK_ASSIGNMENTS_FILE")
            .ok()
            .map(PathBuf::from)
            .unwrap_or_else(|| paths.state_dir.join("assignments.json")),
        pairing_database: paths.state_db.clone(),
        ollama_url: env_or("AGENTLINK_OLLAMA_URL", "http://127.0.0.1:11434"),
        lmstudio_url: env_or("AGENTLINK_LMSTUDIO_URL", "http://127.0.0.1:1234"),
        unsloth_url: env_or("AGENTLINK_UNSLOTH_URL", "http://127.0.0.1:8888"),
        llamacpp_url: env_or("AGENTLINK_LLAMACPP_URL", "http://127.0.0.1:8787"),
        llamacpp_key,
        opencode_url: env_or("AGENTLINK_OPENCODE_URL", "http://127.0.0.1:4096"),
        opencode_password,
        openbot_url: std::env::var("AGENTLINK_OPENBOT_BRIDGE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or(discovered_origin)
            .unwrap_or_else(|| "http://127.0.0.1:8788".to_string()),
        openbot_token,
        openbot_opt_in: matches!(
            std::env::var("AGENTLINK_OPENBOT_OPT_IN").as_deref(),
            Ok("1") | Ok("true") | Ok("yes")
        ),
        openbot_agent: std::env::var("AGENTLINK_OPENBOT_AGENT")
            .ok()
            .filter(|value| !value.trim().is_empty()),
        workspace_roots,
    }
}

/// What started, for one redacted log line.
pub struct Started {
    pub listen: std::net::SocketAddr,
    pub key_file: PathBuf,
    pub task: tokio::task::JoinHandle<()>,
}

/// Build the state and serve the v1 API until `shutdown` fires.
pub async fn start(
    config: RemoteApiConfig,
    log_dir: &Path,
    shutdown: watch::Receiver<bool>,
) -> Result<Started, String> {
    if !config.listen.ip().is_loopback() {
        return Err(format!(
            "refusing non-loopback listener {}; the v1 API stays on 127.0.0.1",
            config.listen
        ));
    }
    let pairing = PairingBuilder::sqlite(config.pairing_database.clone())
        .audit(Arc::new(FileAudit::in_dir(log_dir)))
        .log(Arc::new(FileLog::in_dir(log_dir)))
        .build()
        .map_err(|error| format!("pairing store: {error}"))?;
    start_inner(config, pairing, log_dir, shutdown).await
}

#[cfg(test)]
#[allow(dead_code)] // The startup integration test includes this module separately.
pub async fn start_with_pairing(
    config: RemoteApiConfig,
    pairing: PairingService,
    log_dir: &Path,
    shutdown: watch::Receiver<bool>,
) -> Result<Started, String> {
    start_inner(config, pairing, log_dir, shutdown).await
}

async fn start_inner(
    config: RemoteApiConfig,
    pairing: PairingService,
    log_dir: &Path,
    shutdown: watch::Receiver<bool>,
) -> Result<Started, String> {
    if !config.listen.ip().is_loopback() {
        return Err(format!(
            "refusing non-loopback listener {}; the v1 API stays on 127.0.0.1",
            config.listen
        ));
    }
    let owner = OwnerKeyAuthenticator::load_or_create(&config.key_file)
        .map_err(|error| format!("owner key: {error}"))?;
    let auth = ChainAuthenticator::new(vec![
        Arc::new(owner),
        Arc::new(PairingAuthenticator::new(pairing.clone())),
    ]);

    let http: Arc<dyn agentlink_gateway::HttpTransport> = Arc::new(LoopbackHttp);
    let providers = ProviderRegistry::new(vec![
        Arc::new(OllamaAdapter::new(http.clone(), config.ollama_url.clone())),
        Arc::new(LmStudioAdapter::new(
            http.clone(),
            config.lmstudio_url.clone(),
        )),
        Arc::new(UnslothAdapter::new(
            http.clone(),
            Arc::new(PythonProbe),
            config.unsloth_url.clone(),
        )),
        Arc::new({
            let adapter = LlamaCppAdapter::new(http.clone(), config.llamacpp_url.clone());
            match config.llamacpp_key.clone() {
                Some(key) => adapter.with_api_key(key),
                None => adapter,
            }
        }),
    ]);

    let opencode_auth = config
        .opencode_password
        .clone()
        .map(|password| HttpAuth::basic("opencode", password))
        .unwrap_or(HttpAuth::None);
    let opencode = HttpOpenCode::new(
        http.clone(),
        config.opencode_url.clone(),
        config.workspace_roots.clone(),
        256 * 1024,
    )
    .with_auth(opencode_auth);

    let openbot = HttpOpenBot::new(
        http,
        config.openbot_url.clone(),
        config.openbot_token.clone().unwrap_or_default(),
        OpenBotPolicy {
            opt_in: config.openbot_opt_in,
            max_text_bytes: 24_000,
            default_agent: config.openbot_agent.clone(),
        },
    );

    let assignment_store: Arc<dyn agentlink_gateway::AssignmentStore> =
        match agentlink_gateway::FileAssignmentStore::open(&config.assignments_file) {
            Ok(store) => Arc::new(store),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    path = %config.assignments_file.display(),
                    "assignment store unavailable; routing changes will not persist"
                );
                Arc::new(agentlink_gateway::MemoryAssignmentStore::new())
            }
        };

    let mut state = RemoteState::new(
        Arc::new(auth),
        Arc::new(providers),
        Arc::new(SystemTelemetry::host_defaults()),
        Arc::new(opencode),
        Arc::new(openbot),
        AuditLog::new(log_dir),
        Limits::default(),
    );
    state = state.with_assignment_store(assignment_store);
    if let Some(agent) = &config.openbot_agent {
        state = state.with_openbot_default_agent(agent.clone());
    }

    let key_file = config.key_file.clone();
    let pairing_routes = agentlink_pairing::router(pairing);
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .map_err(|error| format!("failed to bind {}: {error}", config.listen))?;
    let listen = listener
        .local_addr()
        .map_err(|error| format!("listener address: {error}"))?;
    let task = tokio::spawn(async move {
        if let Err(error) = agentlink_gateway::serve_v1_listener_with_routes(
            listener,
            state,
            pairing_routes,
            shutdown,
        )
        .await
        {
            tracing::error!(error = %error, listen = %listen, "v1 API stopped");
        }
    });

    tracing::info!(
        %listen,
        key = %key_file.display(),
        opencode = %config.opencode_url,
        llamacpp = %config.llamacpp_url,
        openbot = %config.openbot_url,
        "v1 API started"
    );
    Ok(Started {
        listen,
        key_file,
        task,
    })
}

/// Authenticates persisted paired-device tokens for the scoped remote API.
struct PairingAuthenticator {
    service: PairingService,
}

impl PairingAuthenticator {
    fn new(service: PairingService) -> Self {
        Self { service }
    }
}

#[async_trait]
impl ScopedAuthenticator for PairingAuthenticator {
    async fn authenticate_scoped(
        &self,
        token: &str,
    ) -> Result<ScopedPrincipal, agentlink_gateway::GatewayError> {
        if token.is_empty() || token.len() > 512 {
            return Err(agentlink_gateway::GatewayError::Unauthorized);
        }
        let service = self.service.clone();
        let token = token.to_owned();
        let device = tokio::task::spawn_blocking(move || service.authenticate(&token))
            .await
            .map_err(|_| {
                agentlink_gateway::GatewayError::Internal(
                    "paired-device authentication worker stopped".into(),
                )
            })?
            .map_err(|error| match error {
                AuthError::Store(_) => agentlink_gateway::GatewayError::Internal(
                    "paired-device credential store unavailable".into(),
                ),
                AuthError::Missing
                | AuthError::Invalid
                | AuthError::Expired
                | AuthError::Revoked => agentlink_gateway::GatewayError::Unauthorized,
            })?;
        Ok(ScopedPrincipal::new(
            device.device_id.clone(),
            device.device_id,
            Scope::ALL,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentlink_pairing::protocol_shim::{DeviceInfo, RedeemRequest};
    use agentlink_pairing::{FixedPairingCode, PairingBuilder};
    use std::net::IpAddr;

    #[tokio::test]
    async fn paired_tokens_authenticate_and_revocation_takes_effect() {
        let service = PairingBuilder::memory()
            .entropy(Arc::new(FixedPairingCode {
                code: "A".repeat(27),
            }))
            .build()
            .unwrap();
        let issued = service.issue_code().unwrap();
        let redeemed = service
            .redeem(
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                RedeemRequest {
                    hcode: issued.code,
                    device: DeviceInfo {
                        name: "Test phone".into(),
                        install_id: None,
                        device_id: None,
                        platform: Some("android".into()),
                        app_version: Some("test".into()),
                    },
                },
            )
            .unwrap();
        let auth = PairingAuthenticator::new(service.clone());

        let principal = auth.authenticate_scoped(&redeemed.token).await.unwrap();
        assert_eq!(principal.device_id, redeemed.device_id);
        assert_eq!(principal.token_id, redeemed.device_id);
        assert_eq!(principal.scopes.len(), Scope::ALL.len());
        for scope in Scope::ALL {
            assert!(principal.has(scope), "{}", scope.as_str());
        }

        service.revoke(&redeemed.device_id, "test").unwrap();
        assert!(matches!(
            auth.authenticate_scoped(&redeemed.token).await,
            Err(agentlink_gateway::GatewayError::Unauthorized)
        ));
    }

    #[tokio::test]
    async fn paired_auth_rejects_oversized_tokens_without_store_access() {
        let service = PairingBuilder::memory().build().unwrap();
        let auth = PairingAuthenticator::new(service);
        assert!(matches!(
            auth.authenticate_scoped(&"x".repeat(513)).await,
            Err(agentlink_gateway::GatewayError::Unauthorized)
        ));
    }
}
