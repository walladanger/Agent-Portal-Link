use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentlink_pairing::protocol_shim::{DeviceInfo, RedeemRequest};
use agentlink_pairing::{
    redact, AuthenticatedDevice, BufferAudit, BufferLog, DevicePairing, FileAudit,
    FixedPairingCode, ManualClock, MemoryPepper, PairingBuilder, PairingConfig, PairingService,
};
use tokio::time::timeout;

fn phone(name: &str, install_id: Option<&str>) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        install_id: install_id.map(str::to_owned),
        device_id: None,
        platform: Some("android".into()),
        app_version: Some("1.0.0".into()),
    }
}

fn service_with_clock(
    clock: Arc<ManualClock>,
) -> (PairingService, Arc<BufferAudit>, Arc<BufferLog>) {
    let audit = Arc::new(BufferAudit::new());
    let log = Arc::new(BufferLog::new());
    let service = PairingBuilder::memory()
        .clock(clock)
        .audit(audit.clone())
        .log(log.clone())
        .config(PairingConfig {
            pc_name: "DESKTOP-TTH7BLV".into(),
            hub_id: Some("11111111-1111-4111-8111-111111111111".into()),
            ..PairingConfig::default()
        })
        .build()
        .unwrap();
    (service, audit, log)
}

#[test]
fn default_timeouts_match_the_spec() {
    let config = PairingConfig::default();
    assert_eq!(config.code_ttl, Duration::from_secs(5 * 60));
    assert_eq!(config.token_ttl, Duration::from_secs(90 * 24 * 60 * 60));
    assert_eq!(config.failure_limit, 5);
    assert_eq!(config.failure_window, Duration::from_secs(60));
    assert_eq!(config.lockout, Duration::from_secs(10 * 60));
    assert_eq!(config.ws_auth_timeout, Duration::from_secs(5));
}

#[test]
fn reusing_a_redeemed_code_returns_expired_and_the_token_is_not_stored_raw() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (service, audit, log) = service_with_clock(clock);
    let issued = service.issue_code().unwrap();
    let ip: IpAddr = "203.0.113.8".parse().unwrap();
    let first = service
        .redeem(
            ip,
            RedeemRequest {
                hcode: issued.code.clone(),
                device: phone("Pixel 8", Some("install-pixel")),
            },
        )
        .unwrap();
    assert!(first.token.starts_with("alk_"));
    assert_eq!(first.hub_id, "11111111-1111-4111-8111-111111111111");
    assert!(format!("{first:?}").contains("[redacted]"));
    assert!(!format!("{first:?}").contains(&first.token));

    let again = service.redeem(
        ip,
        RedeemRequest {
            hcode: issued.code.clone(),
            device: phone("Pixel 8", Some("install-pixel")),
        },
    );
    let err = again.expect_err("second redeem must fail");
    assert_eq!(err.to_string(), "expired");

    let authed = service.authenticate(&first.token).unwrap();
    assert_eq!(authed.device_id, first.device_id);
    assert!(audit
        .events()
        .iter()
        .any(|event| event.kind.as_str() == "pair"));
    let rendered = log.text();
    assert!(!rendered.contains(&issued.code));
    assert!(!rendered.contains(&first.token));
}

#[test]
fn six_bad_codes_lock_the_address_for_ten_minutes_without_burning_a_real_code() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (service, _, _) = service_with_clock(clock.clone());
    let issued = service.issue_code().unwrap();
    let attacker: IpAddr = "198.51.100.10".parse().unwrap();
    let other: IpAddr = "198.51.100.11".parse().unwrap();
    for n in 1..=5 {
        let err = service
            .redeem(
                attacker,
                RedeemRequest {
                    hcode: format!("not-a-real-code-{n}"),
                    device: phone("nope", None),
                },
            )
            .expect_err("bad code");
        assert_eq!(err.to_string(), "invalid", "attempt {n}");
    }
    let locked = service
        .redeem(
            attacker,
            RedeemRequest {
                hcode: "still-wrong".into(),
                device: phone("nope", None),
            },
        )
        .expect_err("sixth failure locks");
    match locked {
        agentlink_pairing::RedeemError::Locked { retry_after_secs } => {
            assert_eq!(retry_after_secs, 600);
        }
        other => panic!("expected lockout, got {other}"),
    }
    // A valid code from the locked address is refused and remains usable afterwards.
    let held = service
        .redeem(
            attacker,
            RedeemRequest {
                hcode: issued.code.clone(),
                device: phone("Pixel", Some("install-held")),
            },
        )
        .expect_err("lockout blocks a valid code");
    assert!(matches!(
        held,
        agentlink_pairing::RedeemError::Locked { .. }
    ));

    let other_ok = service
        .redeem(
            other,
            RedeemRequest {
                hcode: issued.code.clone(),
                device: phone("Other phone", Some("install-other")),
            },
        )
        .expect("a different address is not locked");
    assert!(service.authenticate(&other_ok.token).is_ok());

    clock.advance(Duration::from_secs(10 * 60 + 1));
    let issued_again = service.issue_code().unwrap();
    service
        .redeem(
            attacker,
            RedeemRequest {
                hcode: issued_again.code,
                device: phone("After lockout", Some("install-after")),
            },
        )
        .expect("lockout ends after 10 minutes");
}

#[test]
fn revoke_disconnects_a_socket_within_one_second_and_the_token_then_401s() {
    let service = PairingService::memory();
    let issued = service.issue_code().unwrap();
    let ip: IpAddr = "192.0.2.5".parse().unwrap();
    let paired = service
        .redeem(
            ip,
            RedeemRequest {
                hcode: issued.code,
                device: phone("Pixel", Some("install-revoke")),
            },
        )
        .unwrap();
    let mut lease = service.register_socket(&paired.device_id).unwrap();
    let started = Instant::now();
    let service_for_revoke = service.clone();
    let device_id = paired.device_id.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        service_for_revoke.revoke(&device_id, "tray").unwrap();
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        timeout(Duration::from_secs(1), lease.revoked())
            .await
            .expect("socket closed within 1s");
    });
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(lease.is_revoked());
    let err = service.authenticate(&paired.token).unwrap_err();
    assert_eq!(err.to_string(), "revoked");
}

#[test]
fn same_install_id_replaces_the_token_instead_of_adding_a_device() {
    let service = PairingService::memory();
    let ip: IpAddr = "192.0.2.9".parse().unwrap();
    let first_code = service.issue_code().unwrap();
    let first = service
        .redeem(
            ip,
            RedeemRequest {
                hcode: first_code.code,
                device: phone("Pixel", Some("same-phone")),
            },
        )
        .unwrap();
    let second_code = service.issue_code().unwrap();
    let second = service
        .redeem(
            ip,
            RedeemRequest {
                hcode: second_code.code,
                device: phone("Pixel renamed", Some("same-phone")),
            },
        )
        .unwrap();
    assert_eq!(first.device_id, second.device_id);
    assert!(service.authenticate(&first.token).is_err());
    let authed: AuthenticatedDevice = service.authenticate(&second.token).unwrap();
    assert_eq!(authed.name, "Pixel renamed");
    assert_eq!(service.list_devices(true).unwrap().len(), 1);
}

#[test]
fn expired_code_is_rejected_and_sqlite_round_trips() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (service, _, _) = service_with_clock(clock.clone());
    let issued = service.issue_code().unwrap();
    clock.advance(Duration::from_secs(5 * 60 + 1));
    let err = service
        .redeem(
            "192.0.2.20".parse().unwrap(),
            RedeemRequest {
                hcode: issued.code,
                device: phone("Late", None),
            },
        )
        .unwrap_err();
    assert_eq!(err.to_string(), "expired");

    let dir = agentlink_scratch::private_scratch_root().join(format!(
        "agentlink-pairing-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("hub.db");
    let pepper = Arc::new(MemoryPepper::random());
    let opened = PairingBuilder::sqlite(&db)
        .pepper(pepper.clone())
        .audit(Arc::new(BufferAudit::new()))
        .log(Arc::new(BufferLog::new()))
        .config(PairingConfig {
            hub_id: Some("22222222-2222-4222-8222-222222222222".into()),
            pc_name: "DESKTOP-TTH7BLV".into(),
            ..PairingConfig::default()
        })
        .build()
        .unwrap();
    let issued = opened.issue_code().unwrap();
    drop(opened);
    let reopened = PairingBuilder::sqlite(&db)
        .pepper(pepper)
        .audit(Arc::new(FileAudit::in_dir(&dir)))
        .log(Arc::new(BufferLog::new()))
        .config(PairingConfig {
            hub_id: Some("should-not-replace".into()),
            ..PairingConfig::default()
        })
        .build()
        .unwrap();
    assert_eq!(reopened.hub_id(), "22222222-2222-4222-8222-222222222222");
    let paired = reopened
        .redeem(
            "192.0.2.30".parse().unwrap(),
            RedeemRequest {
                hcode: issued.code.clone(),
                device: phone("SQLite", Some("install-sqlite")),
            },
        )
        .unwrap();
    assert!(reopened.authenticate(&paired.token).is_ok());
    let audit = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
    assert!(audit.contains("\"kind\":\"pair\""));
    assert!(!audit.contains(&issued.code));
    assert!(!audit.contains(&paired.token));
    assert!(redact(&format!("token {}", paired.token)).contains("[redacted]"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn http_redeem_reuse_and_revoke_self() {
    let service = PairingService::memory();
    let app = agentlink_pairing::router(service.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let issued = service.issue_code().unwrap();
    let body = serde_json::json!({
        "hcode": issued.code,
        "device": {"name": "Pixel", "installId": "http-install", "platform": "android"}
    })
    .to_string();
    let (status, text) = http(addr, "POST", "/v1/pair/redeem", None, Some(&body)).await;
    assert_eq!(status, 200, "{text}");
    let paired: serde_json::Value = serde_json::from_str(&text).unwrap();
    let token = paired["token"].as_str().unwrap().to_owned();
    let device_id = paired["deviceId"].as_str().unwrap().to_owned();

    let (status, text) = http(addr, "POST", "/v1/pair/redeem", None, Some(&body)).await;
    assert_eq!(status, 401, "{text}");
    let error: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(error["error"], "expired");

    let (status, text) = http(
        addr,
        "GET",
        "/v1/devices",
        Some(&format!("Bearer {token}")),
        None,
    )
    .await;
    assert_eq!(status, 200, "{text}");
    let listed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(listed["devices"][0]["self"], true);

    let (status, _) = http(
        addr,
        "DELETE",
        "/v1/devices/dev_someone_else",
        Some(&format!("Bearer {token}")),
        None,
    )
    .await;
    assert_eq!(status, 403);

    let (status, _) = http(
        addr,
        "DELETE",
        &format!("/v1/devices/{device_id}"),
        Some(&format!("Bearer {token}")),
        None,
    )
    .await;
    assert_eq!(status, 204);

    let (status, _) = http(
        addr,
        "GET",
        "/v1/devices",
        Some(&format!("Bearer {token}")),
        None,
    )
    .await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn websocket_header_auth_disconnects_on_revoke_and_first_frame_auth_works() {
    let service = PairingBuilder::memory()
        .config(PairingConfig {
            ws_auth_timeout: Duration::from_millis(400),
            ..PairingConfig::default()
        })
        .build()
        .unwrap();
    let app = agentlink_pairing::router(service.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let issued = service.issue_code().unwrap();
    let paired = service
        .redeem(
            "127.0.0.1".parse().unwrap(),
            RedeemRequest {
                hcode: issued.code,
                device: phone("WS", Some("ws-install")),
            },
        )
        .unwrap();

    let mut request = format!("ws://{addr}/v1/events")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", paired.token).parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let ready = next_text(&mut socket).await;
    assert!(ready.contains("ready"), "{ready}");
    let started = Instant::now();
    service.revoke(&paired.device_id, "test").unwrap();
    let revoked = next_text(&mut socket).await;
    assert!(revoked.contains("revoked"), "{revoked}");
    assert!(started.elapsed() < Duration::from_secs(1));

    let issued = service.issue_code().unwrap();
    let paired = service
        .redeem(
            "127.0.0.1".parse().unwrap(),
            RedeemRequest {
                hcode: issued.code,
                device: phone("WS2", Some("ws-install-2")),
            },
        )
        .unwrap();
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/events"))
        .await
        .unwrap();
    use futures_util::SinkExt;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Binary(
            vec![1, 2, 3].into(),
        ))
        .await
        .unwrap();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            format!(r#"{{"t":"auth","token":"{}"}}"#, paired.token).into(),
        ))
        .await
        .unwrap();
    let ready = next_text(&mut socket).await;
    assert!(ready.contains("ready"), "{ready}");

    let (mut late, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/events"))
        .await
        .unwrap();
    let closed = timeout(Duration::from_secs(2), late.next()).await;
    assert!(closed.is_ok(), "auth timeout should close the socket");
}

use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

async fn next_text(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> String {
    while let Some(message) = socket.next().await {
        match message.unwrap() {
            tokio_tungstenite::tungstenite::Message::Text(text) => return text.to_string(),
            tokio_tungstenite::tungstenite::Message::Close(_) => return "close".into(),
            _ => continue,
        }
    }
    String::new()
}

async fn http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = body.unwrap_or("");
    let auth = bearer
        .map(|token| format!("Authorization: {token}\r\n"))
        .unwrap_or_default();
    let content_type = if body.is_empty() {
        String::new()
    } else {
        "Content-Type: application/json\r\n".to_owned()
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{auth}{content_type}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf);
    let (head, response_body) = text.split_once("\r\n\r\n").unwrap_or(("", ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    (status, response_body.to_owned())
}

#[test]
fn fixed_pairing_code_is_the_one_that_redeems() {
    let code = "fixedPairingCodeValue123456";
    let service = PairingBuilder::memory()
        .entropy(Arc::new(FixedPairingCode { code: code.into() }))
        .build()
        .unwrap();
    let issued = service.issue_code().unwrap();
    assert_eq!(issued.code, code);
}
