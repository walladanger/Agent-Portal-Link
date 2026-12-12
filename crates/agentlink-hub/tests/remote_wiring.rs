//! Startup wiring test: the hub binary's `remote::start` must produce a live,
//! authenticated v1 listener on loopback with an owner-only key file.
//!
//! Upstreams point at closed ports, so every provider reports offline. That is
//! the honest state and proves the router is wired without a live GPU host.

use std::path::PathBuf;
use std::time::Duration;

use agentlink_gateway::{HttpRequest, HttpTransport, LoopbackHttp};
use agentlink_pairing::protocol_shim::{DeviceInfo, RedeemRequest};
use agentlink_pairing::{DevicePairing, FixedPairingCode, PairingBuilder};
use tokio::sync::watch;

#[path = "../src/remote.rs"]
#[allow(dead_code)]
mod remote;

fn config(dir: &std::path::Path) -> remote::RemoteApiConfig {
    remote::RemoteApiConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        key_file: dir.join("v1-api.key"),
        ollama_url: "http://127.0.0.1:9".into(),
        lmstudio_url: "http://127.0.0.1:9".into(),
        unsloth_url: "http://127.0.0.1:9".into(),
        llamacpp_url: "http://127.0.0.1:9".into(),
        llamacpp_key: None,
        opencode_url: "http://127.0.0.1:9".into(),
        opencode_password: None,
        openbot_url: "http://127.0.0.1:9".into(),
        openbot_token: None,
        openbot_opt_in: false,
        openbot_agent: Some("admin".into()),
        workspace_roots: vec![PathBuf::from(".")],
        assignments_file: dir.join("assignments.json"),
        pairing_database: dir.join("hub.db"),
    }
}

async fn get(url: &str, token: Option<&str>) -> (u16, serde_json::Value) {
    let mut request = HttpRequest::get(url).with_timeout(Duration::from_secs(10));
    if let Some(token) = token {
        request = request.with_bearer(token);
    }
    match LoopbackHttp.send(request).await {
        Ok(response) => (
            response.status,
            serde_json::from_slice(&response.body).unwrap_or(serde_json::Value::Null),
        ),
        Err(error) => (0, serde_json::json!({ "error": error.to_string() })),
    }
}

#[tokio::test]
async fn starts_a_live_loopback_listener_that_requires_the_owner_key() {
    let dir = tempfile::tempdir().unwrap();
    let log_dir = dir.path().join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    let (tx, rx) = watch::channel(false);

    let started = remote::start(config(dir.path()), &log_dir, rx)
        .await
        .expect("v1 API should start");
    assert!(started.listen.ip().is_loopback());
    assert!(started.key_file.exists(), "owner key file is created");

    let key = std::fs::read_to_string(&started.key_file).unwrap();
    let base = format!("http://{}", started.listen);

    let (status, body) = get(&format!("{base}/v1/health"), None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], true);

    // Pairing routes share the gateway listener and require a device token.
    let (status, _body) = get(&format!("{base}/v1/devices"), None).await;
    assert_eq!(status, 401);

    // The listener answers before any credential: 401, not a connection error.
    let (status, body) = get(&format!("{base}/v1/local-ai/status"), None).await;
    assert_eq!(status, 401, "{body}");

    let (status, _body) = get(&format!("{base}/v1/local-ai/status"), Some("wrong")).await;
    assert_eq!(status, 401);

    let (status, body) = get(&format!("{base}/v1/local-ai/status"), Some(key.trim())).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["protocolVersion"], "1");
    assert_eq!(body["remoteState"], "on");
    assert!(body["providers"]["count"].as_u64().unwrap() >= 4);

    let (status, body) = get(&format!("{base}/v1/local-ai/providers"), Some(key.trim())).await;
    assert_eq!(status, 200);
    let rows = body["providers"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|row| row["availability"] == "offline"));

    // A dead bridge is reported as unavailable, never invented as connected.
    let (status, body) = get(
        &format!("{base}/v1/agents/openbot/status"),
        Some(key.trim()),
    )
    .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"], "unavailable");

    let _ = tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), started.task).await;
}

#[tokio::test]
async fn paired_token_works_on_the_hub_api_and_self_revocation_takes_effect() {
    let dir = tempfile::tempdir().unwrap();
    let log_dir = dir.path().join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    let pairing = PairingBuilder::memory()
        .entropy(std::sync::Arc::new(FixedPairingCode {
            code: "B".repeat(27),
        }))
        .build()
        .unwrap();
    let issued = pairing.issue_code().unwrap();
    let (tx, rx) = watch::channel(false);

    let started = remote::start_with_pairing(config(dir.path()), pairing, &log_dir, rx)
        .await
        .expect("v1 API should start with the pairing service");
    let base = format!("http://{}", started.listen);
    let redeem = HttpRequest::post_json(
        format!("{base}/v1/pair/redeem"),
        serde_json::to_value(RedeemRequest {
            hcode: issued.code,
            device: DeviceInfo {
                name: "Test phone".into(),
                install_id: Some("install-test".into()),
                device_id: None,
                platform: Some("android".into()),
                app_version: Some("test".into()),
            },
        })
        .unwrap(),
    );
    let redeemed = LoopbackHttp.send(redeem).await.unwrap();
    assert_eq!(redeemed.status, 200, "{}", redeemed.text_lossy());
    let redeemed: serde_json::Value = redeemed.json().unwrap();
    let token = redeemed["token"].as_str().unwrap();
    let device_id = redeemed["deviceId"].as_str().unwrap();

    let (status, body) = get(&format!("{base}/v1/local-ai/status"), Some(token)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["scopes"],
        serde_json::json!([
            "local_ai:read",
            "local_ai:manage",
            "agents:read",
            "agents:run",
            "mcp:invoke"
        ])
    );

    let (status, body) = get(&format!("{base}/v1/devices"), Some(token)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["devices"][0]["id"], device_id);
    assert_eq!(body["devices"][0]["self"], true);

    let mut revoke = HttpRequest::get(format!("{base}/v1/devices/{device_id}"));
    revoke.method = "DELETE".into();
    let revoked = LoopbackHttp.send(revoke.with_bearer(token)).await.unwrap();
    assert_eq!(revoked.status, 204, "{}", revoked.text_lossy());

    let (status, body) = get(&format!("{base}/v1/local-ai/status"), Some(token)).await;
    assert_eq!(status, 401, "{body}");

    let _ = tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), started.task).await;
}

#[tokio::test]
async fn refuses_a_non_loopback_listener() {
    let dir = tempfile::tempdir().unwrap();
    let log_dir = dir.path().join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    let (_tx, rx) = watch::channel(false);
    let mut settings = config(dir.path());
    settings.listen = "0.0.0.0:0".parse().unwrap();
    let error = remote::start(settings, &log_dir, rx).await.err().unwrap();
    assert!(error.contains("non-loopback"), "{error}");
}

#[test]
fn discovers_the_support_bridge_record_and_key() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("http-bridge.json"),
        r#"{"origin":"http://127.0.0.1:53421","pid":1,"version":"0.2.0"}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("http-bridge.key"), "a".repeat(64)).unwrap();
    let (origin, token) = remote::discover_openbot(dir.path());
    assert_eq!(origin.as_deref(), Some("http://127.0.0.1:53421"));
    assert_eq!(token.as_deref(), Some("a".repeat(64).as_str()));

    // A LAN or file origin in the record is refused, not trusted.
    std::fs::write(
        dir.path().join("http-bridge.json"),
        r#"{"origin":"http://192.168.1.50:53421"}"#,
    )
    .unwrap();
    assert_eq!(remote::discover_openbot(dir.path()).0, None);
}
