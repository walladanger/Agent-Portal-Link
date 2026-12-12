//! Acceptance tests for the runtime gateway. The agent process is a
//! [`FakeAcpAgent`] except for the stdio test, which spawns a real process.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agentlink_gateway::{
    AgentFactory, CommandLine, FakeAcpAgent, Gateway, GatewayConfig, MapAuthenticator, PauseFor,
    PromptMode, RuntimeState, StaticCommands, StdioAgentFactory,
};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    connect_async, tungstenite::client::IntoClientRequest, tungstenite::Message,
};

const TOKEN: &str = "test-token";
const DEVICE: &str = "dev_phone";

struct TestHub {
    gateway: Gateway,
    fake: FakeAcpAgent,
    root: PathBuf,
    log_dir: PathBuf,
    replay_dir: PathBuf,
    outside: PathBuf,
}

async fn boot_with(
    ttl: Duration,
    max_frames: usize,
    audience: agentlink_gateway::PermissionAudience,
) -> TestHub {
    let dir = tempfile::tempdir().unwrap();
    // Leak the temp dir so paths stay valid for the gateway tasks.
    let dir = dir.keep();
    let root = dir.join("project");
    std::fs::create_dir_all(&root).unwrap();
    let outside = dir.join("outside.txt");
    let log_dir = dir.join("logs");
    let replay_dir = dir.join("replay");
    let fake = FakeAcpAgent::new();
    let agents: Arc<dyn AgentFactory> = Arc::new(fake.clone());
    let mut config = GatewayConfig::new(agents, Arc::new(MapAuthenticator::single(TOKEN, DEVICE)));
    config.local_addr = "127.0.0.1:0".parse().unwrap();
    config.remote_addr = "127.0.0.1:0".parse().unwrap();
    config.lan_addr = Some("127.0.0.2:0".parse().unwrap());
    config.log_dir = log_dir.clone();
    config.replay_dir = replay_dir.clone();
    config.detached_idle_ttl = ttl;
    config.max_replay_frames = max_frames;
    config.keepalive = Duration::from_secs(3600);
    config.auth_timeout = Duration::from_millis(400);
    config.permission_audience = audience;
    config.allowed_roots = Some(vec![root.clone()]);
    let gateway = Gateway::start(config).await.expect("gateway starts");
    TestHub {
        gateway,
        fake,
        root,
        log_dir,
        replay_dir,
        outside,
    }
}

async fn boot() -> TestHub {
    boot_with(
        Duration::from_secs(3600),
        10_000,
        agentlink_gateway::PermissionAudience::Both,
    )
    .await
}

async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if let Some(token) = token {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(body) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    } else {
        req.push_str("\r\n");
    }
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    decode_http(&raw)
}

fn decode_http(raw: &[u8]) -> (u16, String) {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_ref(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let head_l = head.to_ascii_lowercase();
    if head_l.contains("transfer-encoding: chunked") {
        (status, decode_chunks(body))
    } else {
        (status, body.to_string())
    }
}

fn decode_chunks(mut body: &str) -> String {
    let mut out = String::new();
    while let Some((size_line, rest)) = body.split_once("\r\n") {
        let size = usize::from_str_radix(size_line.trim(), 16).unwrap_or(0);
        if size == 0 || rest.len() < size {
            break;
        }
        out.push_str(&rest[..size]);
        body = &rest[size..];
        if let Some(stripped) = body.strip_prefix("\r\n") {
            body = stripped;
        }
    }
    out
}

async fn create_runtime(hub: &TestHub) -> Value {
    let body = json!({
        "agentId": "fake",
        "cwd": hub.root,
        "mode": "acp"
    })
    .to_string();
    let (status, text) = http(
        hub.gateway.local_addr(),
        "POST",
        "/v1/runtimes",
        Some(TOKEN),
        Some(&body),
    )
    .await;
    assert_eq!(status, 201, "{text}");
    serde_json::from_str(&text).unwrap()
}

struct Phone {
    sink: futures::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        Message,
    >,
    stream: futures::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
}

async fn connect_stream(
    addr: SocketAddr,
    runtime_id: &str,
    after: Option<u64>,
    token: Option<&str>,
) -> Phone {
    let query = after.map(|n| format!("?afterSeq={n}")).unwrap_or_default();
    let url = format!("ws://{addr}/v1/runtimes/{runtime_id}/stream{query}");
    let mut request = url.into_client_request().unwrap();
    if let Some(token) = token {
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    }
    let (socket, _) = connect_async(request).await.expect("websocket");
    let (sink, stream) = socket.split();
    Phone { sink, stream }
}

async fn send_json(phone: &mut Phone, value: &Value) {
    phone
        .sink
        .send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn next_frame(phone: &mut Phone) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let msg = tokio::time::timeout(remaining, phone.stream.next())
            .await
            .expect("timed out waiting for a frame")
            .expect("socket closed")
            .expect("websocket error");
        match msg {
            Message::Text(text) => {
                let value: Value = serde_json::from_str(text.as_str()).unwrap();
                if value.get("t").and_then(|t| t.as_str()) == Some("pong") {
                    continue;
                }
                return value;
            }
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) => continue,
            Message::Close(frame) => panic!("socket closed: {frame:?}"),
            Message::Frame(_) => continue,
        }
    }
}

async fn frames_until(phone: &mut Phone, pred: impl Fn(&Value) -> bool) -> Vec<Value> {
    let mut frames = Vec::new();
    for _ in 0..40 {
        let frame = next_frame(phone).await;
        let done = pred(&frame);
        frames.push(frame);
        if done {
            return frames;
        }
    }
    panic!("predicate not met, frames: {frames:?}");
}

fn acp_method(frame: &Value) -> Option<&str> {
    frame.pointer("/msg/method").and_then(|v| v.as_str())
}

fn stop_reason(frame: &Value) -> Option<&str> {
    frame
        .pointer("/msg/result/stopReason")
        .and_then(|v| v.as_str())
}

/// Waits for a runtime to reach `state`. Returns the info, or `None` when an
/// exited runtime has already been removed from the routing map (F2: removal
/// is itself proof of exit).
async fn wait_state(
    gateway: &Gateway,
    id: &str,
    state: RuntimeState,
) -> Option<agentlink_gateway::RuntimeInfo> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match gateway.runtime(id).await {
            Some(info) if info.state == state => return Some(info),
            None if state == RuntimeState::Exited => return None,
            _ => {}
        }
        if tokio::time::Instant::now() > deadline {
            let info = gateway.runtime(id).await;
            panic!("state did not become {state:?}: {info:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_pause_returns_503_without_touching_local_or_lan() {
    let hub = boot().await;
    for addr in [
        hub.gateway.local_addr(),
        hub.gateway.remote_addr(),
        hub.gateway.lan_addr().unwrap(),
    ] {
        let (status, body) = http(addr, "GET", "/v1/health", None, None).await;
        assert_eq!(status, 200, "{body}");
        let health: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(health["ok"], true);
        assert!(health.get("hubVersion").is_some());
        assert_eq!(health["protocol"], "1");
        assert!(health.get("pc").is_none());
    }

    let status = hub
        .gateway
        .pause_remote(PauseFor::Duration(Duration::from_secs(15 * 60)))
        .await;
    assert!(status.paused);
    assert!(status.paused_until.is_some());

    let started = tokio::time::Instant::now();
    let (remote_status, remote_body) =
        http(hub.gateway.remote_addr(), "GET", "/v1/health", None, None).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(remote_status, 503, "{remote_body}");
    let paused: Value = serde_json::from_str(&remote_body).unwrap();
    assert_eq!(paused["error"], "paused");
    assert!(paused["pausedUntil"].is_string());

    for addr in [hub.gateway.local_addr(), hub.gateway.lan_addr().unwrap()] {
        let (status, body) = http(addr, "GET", "/v1/health", None, None).await;
        assert_eq!(status, 200, "{body}");
    }

    let url = format!("ws://{}/v1/events", hub.gateway.remote_addr());
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let err = connect_async(request)
        .await
        .expect_err("remote websocket should fail while paused");
    assert!(err.to_string().contains("503"), "{err}");

    let resumed = hub.gateway.resume_remote().await;
    assert!(!resumed.paused);
    let started = tokio::time::Instant::now();
    let (status, body) = http(hub.gateway.remote_addr(), "GET", "/v1/health", None, None).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(status, 200, "{body}");
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_until_resumed_reopens_itself_on_a_timer() {
    let hub = boot().await;
    hub.gateway
        .pause_remote(PauseFor::Duration(Duration::from_millis(250)))
        .await;
    let (status, _) = http(hub.gateway.remote_addr(), "GET", "/v1/health", None, None).await;
    assert_eq!(status, 503);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let (status, _) = http(hub.gateway.remote_addr(), "GET", "/v1/health", None, None).await;
        if status == 200 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "remote listener did not resume"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unauthenticated_requests_are_rejected_except_health() {
    let hub = boot().await;
    let (status, _) = http(hub.gateway.local_addr(), "GET", "/v1/health", None, None).await;
    assert_eq!(status, 200);
    let (status, body) = http(hub.gateway.local_addr(), "GET", "/v1/runtimes", None, None).await;
    assert_eq!(status, 401, "{body}");
    let (status, _) = http(
        hub.gateway.local_addr(),
        "GET",
        "/v1/runtimes",
        Some("nope"),
        None,
    )
    .await;
    assert_eq!(status, 401);
    let url = format!("ws://{}/v1/events", hub.gateway.local_addr());
    let request = url.into_client_request().unwrap();
    let err = connect_async(request).await;
    // Missing header upgrades, then the server closes for lack of a first-frame auth.
    if let Ok((mut socket, _)) = err {
        let close = tokio::time::timeout(Duration::from_secs(2), socket.next()).await;
        assert!(close.is_ok(), "auth timeout did not close the socket");
    }
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_runtime_is_404_before_upgrade_without_auth_header() {
    let hub = boot().await;
    // A first-frame-auth client probing a missing runtime must get a 404
    // before the upgrade, not a 101 followed by a 4404 close.
    let url = format!(
        "ws://{}/v1/runtimes/rt_missing/stream",
        hub.gateway.local_addr()
    );
    let request = url.into_client_request().unwrap();
    assert!(
        connect_async(request).await.is_err(),
        "attach to a missing runtime must fail pre-upgrade even without an Authorization header"
    );
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_endpoint_rate_limits_ping_floods() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.keep();
    let root = dir.join("project");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeAcpAgent::new();
    let agents: Arc<dyn AgentFactory> = Arc::new(fake.clone());
    let mut config = GatewayConfig::new(agents, Arc::new(MapAuthenticator::single(TOKEN, DEVICE)));
    config.local_addr = "127.0.0.1:0".parse().unwrap();
    config.remote_addr = "127.0.0.1:0".parse().unwrap();
    config.lan_addr = Some("127.0.0.2:0".parse().unwrap());
    config.log_dir = dir.join("logs");
    config.replay_dir = dir.join("replay");
    config.detached_idle_ttl = Duration::from_secs(3600);
    config.keepalive = Duration::from_secs(3600);
    config.auth_timeout = Duration::from_millis(400);
    config.allowed_roots = Some(vec![root.clone()]);
    // Tight per-connection frame budget so a handful of pings trips the limiter.
    config.ws_frame_limit = 5;
    config.ws_frame_window = Duration::from_secs(3600);
    let gateway = Gateway::start(config).await.expect("gateway starts");

    let url = format!("ws://{}/v1/events", gateway.local_addr());
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let (socket, _) = connect_async(request).await.expect("websocket");
    let (mut sink, mut stream) = socket.split();

    // The limiter allows exactly `ws_frame_limit` text frames; the next one
    // must close the connection with 4429.
    for _ in 0..5 {
        sink.send(Message::Text(r#"{"t":"ping"}"#.into()))
            .await
            .unwrap();
    }
    sink.send(Message::Text(r#"{"t":"ping"}"#.into()))
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let msg = tokio::time::timeout(remaining, stream.next())
            .await
            .expect("timed out waiting for the rate-limit close")
            .expect("socket closed before a close frame")
            .expect("websocket error");
        match msg {
            Message::Close(Some(frame)) => {
                assert_eq!(
                    u16::from(frame.code),
                    4429,
                    "rate limited close code expected"
                );
                break;
            }
            Message::Close(None) => panic!("close without a code"),
            Message::Text(_) | Message::Ping(_) | Message::Pong(_) | Message::Binary(_) => continue,
            Message::Frame(_) => continue,
        }
    }
    gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_frame_auth_and_binary_frames() {
    let hub = boot().await;
    let created = create_runtime(&hub).await;
    let id = created["id"].as_str().unwrap();
    let mut phone = connect_stream(hub.gateway.local_addr(), id, None, None).await;
    send_json(&mut phone, &json!({"t":"auth","token": TOKEN})).await;
    phone
        .sink
        .send(Message::Binary(b"ignored".to_vec().into()))
        .await
        .unwrap();
    send_json(&mut phone, &json!({"t":"ping"})).await;
    // The pong is unsequenced and skipped by next_frame, so send initialize and expect it.
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}}),
    )
    .await;
    let frames = frames_until(&mut phone, |frame| {
        frame.pointer("/msg/result/agentInfo/name").is_some()
    })
    .await;
    let frame = frames.last().unwrap();
    assert_eq!(frame["t"], "acp");
    assert_eq!(frame["msg"]["id"], 1);
    assert_eq!(frame["msg"]["result"]["agentInfo"]["name"], "fake-acp");
    assert_eq!(hub.fake.method_count("initialize").await, 1);
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fake_agent_conformance_initialize_prompt_and_cancel() {
    let hub = boot().await;
    let created = create_runtime(&hub).await;
    assert_eq!(created["state"], "idle");
    assert_eq!(created["loadSession"], false);
    assert_eq!(created["ownerDevice"], DEVICE);
    let id = created["id"].as_str().unwrap().to_string();

    hub.fake.set_mode(PromptMode::Complete {
        chunks: vec!["hello".into()],
    });
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}}),
    )
    .await;
    let init = frames_until(&mut phone, |frame| {
        frame.pointer("/msg/result/agentInfo/name").is_some()
    })
    .await;
    assert_eq!(init.last().unwrap()["msg"]["id"], 1);
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}}),
    )
    .await;
    let again = next_frame(&mut phone).await;
    assert_eq!(again["msg"]["id"], 2);
    assert_eq!(
        hub.fake.method_count("initialize").await,
        1,
        "hub must not initialize twice"
    );

    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd": hub.root, "mcpServers":[]}}}),
    )
    .await;
    let created_session = frames_until(&mut phone, |frame| {
        frame.pointer("/msg/result/sessionId").is_some()
    })
    .await;
    assert_eq!(
        created_session.last().unwrap()["msg"]["result"]["sessionId"],
        "sess_fake"
    );

    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[{"type":"text","text":"hi"}]}}}),
    )
    .await;
    let turn = frames_until(&mut phone, |frame| stop_reason(frame) == Some("end_turn")).await;
    assert!(turn.iter().any(|frame| {
        frame
            .pointer("/msg/params/update/content/text")
            .and_then(|v| v.as_str())
            == Some("hello")
    }));
    let seqs: Vec<u64> = turn
        .iter()
        .map(|frame| frame["seq"].as_u64().unwrap())
        .collect();
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    assert_eq!(seqs, sorted);
    wait_state(&hub.gateway, &id, RuntimeState::Ready).await;

    hub.fake.set_mode(PromptMode::Wait {
        chunk: "working".into(),
    });
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":8,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[{"type":"text","text":"again"}]}}}),
    )
    .await;
    let _ = frames_until(&mut phone, |frame| {
        frame
            .pointer("/msg/params/update/content/text")
            .and_then(|v| v.as_str())
            == Some("working")
    })
    .await;
    wait_state(&hub.gateway, &id, RuntimeState::Busy).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"sess_fake"}}}),
    )
    .await;
    let cancelled = frames_until(&mut phone, |frame| stop_reason(frame) == Some("cancelled")).await;
    assert!(cancelled
        .iter()
        .any(|frame| stop_reason(frame) == Some("cancelled")));
    assert!(hub
        .fake
        .inbound_methods()
        .await
        .iter()
        .any(|m| m == "session/cancel"));
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reattach_replays_missed_frames_in_order() {
    let hub = boot().await;
    let created = create_runtime(&hub).await;
    let id = created["id"].as_str().unwrap().to_string();
    hub.fake.set_mode(PromptMode::Wait {
        chunk: "before-drop".into(),
    });
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[]}}}),
    )
    .await;
    let before = frames_until(&mut phone, |frame| {
        frame
            .pointer("/msg/params/update/content/text")
            .and_then(|v| v.as_str())
            == Some("before-drop")
    })
    .await;
    let last = before.last().unwrap()["seq"].as_u64().unwrap();
    drop(phone);
    wait_state(&hub.gateway, &id, RuntimeState::Detached).await;
    // The buffer does not depend on wall-clock time. A two-minute drop is the
    // same path as this immediate reattach; the reap test covers the TTL.
    hub.fake.release();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(last), Some(TOKEN)).await;
    let replayed = frames_until(&mut phone, |frame| stop_reason(frame) == Some("end_turn")).await;
    let seqs: Vec<u64> = replayed
        .iter()
        .map(|frame| frame["seq"].as_u64().unwrap())
        .collect();
    assert!(seqs.iter().all(|seq| *seq > last));
    let mut ordered = seqs.clone();
    ordered.sort_unstable();
    assert_eq!(seqs, ordered);
    assert!(replayed.iter().any(|frame| {
        frame
            .pointer("/msg/params/update/content/text")
            .and_then(|v| v.as_str())
            == Some("resumed")
    }));
    assert_eq!(stop_reason(replayed.last().unwrap()), Some("end_turn"));
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detached_busy_runtime_is_not_reaped_and_idle_one_is() {
    let hub = boot_with(
        Duration::from_millis(250),
        10_000,
        agentlink_gateway::PermissionAudience::Both,
    )
    .await;
    let created = create_runtime(&hub).await;
    let id = created["id"].as_str().unwrap().to_string();
    hub.fake.set_mode(PromptMode::Wait {
        chunk: "still-going".into(),
    });
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}}}),
    )
    .await;
    let _ = frames_until(&mut phone, |frame| {
        frame
            .pointer("/msg/params/update/content/text")
            .and_then(|v| v.as_str())
            == Some("still-going")
    })
    .await;
    drop(phone);
    wait_state(&hub.gateway, &id, RuntimeState::Detached).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let info = hub.gateway.runtime(&id).await.unwrap();
    assert_eq!(info.state, RuntimeState::Detached);
    hub.fake.release();
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    let _ = frames_until(&mut phone, |frame| stop_reason(frame) == Some("end_turn")).await;
    drop(phone);
    wait_state(&hub.gateway, &id, RuntimeState::Idle).await;
    wait_state(&hub.gateway, &id, RuntimeState::Exited).await;

    let second = create_runtime(&hub).await;
    let second_id = second["id"].as_str().unwrap();
    assert_eq!(second["state"], "idle");
    wait_state(&hub.gateway, second_id, RuntimeState::Exited).await;
    hub.gateway.shutdown().await;
}

/// An exited runtime must leave the routing map (F2): no longer listed for
/// its owner, new attaches rejected with 404, and its replay spill file
/// deleted from disk (F5).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exited_runtime_leaves_the_routing_map_and_its_replay_file() {
    // A tiny frame cap forces the buffer to spill, so the replay file exists.
    let hub = boot_with(
        Duration::from_secs(3600),
        2,
        agentlink_gateway::PermissionAudience::Both,
    )
    .await;
    let created = create_runtime(&hub).await;
    let id = created["id"].as_str().unwrap().to_string();
    hub.fake.set_mode(PromptMode::Complete {
        chunks: vec!["one".into(), "two".into()],
    });
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[]}}}),
    )
    .await;
    let _ = frames_until(&mut phone, |frame| stop_reason(frame) == Some("end_turn")).await;
    drop(phone);

    let replay_file = hub.replay_dir.join(format!("{id}.replay.jsonl"));
    assert!(replay_file.exists(), "the buffer must have spilled to disk");

    let (status, _) = http(
        hub.gateway.local_addr(),
        "DELETE",
        &format!("/v1/runtimes/{id}"),
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(status, 200);

    // The exit watcher removes the entry; removal is proof of exit.
    wait_state(&hub.gateway, &id, RuntimeState::Exited).await;

    let (status, text) = http(
        hub.gateway.local_addr(),
        "GET",
        "/v1/runtimes",
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let listed: Value = serde_json::from_str(&text).unwrap();
    assert!(!listed["runtimes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|runtime| runtime["id"] == id));

    // A new attach is rejected before the upgrade with an HTTP 404.
    let mut request = format!("ws://{}/v1/runtimes/{id}/stream", hub.gateway.local_addr())
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
    assert!(
        connect_async(request).await.is_err(),
        "attach to an exited runtime must fail"
    );

    // The replay spill file is deleted when the last buffer holder drops.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while replay_file.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "replay file was not deleted"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    hub.gateway.shutdown().await;
}

/// A socket that stays connected through an exit must be closed by the server
/// after the terminal exit frame, so the replay buffer (and its spill file) is
/// released rather than held open indefinitely by an idle socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attached_socket_closes_after_exit_and_spill_file_is_deleted() {
    let hub = boot_with(
        Duration::from_secs(3600),
        2,
        agentlink_gateway::PermissionAudience::Both,
    )
    .await;
    let created = create_runtime(&hub).await;
    let id = created["id"].as_str().unwrap().to_string();
    hub.fake.set_mode(PromptMode::Complete {
        chunks: vec!["one".into(), "two".into()],
    });
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[]}}}),
    )
    .await;
    let _ = frames_until(&mut phone, |frame| stop_reason(frame) == Some("end_turn")).await;

    let replay_file = hub.replay_dir.join(format!("{id}.replay.jsonl"));
    assert!(replay_file.exists(), "the buffer must have spilled to disk");

    // Stop the runtime while the phone stays connected: the server must flush
    // the exit frame and then close the socket with 1000, not keep it open.
    let (status, _) = http(
        hub.gateway.local_addr(),
        "DELETE",
        &format!("/v1/runtimes/{id}"),
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(status, 200);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_exit = false;
    let close_code = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let msg = tokio::time::timeout(remaining, phone.stream.next())
            .await
            .expect("timed out waiting for the exit frame and close")
            .expect("socket closed before the exit frame")
            .expect("websocket error");
        match msg {
            Message::Text(text) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if value.get("t").and_then(|t| t.as_str()) == Some("exit") {
                        saw_exit = true;
                    }
                }
            }
            Message::Close(frame) => {
                assert!(saw_exit, "the exit frame must precede the close");
                break frame.map(|frame| u16::from(frame.code)).unwrap_or(1005);
            }
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) => continue,
            Message::Frame(_) => continue,
        }
    };
    assert_eq!(close_code, 1000, "server must close normally after exit");

    // The socket's buffer Arc is released on close, so the spill file is deleted.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while replay_file.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "replay file was not deleted after the socket closed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    hub.gateway.shutdown().await;
}

/// A create request must fail with 502 when the session task does not
/// publish its first state within `ready_timeout`, instead of returning an
/// unready runtime id (F3). The failed create leaves no routable runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_runtime_fails_when_the_session_task_does_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.keep();
    let root = dir.join("project");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeAcpAgent::new();
    let agents: Arc<dyn AgentFactory> = Arc::new(fake.clone());
    let mut config = GatewayConfig::new(agents, Arc::new(MapAuthenticator::single(TOKEN, DEVICE)));
    config.local_addr = "127.0.0.1:0".parse().unwrap();
    config.remote_addr = "127.0.0.1:0".parse().unwrap();
    config.lan_addr = Some("127.0.0.2:0".parse().unwrap());
    config.log_dir = dir.join("logs");
    config.replay_dir = dir.join("replay");
    config.detached_idle_ttl = Duration::from_secs(3600);
    config.keepalive = Duration::from_secs(3600);
    config.auth_timeout = Duration::from_millis(400);
    config.allowed_roots = Some(vec![root.clone()]);
    // The session task starts long after the ready gate gives up.
    config.ready_timeout = Duration::from_millis(50);
    config.session_start_delay = Duration::from_millis(500);
    let gateway = Gateway::start(config).await.expect("gateway starts");

    let body = json!({"agentId": "fake", "cwd": root, "mode": "acp"}).to_string();
    let (status, text) = http(
        gateway.local_addr(),
        "POST",
        "/v1/runtimes",
        Some(TOKEN),
        Some(&body),
    )
    .await;
    assert_eq!(status, 502, "{text}");

    // The failed create must not leave a routable runtime behind (the exit
    // watcher removes it once the stopped session task exits).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (_, text) = http(
            gateway.local_addr(),
            "GET",
            "/v1/runtimes",
            Some(TOKEN),
            None,
        )
        .await;
        let listed: Value = serde_json::from_str(&text).unwrap();
        if listed["runtimes"].as_array().unwrap().is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "runtime leaked: {text}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    gateway.shutdown().await;
}

/// Inbound phone frames are rate-limited per connection (F4): a burst over
/// the limit closes the socket with 4429 and is recorded in the audit log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbound_phone_frames_are_rate_limited_per_connection() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.keep();
    let root = dir.join("project");
    std::fs::create_dir_all(&root).unwrap();
    let log_dir = dir.join("logs");
    let fake = FakeAcpAgent::new();
    let agents: Arc<dyn AgentFactory> = Arc::new(fake.clone());
    let mut config = GatewayConfig::new(agents, Arc::new(MapAuthenticator::single(TOKEN, DEVICE)));
    config.local_addr = "127.0.0.1:0".parse().unwrap();
    config.remote_addr = "127.0.0.1:0".parse().unwrap();
    config.lan_addr = Some("127.0.0.2:0".parse().unwrap());
    config.log_dir = log_dir.clone();
    config.replay_dir = dir.join("replay");
    config.detached_idle_ttl = Duration::from_secs(3600);
    config.keepalive = Duration::from_secs(3600);
    config.auth_timeout = Duration::from_millis(400);
    config.allowed_roots = Some(vec![root.clone()]);
    config.ws_frame_limit = 3;
    config.ws_frame_window = Duration::from_secs(1);
    let gateway = Gateway::start(config).await.expect("gateway starts");

    let body = json!({"agentId": "fake", "cwd": root, "mode": "acp"}).to_string();
    let (status, text) = http(
        gateway.local_addr(),
        "POST",
        "/v1/runtimes",
        Some(TOKEN),
        Some(&body),
    )
    .await;
    assert_eq!(status, 201, "{text}");
    let id = serde_json::from_str::<Value>(&text).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut request = format!("ws://{}/v1/runtimes/{id}/stream", gateway.local_addr())
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let (socket, _) = connect_async(request).await.expect("websocket");
    let (mut sink, mut stream) = socket.split();

    // Send exactly one frame over the three-per-second limit, spaced so each
    // frame is consumed before the next: when the server closes on the fourth,
    // nothing is left unread in its buffer (Windows would otherwise RST the
    // socket and swallow the 4429 close frame).
    for i in 0..4u32 {
        let frame = json!({"t":"acp","msg":{"jsonrpc":"2.0","id":i,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[]}}});
        sink.send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let code = loop {
        match tokio::time::timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            stream.next(),
        )
        .await
        {
            Ok(Some(Ok(Message::Close(frame)))) => {
                break frame.map(|frame| u16::from(frame.code)).unwrap_or(1005)
            }
            Ok(Some(Ok(_))) | Ok(None) => continue,
            Ok(Some(Err(err))) => panic!("websocket error: {err}"),
            Err(_) => panic!("timed out waiting for the 4429 close"),
        }
    };
    assert_eq!(code, 4429);

    // The limit trip is audited.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let audit = std::fs::read_to_string(log_dir.join("audit.jsonl")).unwrap_or_default();
        if audit.contains("ws_rate_limited") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no ws_rate_limited entry: {audit}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    gateway.shutdown().await;
}

/// Closing the newest socket must not detach or reap the runtime while an
/// older socket remains live: the older socket still holds the runtime
/// attached, so it must stay `Ready` until that socket closes too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_newest_socket_keeps_runtime_ready_while_older_socket_is_live() {
    let hub = boot_with(
        Duration::from_millis(250),
        10_000,
        agentlink_gateway::PermissionAudience::Both,
    )
    .await;
    let created = create_runtime(&hub).await;
    let id = created["id"].as_str().unwrap().to_string();

    let first = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    let second = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    wait_state(&hub.gateway, &id, RuntimeState::Ready).await;

    // Closing the newest socket must leave the older one attached — and keep
    // it alive across a full idle-TTL window of reaper ticks. Pre-fix, the
    // detach flipped the state to Idle at drop time, so the reaper would have
    // collected this runtime before the assertion below.
    drop(second);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        hub.gateway.runtime(&id).await.unwrap().state,
        RuntimeState::Ready,
        "the older socket kept the runtime attached"
    );

    // Closing the older socket returns it to idle, and the reaper collects it.
    drop(first);
    wait_state(&hub.gateway, &id, RuntimeState::Idle).await;
    wait_state(&hub.gateway, &id, RuntimeState::Exited).await;
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permission_while_detached_is_answerable_from_the_tray() {
    let hub = boot_with(
        Duration::from_millis(300),
        10_000,
        agentlink_gateway::PermissionAudience::Both,
    )
    .await;
    let created = create_runtime(&hub).await;
    let id = created["id"].as_str().unwrap().to_string();
    hub.fake.set_mode(PromptMode::Permission);
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[]}}}),
    )
    .await;
    let _ = frames_until(&mut phone, |frame| {
        acp_method(frame) == Some("session/request_permission")
    })
    .await;
    drop(phone);
    let info = wait_state(&hub.gateway, &id, RuntimeState::Detached)
        .await
        .expect("runtime still routable while detached");
    assert_eq!(info.pending_permissions.len(), 1);
    let request_id = info.pending_permissions[0].request_id.clone();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        hub.gateway.runtime(&id).await.unwrap().state,
        RuntimeState::Detached
    );
    hub.gateway
        .approve_permission(&id, &request_id, "allow_once")
        .await
        .unwrap();
    wait_state(&hub.gateway, &id, RuntimeState::Idle).await;
    let results = hub.fake.results().await;
    assert!(results.iter().any(|msg| {
        msg.pointer("/result/outcome/optionId")
            .and_then(|v| v.as_str())
            == Some("allow_once")
    }));
    let audit = std::fs::read_to_string(hub.log_dir.join("audit.jsonl")).unwrap_or_default();
    assert!(
        audit.contains("\"source\":\"tray\"") || audit.contains("\"source\": \"tray\""),
        "{audit}"
    );
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_outside_the_session_root_is_refused_and_logged() {
    let hub = boot().await;
    let created = create_runtime(&hub).await;
    let id = created["id"].as_str().unwrap().to_string();
    hub.fake.set_mode(PromptMode::Write {
        path: hub.outside.display().to_string(),
        content: "should-not-land".into(),
    });
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[]}}}),
    )
    .await;
    let frames = frames_until(&mut phone, |frame| stop_reason(frame) == Some("end_turn")).await;
    assert!(frames
        .iter()
        .all(|frame| acp_method(frame) != Some("fs/write_text_file")));
    assert!(!hub.outside.exists());
    let results = hub.fake.results().await;
    assert!(
        results
            .iter()
            .any(|msg| msg.pointer("/error/code").and_then(|v| v.as_i64()) == Some(-32001)),
        "{results:?}"
    );
    let audit = std::fs::read_to_string(hub.log_dir.join("audit.jsonl")).unwrap_or_default();
    assert!(audit.contains("fs_refusal"), "{audit}");
    assert!(audit.contains("path outside session root"), "{audit}");

    hub.fake.set_mode(PromptMode::Write {
        path: hub.root.join("notes.txt").display().to_string(),
        content: "kept".into(),
    });
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":9,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[]}}}),
    )
    .await;
    let _ = frames_until(&mut phone, |frame| {
        frame.pointer("/msg/id").and_then(|v| v.as_u64()) == Some(9)
            && stop_reason(frame) == Some("end_turn")
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(hub.root.join("notes.txt")).unwrap(),
        "kept"
    );
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_cwd_outside_the_root_is_refused_and_inside_runs() {
    let hub = boot().await;
    let created = create_runtime(&hub).await;
    let id = created["id"].as_str().unwrap().to_string();
    let (echo, echo_args) = if cfg!(windows) {
        (
            "cmd.exe",
            vec![
                "/C".to_string(),
                "echo".to_string(),
                "hello-from-term".to_string(),
            ],
        )
    } else {
        ("/bin/echo", vec!["hello-from-term".to_string()])
    };
    hub.fake.set_mode(PromptMode::Terminal {
        command: echo.into(),
        args: echo_args,
        cwd: Some(hub.root.display().to_string()),
    });
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[]}}}),
    )
    .await;
    let _ = frames_until(&mut phone, |frame| stop_reason(frame) == Some("end_turn")).await;
    let results = hub.fake.results().await;
    assert!(
        results.iter().any(|msg| msg
            .pointer("/result/output")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .contains("hello-from-term")),
        "{results:?}"
    );

    hub.fake.set_mode(PromptMode::Terminal {
        command: "/bin/echo".into(),
        args: vec!["nope".into()],
        cwd: Some(hub.outside.parent().unwrap().display().to_string()),
    });
    // outside.txt's parent is the temp dir, which is outside the session root.
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[]}}}),
    )
    .await;
    let _ = frames_until(&mut phone, |frame| {
        frame.pointer("/msg/id").and_then(|v| v.as_u64()) == Some(5)
            && stop_reason(frame) == Some("end_turn")
    })
    .await;
    let results = hub.fake.results().await;
    assert!(
        results
            .iter()
            .any(|msg| msg.pointer("/error/message").and_then(|v| v.as_str())
                == Some("path outside session root")),
        "{results:?}"
    );
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ack_trims_the_buffer_and_small_caps_still_replay() {
    let hub = boot_with(
        Duration::from_secs(3600),
        3,
        agentlink_gateway::PermissionAudience::Both,
    )
    .await;
    let created = create_runtime(&hub).await;
    let id = created["id"].as_str().unwrap().to_string();
    hub.fake.set_mode(PromptMode::Complete {
        chunks: (0..8).map(|n| format!("chunk-{n}")).collect(),
    });
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"sess_fake","prompt":[]}}}),
    )
    .await;
    let frames = frames_until(&mut phone, |frame| stop_reason(frame) == Some("end_turn")).await;
    let texts: Vec<_> = frames
        .iter()
        .filter_map(|frame| {
            frame
                .pointer("/msg/params/update/content/text")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect();
    assert_eq!(
        texts,
        (0..8).map(|n| format!("chunk-{n}")).collect::<Vec<_>>()
    );
    let last = frames.last().unwrap()["seq"].as_u64().unwrap();
    send_json(&mut phone, &json!({"t":"ack","seq": last})).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    drop(phone);
    let mut phone = connect_stream(hub.gateway.local_addr(), &id, Some(0), Some(TOKEN)).await;
    // Nothing unacked remains, so a new ping is the only application frame we force.
    send_json(&mut phone, &json!({"t":"ping"})).await;
    let maybe = tokio::time::timeout(Duration::from_millis(200), next_frame(&mut phone)).await;
    if let Ok(frame) = maybe {
        assert!(
            frame["seq"].as_u64().unwrap() > last,
            "acked frame was replayed: {frame}"
        );
    }
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cwd_outside_allowed_roots_is_forbidden_and_pty_is_unavailable() {
    let hub = boot().await;
    let outside = hub.outside.parent().unwrap().to_path_buf();
    let body = json!({"agentId":"fake","cwd": outside, "mode":"acp"}).to_string();
    let (status, text) = http(
        hub.gateway.local_addr(),
        "POST",
        "/v1/runtimes",
        Some(TOKEN),
        Some(&body),
    )
    .await;
    assert_eq!(status, 403, "{text}");
    let body = json!({"agentId":"fake","cwd": hub.root, "mode":"pty"}).to_string();
    let (status, text) = http(
        hub.gateway.local_addr(),
        "POST",
        "/v1/runtimes",
        Some(TOKEN),
        Some(&body),
    )
    .await;
    assert_eq!(status, 501, "{text}");
    assert!(text.contains("pty_unavailable"));
    hub.gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn websocket_ping_keeps_the_socket_alive() {
    let dir = tempfile::tempdir().unwrap().keep();
    let root = dir.join("project");
    std::fs::create_dir_all(&root).unwrap();
    let fake = FakeAcpAgent::new();
    let agents: Arc<dyn AgentFactory> = Arc::new(fake.clone());
    let mut config = GatewayConfig::new(agents, Arc::new(MapAuthenticator::single(TOKEN, DEVICE)));
    config.local_addr = "127.0.0.1:0".parse().unwrap();
    config.remote_addr = "127.0.0.1:0".parse().unwrap();
    config.log_dir = dir.join("logs");
    config.replay_dir = dir.join("replay");
    config.keepalive = Duration::from_millis(150);
    config.allowed_roots = Some(vec![root.clone()]);
    let gateway = Gateway::start(config).await.unwrap();
    let body = json!({"agentId":"fake","cwd": root, "mode":"acp"}).to_string();
    let (status, text) = http(
        gateway.local_addr(),
        "POST",
        "/v1/runtimes",
        Some(TOKEN),
        Some(&body),
    )
    .await;
    assert_eq!(status, 201, "{text}");
    let created: Value = serde_json::from_str(&text).unwrap();
    let id = created["id"].as_str().unwrap();
    let mut phone = connect_stream(gateway.local_addr(), id, Some(0), Some(TOKEN)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_ping = false;
    while tokio::time::Instant::now() < deadline {
        let msg = tokio::time::timeout(Duration::from_millis(400), phone.stream.next())
            .await
            .ok()
            .flatten()
            .transpose()
            .unwrap();
        if let Some(Message::Ping(_)) = msg {
            saw_ping = true;
            break;
        }
    }
    assert!(
        saw_ping,
        "expected a websocket ping within the keepalive interval"
    );
    gateway.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stdio_agent_relays_initialize_and_a_prompt() {
    let dir = tempfile::tempdir().unwrap().keep();
    let root = dir.join("project");
    std::fs::create_dir_all(&root).unwrap();
    let mut commands = StaticCommands::new();
    // The Windows runner ships `python`; Linux distributions usually only
    // provide `python3`.
    let python = if cfg!(windows) { "python" } else { "python3" };
    commands.insert(
        "py",
        CommandLine {
            program: python.into(),
            args: vec!["-c".into(), STDIO_AGENT.into()],
            env: Vec::new(),
        },
    );
    let agents: Arc<dyn AgentFactory> = Arc::new(StdioAgentFactory::new(commands));
    let mut config = GatewayConfig::new(agents, Arc::new(MapAuthenticator::single(TOKEN, DEVICE)));
    config.local_addr = "127.0.0.1:0".parse().unwrap();
    config.remote_addr = "127.0.0.1:0".parse().unwrap();
    config.log_dir = dir.join("logs");
    config.replay_dir = dir.join("replay");
    config.keepalive = Duration::from_secs(3600);
    config.allowed_roots = Some(vec![root.clone()]);
    let gateway = Gateway::start(config).await.unwrap();
    let body = json!({"agentId":"py","cwd": root, "mode":"acp"}).to_string();
    let (status, text) = http(
        gateway.local_addr(),
        "POST",
        "/v1/runtimes",
        Some(TOKEN),
        Some(&body),
    )
    .await;
    assert_eq!(status, 201, "{text}");
    let created: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(created["loadSession"], false);
    let id = created["id"].as_str().unwrap();
    let mut phone = connect_stream(gateway.local_addr(), id, Some(0), Some(TOKEN)).await;
    send_json(
        &mut phone,
        &json!({"t":"acp","msg":{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"sess_py","prompt":[]}}}),
    )
    .await;
    let frames = frames_until(&mut phone, |frame| stop_reason(frame) == Some("end_turn")).await;
    assert!(frames.iter().any(|frame| {
        frame
            .pointer("/msg/params/update/content/text")
            .and_then(|v| v.as_str())
            == Some("from-stdio")
    }));
    let log = std::fs::read_dir(dir.join("logs").join("runtimes"));
    assert!(log.is_ok());
    gateway.shutdown().await;
}

const STDIO_AGENT: &str = r#"
import json, sys
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":False},"agentInfo":{"name":"py","version":"0"}}})
    elif method == "session/prompt":
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_py","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"from-stdio"}}}})
        send({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}})
"#;
