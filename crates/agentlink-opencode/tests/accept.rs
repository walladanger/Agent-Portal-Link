use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentlink_opencode::protocol_shim::{LinkMode, PairStage, PairStartParams};
use agentlink_opencode::{
    build_link, looks_like_standalone_serve, normalize_public, parse_pair_output, render_qr_png,
    render_qr_svg, yellow_console, AddDeviceService, CommandOutput, ConfigBackup, FolderBackup,
    LinkParts, OpenCodeCli, OpenCodeService, OpenCodeSettings, ProcessCli, RecordingBackup,
    ScriptedCli, StaticProcesses, HUB_VERSION, SCHEME,
};
use agentlink_pairing::protocol_shim::{DeviceInfo, RedeemRequest};
use agentlink_pairing::{
    BufferLog, DevicePairing, FixedPairingCode, LogSink, ManualClock, PairingBuilder,
    PairingConfig, PairingService,
};

const OPENCODE_CODE: &str = "oneTimeCode_1234567890ab";
const HUB_CODE: &str = "hubCodeValue_fixed_160bits";
const HUB_ID: &str = "11111111-1111-4111-8111-111111111111";
const NOW_MS: i64 = 1_700_000_000_000;

fn fixture() -> String {
    format!(
        "
  Open a link to connect. Links work once and expire in 5 minutes.

  https://opencode.example.com/auth/connect/{OPENCODE_CODE}

  \u{2588}\u{2580}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2580}
"
    )
}

fn scripted(log_calls: Arc<Mutex<Vec<Vec<String>>>>) -> ScriptedCli {
    let calls = log_calls;
    ScriptedCli::new(move |args| {
        let _ = &calls;
        if args.first().map(String::as_str) == Some("pair") {
            CommandOutput {
                status: 0,
                stdout: fixture(),
                stderr: String::new(),
            }
        } else if args.first().map(String::as_str) == Some("--version")
            || args == ["--version".to_owned()].as_slice()
        {
            CommandOutput {
                status: 0,
                stdout: "2.2.6\n".into(),
                stderr: String::new(),
            }
        } else if args.get(1).map(String::as_str) == Some("status") {
            CommandOutput {
                status: 0,
                stdout: "http://127.0.0.1:28894\n".into(),
                stderr: String::new(),
            }
        } else if args.get(1).map(String::as_str) == Some("get") {
            CommandOutput {
                status: 0,
                stdout: "127.0.0.1\n".into(),
                stderr: String::new(),
            }
        } else if args.first().map(String::as_str) == Some("debug") {
            CommandOutput {
                status: 0,
                stdout: "C:\\Users\\me\\.config\\opencode\\config.json\n".into(),
                stderr: String::new(),
            }
        } else {
            CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            }
        }
    })
}

fn pairing() -> PairingService {
    let clock = Arc::new(ManualClock::new(NOW_MS));
    PairingBuilder::memory()
        .clock(clock)
        .entropy(Arc::new(FixedPairingCode {
            code: HUB_CODE.into(),
        }))
        .config(PairingConfig {
            pc_name: "DESKTOP-TTH7BLV".into(),
            hub_id: Some(HUB_ID.into()),
            ..PairingConfig::default()
        })
        .build()
        .unwrap()
}

fn opencode(
    cli: Arc<ScriptedCli>,
    log: Arc<BufferLog>,
    backup: Arc<dyn ConfigBackup>,
    processes: Vec<String>,
    external: Option<&str>,
) -> OpenCodeService {
    let cli_dyn: Arc<dyn OpenCodeCli> = cli;
    OpenCodeService::new(
        cli_dyn,
        OpenCodeSettings {
            external_url: external.map(str::to_owned),
            ..OpenCodeSettings::default()
        },
        backup,
        log,
        Arc::new(StaticProcesses { lines: processes }),
    )
}

/// Models the spec's description of today's `lib/pairing/universal.ts`.
/// Not executed against the phone repository.
fn todays_opencode_parser(link: &str) -> Result<(String, String), &'static str> {
    let query = link.split_once('?').ok_or("no query")?.1;
    let mut version = None;
    let mut kind = None;
    let mut url = None;
    let mut code = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').ok_or("bad param")?;
        let value = urlencoding::decode(value)
            .map_err(|_| "decode")?
            .into_owned();
        match key {
            "v" => version = Some(value),
            "type" => kind = Some(value),
            "url" if url.is_none() => url = Some(value),
            "code" | "pair" if code.is_none() => code = Some(value),
            _ => {}
        }
    }
    let version: u32 = version.ok_or("v")?.parse().map_err(|_| "v")?;
    if version > 1 {
        return Err("unsupportedVersion");
    }
    if kind.as_deref() != Some("opencode") {
        return Err("type");
    }
    Ok((url.ok_or("url")?, code.ok_or("code")?))
}

#[test]
fn fixture_parses_and_redacts() {
    let log = BufferLog::new();
    let parsed = parse_pair_output(&fixture(), "https://opencode.example.com").unwrap();
    assert_eq!(parsed.code, OPENCODE_CODE);
    log.record(&fixture());
    let text = log.text();
    assert!(text.contains("[redacted]"), "{text}");
    assert!(!text.contains(OPENCODE_CODE), "{text}");
}

#[test]
fn todays_parser_reads_the_combined_link_and_rejects_v2() {
    let hubs = vec!["https://agentlink.example.com".into()];
    let combined = build_link(&LinkParts {
        mode: LinkMode::Combined,
        opencode_url: Some("https://opencode.example.com"),
        opencode_code: Some(OPENCODE_CODE),
        hub_urls: &hubs,
        hcode: Some(HUB_CODE),
        hub_id: HUB_ID,
        pc_name: "DESKTOP-TTH7BLV",
        exp: 1_795_000_000,
    })
    .unwrap();
    assert!(combined.starts_with(SCHEME));
    assert!(combined.contains("v=1"));
    assert!(combined.contains("type=opencode"));
    let (url, code) = todays_opencode_parser(&combined).unwrap();
    assert_eq!(url, "https://opencode.example.com");
    assert_eq!(code, OPENCODE_CODE);

    let hub_only = build_link(&LinkParts {
        mode: LinkMode::Hub,
        opencode_url: None,
        opencode_code: None,
        hub_urls: &hubs,
        hcode: Some(HUB_CODE),
        hub_id: HUB_ID,
        pc_name: "DESKTOP-TTH7BLV",
        exp: 1_795_000_000,
    })
    .unwrap();
    assert!(hub_only.contains(&format!("v={HUB_VERSION}")));
    assert_eq!(todays_opencode_parser(&hub_only), Err("unsupportedVersion"));
}

#[test]
fn qr_round_trip_contains_the_combined_link() {
    let hubs = vec!["https://agentlink.example.com".into()];
    let link = build_link(&LinkParts {
        mode: LinkMode::Combined,
        opencode_url: Some("https://opencode.example.com"),
        opencode_code: Some(OPENCODE_CODE),
        hub_urls: &hubs,
        hcode: Some(HUB_CODE),
        hub_id: HUB_ID,
        pc_name: "DESKTOP-TTH7BLV",
        exp: 1_795_000_000,
    })
    .unwrap();
    let png = render_qr_png(&link).unwrap();
    let image = image::load_from_memory(&png).unwrap().to_luma8();
    let mut prepared = rqrr::PreparedImage::prepare(image);
    let grids = prepared.detect_grids();
    assert!(!grids.is_empty(), "qr detector found no grid");
    let (_meta, content) = grids[0].decode().expect("decode qr");
    assert_eq!(content, link);
    let svg = render_qr_svg(&link).unwrap();
    assert!(svg.contains("<svg"));
    assert!(!svg.contains(OPENCODE_CODE));
    assert!(!svg.contains(HUB_CODE));
}

#[tokio::test]
async fn add_device_combined_qr_matches_todays_parser_and_hides_the_code() {
    let log = Arc::new(BufferLog::new());
    let cli = Arc::new(scripted(Arc::new(Mutex::new(Vec::new()))));
    let backup = Arc::new(RecordingBackup::default());
    let opencode = opencode(
        cli.clone(),
        log.clone(),
        backup,
        Vec::new(),
        Some("https://opencode.example.com"),
    );
    let pairing = pairing();
    let add = AddDeviceService::new(pairing.clone(), opencode);
    let mut progress = add.subscribe();
    let result = add
        .start(PairStartParams {
            include_open_code: true,
            link_mode: Some(LinkMode::Combined),
            addresses: vec!["https://agentlink.example.com".into()],
        })
        .await
        .unwrap();
    let exp = (NOW_MS + 5 * 60 * 1000) / 1000;
    let hubs = vec!["https://agentlink.example.com".into()];
    let expected = build_link(&LinkParts {
        mode: LinkMode::Combined,
        opencode_url: Some("https://opencode.example.com"),
        opencode_code: Some(OPENCODE_CODE),
        hub_urls: &hubs,
        hcode: Some(HUB_CODE),
        hub_id: HUB_ID,
        pc_name: "DESKTOP-TTH7BLV",
        exp,
    })
    .unwrap();
    assert_eq!(result.qr_svg, render_qr_svg(&expected).unwrap());
    assert!(!result.qr_svg.contains(OPENCODE_CODE));
    assert!(!result.qr_svg.contains(HUB_CODE));
    let (url, code) = todays_opencode_parser(&expected).unwrap();
    assert_eq!(url, "https://opencode.example.com");
    assert_eq!(code, OPENCODE_CODE);
    let text = log.text();
    assert!(text.contains("[redacted]"), "{text}");
    assert!(!text.contains(OPENCODE_CODE), "{text}");
    assert!(!text.contains(HUB_CODE), "{text}");
    assert!(cli
        .calls()
        .iter()
        .any(|call| call.first().map(String::as_str) == Some("pair")));
    assert!(cli
        .calls()
        .iter()
        .all(|call| call.first().map(String::as_str) != Some("cmd.exe")));

    let waiting = progress.try_recv().unwrap();
    assert_eq!(waiting.stage, PairStage::Waiting);

    pairing
        .redeem(
            "203.0.113.4".parse().unwrap(),
            RedeemRequest {
                hcode: HUB_CODE.into(),
                device: DeviceInfo {
                    name: "Pixel 8".into(),
                    install_id: Some("pixel".into()),
                    device_id: None,
                    platform: Some("android".into()),
                    app_version: None,
                },
            },
        )
        .unwrap();
    add.poll();
    assert_eq!(progress.try_recv().unwrap().stage, PairStage::HubRedeemed);
    let done = progress.try_recv().unwrap();
    assert_eq!(done.stage, PairStage::Done);
    assert_eq!(done.device_name.as_deref(), Some("Pixel 8"));
    add.undo(done.device_id.as_deref().unwrap()).unwrap();
}

#[tokio::test]
async fn include_opencode_off_is_a_v2_hub_link() {
    let log = Arc::new(BufferLog::new());
    let cli = Arc::new(scripted(Arc::new(Mutex::new(Vec::new()))));
    let opencode = opencode(
        cli.clone(),
        log,
        Arc::new(RecordingBackup::default()),
        Vec::new(),
        Some("https://opencode.example.com"),
    );
    let pairing = pairing();
    let add = AddDeviceService::new(pairing, opencode);
    let result = add
        .start(PairStartParams {
            include_open_code: false,
            link_mode: None,
            addresses: vec![
                "https://agentlink.example.com".into(),
                "http://192.168.1.20:18765".into(),
            ],
        })
        .await
        .unwrap();
    let hubs = vec![
        "https://agentlink.example.com".into(),
        "http://192.168.1.20:18765".into(),
    ];
    let expected = build_link(&LinkParts {
        mode: LinkMode::Hub,
        opencode_url: None,
        opencode_code: None,
        hub_urls: &hubs,
        hcode: Some(HUB_CODE),
        hub_id: HUB_ID,
        pc_name: "DESKTOP-TTH7BLV",
        exp: (NOW_MS + 5 * 60 * 1000) / 1000,
    })
    .unwrap();
    assert_eq!(result.qr_svg, render_qr_svg(&expected).unwrap());
    assert_eq!(todays_opencode_parser(&expected), Err("unsupportedVersion"));
    assert!(cli
        .calls()
        .iter()
        .all(|call| call.first().map(String::as_str) != Some("pair")));
}

#[tokio::test]
async fn repair_requires_a_device_token_and_does_not_log_the_code() {
    let log = Arc::new(BufferLog::new());
    let cli = Arc::new(scripted(Arc::new(Mutex::new(Vec::new()))));
    let opencode = opencode(
        cli,
        log.clone(),
        Arc::new(RecordingBackup::default()),
        Vec::new(),
        Some("https://opencode.example.com"),
    );
    let pairing = pairing();
    let issued = pairing.issue_code().unwrap();
    let paired = pairing
        .redeem(
            "192.0.2.8".parse().unwrap(),
            RedeemRequest {
                hcode: issued.code,
                device: DeviceInfo {
                    name: "Pixel".into(),
                    install_id: Some("repair-phone".into()),
                    device_id: None,
                    platform: None,
                    app_version: None,
                },
            },
        )
        .unwrap();
    let app = agentlink_opencode::router(pairing, opencode);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (status, _) = http(addr, "POST", "/v1/opencode/repair", None, "{}").await;
    assert_eq!(status, 401);
    let (status, body) = http(
        addr,
        "POST",
        "/v1/opencode/repair",
        Some(&format!("Bearer {}", paired.token)),
        "{}",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["code"], OPENCODE_CODE);
    assert_eq!(parsed["url"], "https://opencode.example.com");
    let text = log.text();
    assert!(text.contains("[redacted]"), "{text}");
    assert!(!text.contains(OPENCODE_CODE), "{text}");
}

#[tokio::test]
async fn switch_backs_up_before_it_changes_the_service() {
    let log = Arc::new(BufferLog::new());
    let cli = Arc::new(scripted(Arc::new(Mutex::new(Vec::new()))));
    let calls = cli.calls_handle();
    let backup = Arc::new(OrderingBackup {
        calls: calls.clone(),
        saw: std::sync::atomic::AtomicBool::new(false),
    });
    let service = opencode(
        cli.clone(),
        log,
        backup.clone(),
        vec!["opencode serve --hostname 0.0.0.0 --port 4096".into()],
        Some("https://opencode.example.com"),
    );
    let report = service.detect().await.unwrap();
    assert!(report.installed);
    assert_eq!(report.version.unwrap().raw, "2.2.6");
    assert!(report.service_running);
    assert!(report.pairing_available);
    assert!(report.standalone_warning.is_some());
    assert!(looks_like_standalone_serve(
        "opencode serve --hostname 0.0.0.0 --port 4096"
    ));

    let stopped = opencode(
        Arc::new(ScriptedCli::new(|args| {
            if args.first().map(String::as_str) == Some("--version") {
                CommandOutput {
                    status: 0,
                    stdout: "2.2.6\n".into(),
                    stderr: String::new(),
                }
            } else if args.get(1).map(String::as_str) == Some("status") {
                CommandOutput {
                    status: 1,
                    stdout: String::new(),
                    stderr: String::new(),
                }
            } else {
                CommandOutput {
                    status: 0,
                    stdout: "C:\\tmp\\opencode.json\n".into(),
                    stderr: String::new(),
                }
            }
        })),
        Arc::new(BufferLog::new()),
        Arc::new(RecordingBackup::default()),
        vec!["opencode.exe serve --port 4096".into()],
        None,
    );
    let report = stopped.detect().await.unwrap();
    assert!(!report.pairing_available);
    assert!(report.standalone_warning.unwrap().contains("standalone"));

    service.apply_switch("127.0.0.1").await.unwrap();
    assert!(backup.saw.load(std::sync::atomic::Ordering::SeqCst));
    let argv = cli.calls();
    let set_at = argv
        .iter()
        .position(|call| call.get(1).map(String::as_str) == Some("set"))
        .unwrap();
    let debug_at = argv
        .iter()
        .position(|call| call.first().map(String::as_str) == Some("debug"))
        .unwrap();
    assert!(debug_at < set_at);
}

#[test]
fn folder_backup_writes_a_manifest_before_the_bytes_change() {
    let root = agentlink_scratch::private_scratch_root().join(format!(
        "agentlink-backup-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let source = root.join("config.json");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(&source, b"{\"hostname\":\"127.0.0.1\"}").unwrap();
    let backup = FolderBackup::new(root.join("backups"));
    let receipt = backup
        .backup_file(
            &source,
            "switch standalone opencode serve to the shared service",
        )
        .unwrap();
    let manifest = std::fs::read_to_string(receipt.directory.join("manifest.json")).unwrap();
    assert!(manifest.contains("switch standalone"));
    assert!(manifest.contains("sha256"));
    std::fs::write(&source, b"changed").unwrap();
    let copied = std::fs::read_dir(&receipt.directory)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .find(|entry| entry.file_name() != "manifest.json")
        .unwrap();
    assert_eq!(
        std::fs::read(copied.path()).unwrap(),
        b"{\"hostname\":\"127.0.0.1\"}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn yellow_console_is_not_how_pair_is_captured() {
    let command = yellow_console(
        "Pair OpenCode",
        "opencode pair --url https://opencode.example.com",
    );
    assert!(command.command_line.contains("color E0"));
    assert!(command.title.starts_with("Agent Link - "));
    assert!(normalize_public("http://127.0.0.1:28894").is_err());
}

#[tokio::test]
async fn process_cli_captures_stdout_without_a_shell() {
    // `echo` is a shell builtin on Windows, so use a real executable there.
    let (program, args): (&str, &[&str]) = if cfg!(windows) {
        ("cmd.exe", &["/C", "echo", "hello-agentlink"])
    } else {
        ("echo", &["hello-agentlink"])
    };
    let cli = ProcessCli::new(program);
    let output = cli.run(args, Duration::from_secs(5)).await.unwrap();
    assert_eq!(output.status, 0);
    assert!(output.stdout.contains("hello-agentlink"));
}

struct OrderingBackup {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    saw: std::sync::atomic::AtomicBool,
}

impl ConfigBackup for OrderingBackup {
    fn backup_file(
        &self,
        path: &std::path::Path,
        reason: &str,
    ) -> Result<agentlink_opencode::BackupReceipt, agentlink_opencode::OpenCodeError> {
        let calls = self.calls.lock().expect("calls");
        assert!(
            calls
                .iter()
                .all(|call| call.get(1).map(String::as_str) != Some("set")),
            "backup ran after service set: {calls:?}"
        );
        assert!(reason.contains("shared service"));
        assert!(path.to_string_lossy().contains("config"));
        self.saw.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(agentlink_opencode::BackupReceipt {
            directory: std::path::PathBuf::from("recorded"),
            source: path.to_path_buf(),
            absent: true,
        })
    }
}

async fn http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &str,
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let auth = bearer
        .map(|token| format!("Authorization: {token}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf);
    let (head, response) = text.split_once("\r\n\r\n").unwrap_or(("", ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    (status, response.to_owned())
}
