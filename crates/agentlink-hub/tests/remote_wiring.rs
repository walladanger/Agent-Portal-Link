//! Startup wiring test: the hub binary's `remote::start` must produce a live,
//! authenticated v1 listener on loopback with an owner-only key file.
//!
//! Upstreams point at closed ports, so every provider reports offline. That is
//! the honest state and proves the router is wired without a live GPU host.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agentlink_core::{AdminApi, AdminEndpoint, ConfigStore, PathRoots, Paths};
use agentlink_gateway::{HttpRequest, HttpTransport, LoopbackHttp};
use agentlink_pairing::protocol_shim::{DeviceInfo, RedeemRequest, RedeemResponse};
use agentlink_pairing::{
    BufferAudit, BufferLog, DevicePairing, Entropy, FilePepper, FixedPairingCode, PairingBuilder,
    PairingService,
};
use agentlink_protocol::{DeviceIdParams, LinkMode, PairStartParams, TrayCall};
use serde_json::json;
use tokio::sync::watch;

#[path = "../src/remote.rs"]
#[allow(dead_code)]
mod remote;

#[path = "../src/pairing.rs"]
#[allow(dead_code)]
mod pairing;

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

const CODES: [&str; 2] = ["disposable-first-pair-code", "disposable-other-pair-code"];

#[derive(Default)]
struct TestCodes(AtomicUsize);

impl Entropy for TestCodes {
    fn pairing_code(&self) -> String {
        CODES[self.0.fetch_add(1, Ordering::Relaxed)].into()
    }
}

fn open_pairing(dir: &Path) -> PairingService {
    PairingBuilder::sqlite(dir.join("hub.db"))
        .pepper(Arc::new(FilePepper::new(dir.join("test.pepper"))))
        .audit(Arc::new(BufferAudit::new()))
        .log(Arc::new(BufferLog::new()))
        .entropy(Arc::new(TestCodes::default()))
        .build()
        .unwrap()
}

async fn pair(api: &AdminApi, base: &str, name: &str, code: &str) -> RedeemResponse {
    let started = api
        .dispatch(&TrayCall::PairStart(PairStartParams {
            include_open_code: false,
            link_mode: LinkMode::Hub,
            addresses: vec![],
        }))
        .unwrap();
    assert!(started["qrSvg"].as_str().unwrap().contains("<svg "));
    let request = HttpRequest::post_json(
        format!("{base}/v1/pair/redeem"),
        json!({"hcode": code, "device": {"name": name, "installId": name}}),
    );
    let response = LoopbackHttp.send(request).await.unwrap();
    assert_eq!(response.status, 200);
    serde_json::from_slice(&response.body).expect("well-formed pairing response")
}

async fn assert_access(base: &str, token: &str, expected: u16) {
    for path in ["/v1/local-ai/providers", "/v1/devices"] {
        assert_eq!(get(&format!("{base}{path}"), Some(token)).await.0, expected);
    }
}

async fn stop(tx: watch::Sender<bool>, started: remote::Started) {
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), started.task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn tray_revocation_denies_only_the_selected_device_after_listener_restart() {
    let dir = tempfile::tempdir().unwrap();
    let roots = PathRoots {
        app_data: dir.path().into(),
        local_app_data: dir.path().into(),
        debug_logs_root: None,
    };
    let endpoint = AdminEndpoint::for_test(&dir.path().join("admin.sock"));
    let paths = Paths::resolve_with(roots, endpoint);
    let admin = AdminApi::new(Arc::new(ConfigStore::load(&paths).unwrap()));
    let service = open_pairing(dir.path());
    pairing::register(
        &admin,
        service.clone(),
        Some("https://pairing.example.invalid".into()),
    );
    let log_dir = dir.path().join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    let (tx, rx) = watch::channel(false);
    let started = remote::start_with_pairing(config(dir.path()), service, &log_dir, rx)
        .await
        .unwrap();
    let base = format!("http://{}", started.listen);

    let first = pair(&admin, &base, "first", CODES[0]).await;
    let second = pair(&admin, &base, "second", CODES[1]).await;
    assert_access(&base, &first.token, 200).await;
    assert_access(&base, &second.token, 200).await;

    // A paired device cannot revoke another device over HTTP.
    let mut cross_device = HttpRequest::get(format!("{base}/v1/devices/{}", first.device_id))
        .with_bearer(&second.token);
    cross_device.method = "DELETE".into();
    assert_eq!(LoopbackHttp.send(cross_device).await.unwrap().status, 403);

    // The tray revokes exactly the selected device.
    let result = admin
        .dispatch(&TrayCall::DevicesRevoke(DeviceIdParams {
            device_id: first.device_id.clone(),
        }))
        .unwrap();
    assert_eq!(result["revoked"], true);
    assert_access(&base, &first.token, 401).await;
    assert_access(&base, &second.token, 200).await;
    stop(tx, started).await;
    drop(admin);

    // Revocation persists across a restart: it lives in the state database.
    let (tx, rx) = watch::channel(false);
    let restarted =
        remote::start_with_pairing(config(dir.path()), open_pairing(dir.path()), &log_dir, rx)
            .await
            .unwrap();
    let base = format!("http://{}", restarted.listen);
    assert_access(&base, &first.token, 401).await;
    assert_access(&base, &second.token, 200).await;
    let owner = std::fs::read_to_string(&restarted.key_file).unwrap();
    assert_eq!(
        get(&format!("{base}/v1/local-ai/providers"), Some(owner.trim()))
            .await
            .0,
        200
    );
    stop(tx, restarted).await;
}
