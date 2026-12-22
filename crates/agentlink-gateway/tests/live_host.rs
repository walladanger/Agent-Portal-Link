//! Live host integration: read-only probes against the real local services.
//!
//! Ignored by default so CI stays deterministic. Run on the GPU workstation:
//!
//! ```text
//! OPENCODE_SERVER_PASSWORD=<from the user environment> \
//! AGENTLINK_LLAMACPP_KEY_FILE=<llama-server --api-key-file> \
//!   cargo test -p agentlink-gateway --test live_host -- --ignored --nocapture
//! ```
//!
//! Nothing is written upstream, no model is loaded or unloaded, and no secret is
//! printed: the test only reports counts and availability.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agentlink_gateway::{
    AuditLog, ChainAuthenticator, HttpAuth, HttpOpenBot, HttpOpenCode, HttpRequest, HttpTransport,
    LlamaCppAdapter, LmStudioAdapter, LoopbackHttp, OllamaAdapter, OpenBotPolicy,
    OwnerKeyAuthenticator, ProviderRegistry, PythonProbe, RemoteState, SystemTelemetry,
    UnslothAdapter,
};
use tokio::sync::watch;

const OWNER_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn env_or(name: &str, fallback: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

async fn get(base: &str, path: &str) -> (u16, serde_json::Value) {
    let request = HttpRequest::get(format!("{base}{path}"))
        .with_bearer(OWNER_KEY)
        .with_timeout(Duration::from_secs(20));
    match LoopbackHttp.send(request).await {
        Ok(response) => {
            let body = serde_json::from_slice(&response.body).unwrap_or(serde_json::Value::Null);
            (response.status, body)
        }
        Err(error) => (0, serde_json::json!({ "transport": error.to_string() })),
    }
}

#[tokio::test]
#[ignore = "requires the live GPU host services"]
async fn live_local_ai_and_agent_adapters_report_real_state() {
    let http: Arc<dyn HttpTransport> = Arc::new(LoopbackHttp);
    let llamacpp_key = std::env::var("AGENTLINK_LLAMACPP_KEY_FILE")
        .ok()
        .and_then(|path| std::fs::read_to_string(PathBuf::from(path)).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    let mut llama = LlamaCppAdapter::new(
        http.clone(),
        env_or("AGENTLINK_LLAMACPP_URL", "http://127.0.0.1:8787"),
    );
    if let Some(key) = llamacpp_key.clone() {
        llama = llama.with_api_key(key);
    }
    let providers = ProviderRegistry::new(vec![
        Arc::new(OllamaAdapter::new(
            http.clone(),
            env_or("AGENTLINK_OLLAMA_URL", "http://127.0.0.1:11434"),
        )),
        Arc::new(LmStudioAdapter::new(
            http.clone(),
            env_or("AGENTLINK_LMSTUDIO_URL", "http://127.0.0.1:1234"),
        )),
        Arc::new(UnslothAdapter::new(
            http.clone(),
            Arc::new(PythonProbe),
            env_or("AGENTLINK_UNSLOTH_URL", "http://127.0.0.1:8888"),
        )),
        Arc::new(llama),
    ]);

    let opencode_auth = std::env::var("OPENCODE_SERVER_PASSWORD")
        .ok()
        .filter(|value| !value.is_empty())
        .map(|password| HttpAuth::basic("opencode", password))
        .unwrap_or(HttpAuth::None);
    let opencode = HttpOpenCode::new(
        http.clone(),
        env_or("AGENTLINK_OPENCODE_URL", "http://127.0.0.1:4096"),
        vec![PathBuf::from(env_or(
            "USERPROFILE",
            &env_or("HOME", "C:\\"),
        ))],
        256 * 1024,
    )
    .with_auth(opencode_auth);

    let openbot = HttpOpenBot::new(
        http,
        env_or("AGENTLINK_OPENBOT_BRIDGE_URL", "http://127.0.0.1:8788"),
        "",
        OpenBotPolicy {
            opt_in: false,
            max_text_bytes: 24_000,
            default_agent: None,
        },
    );

    let log_dir = agentlink_scratch::private_scratch_root()
        .join(format!("agentlink-live-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir).unwrap();
    let state = RemoteState::new(
        Arc::new(ChainAuthenticator::new(vec![Arc::new(
            OwnerKeyAuthenticator::from_token(OWNER_KEY).unwrap(),
        )])),
        Arc::new(providers),
        Arc::new(SystemTelemetry::host_defaults()),
        Arc::new(opencode),
        Arc::new(openbot),
        AuditLog::new(&log_dir),
        agentlink_gateway::Limits::default(),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    let server = tokio::spawn(agentlink_gateway::serve_v1_listener(listener, state, rx));
    let base = format!("http://{addr}");

    let (status, providers) = get(&base, "/v1/local-ai/providers").await;
    assert_eq!(status, 200, "{providers}");
    let rows = providers["providers"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        println!(
            "provider {} availability={} models={}",
            row["id"].as_str().unwrap_or("?"),
            row["availability"].as_str().unwrap_or("?"),
            row["models"].as_array().map(|m| m.len()).unwrap_or(0)
        );
    }
    let ollama = rows.iter().find(|row| row["id"] == "ollama").unwrap();
    assert_eq!(ollama["availability"], "online", "Ollama must be reachable");
    assert!(
        !ollama["models"].as_array().unwrap().is_empty(),
        "Ollama must report at least one installed model"
    );
    let llama = rows.iter().find(|row| row["id"] == "llamacpp").unwrap();
    assert_eq!(
        llama["availability"], "online",
        "llama-server on 8787 must answer /health"
    );

    let (status, telemetry) = get(&base, "/v1/local-ai/telemetry").await;
    assert_eq!(status, 200, "{telemetry}");
    let gpus = telemetry["gpus"].as_array().unwrap();
    assert!(!gpus.is_empty(), "nvidia-smi must report at least one GPU");
    println!(
        "telemetry gpus={} aggregateTotalMb={}",
        gpus.len(),
        telemetry["aggregateVramTotalMb"]
    );

    let (status, sessions) = get(&base, "/v1/agents/opencode/sessions").await;
    println!(
        "opencode payload bytes~{} keys={:?}",
        serde_json::to_string(&sessions)
            .map(|text| text.len())
            .unwrap_or(0),
        sessions
            .as_object()
            .map(|object| object.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    );
    assert_eq!(status, 200, "{sessions}");
    let rows = sessions["sessions"].as_array().unwrap();
    println!("opencode sessions={}", rows.len());
    if let Some(first) = rows.first() {
        assert!(first["id"].as_str().is_some());
        assert!(first["agent"] == "opencode");
    }

    let (status, gateway_status) = get(&base, "/v1/local-ai/status").await;
    assert_eq!(status, 200, "{gateway_status}");
    assert_eq!(gateway_status["protocolVersion"], "1");
    println!(
        "status scopes={} activeModelCount={} activeAgentSessionCount={}",
        gateway_status["scopes"],
        gateway_status["activeModelCount"],
        gateway_status["activeAgentSessionCount"]
    );

    let _ = tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    let _ = std::fs::remove_dir_all(&log_dir);
}
