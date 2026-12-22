use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentlink_agents::{
    AgentCatalog, AgentRegistry, AgentsError, ImportOutcome, PathContext, RegistryConfig,
};

fn scratch() -> PathBuf {
    let dir = agentlink_scratch::private_scratch_root().join(format!(
        "agentlink-agents-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn paths(root: &Path) -> PathContext {
    PathContext {
        app_data: root.join("app"),
        local_app_data: root.join("local"),
        user_profile: root.join("home"),
        program_files: None,
        debugging_logs_root: None,
    }
}

/// TOML basic strings treat `\` as an escape. Use forward slashes so a
/// Windows path can be embedded in a manifest fixture.
fn toml_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn fixture_agent() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-acp-agent"))
}

fn write_exec(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }
}

struct ErrorCounter(Arc<AtomicUsize>);

impl tracing::Subscriber for ErrorCounter {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::ERROR
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::ERROR {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn missing_binary_is_not_installed_and_logs_no_error() {
    let root = scratch();
    let errors = Arc::new(AtomicUsize::new(0));
    let registry = AgentRegistry::open(RegistryConfig {
        paths: paths(&root),
        version_timeout: Duration::from_millis(200),
        probe_timeout: Duration::from_millis(200),
        scan_interval: Duration::from_secs(600),
        path_dirs: Some(Vec::new()),
    })
    .unwrap();
    let counter = ErrorCounter(Arc::clone(&errors));
    tracing::subscriber::with_default(counter, || {
        registry.rescan().unwrap();
    });
    let gemini = registry
        .list_agents()
        .agents
        .into_iter()
        .find(|agent| agent.id == "gemini")
        .unwrap();
    assert_eq!(gemini.status, "not installed");
    assert!(gemini.version.is_none());
    assert!(gemini.path.is_none());
    assert_eq!(errors.load(Ordering::SeqCst), 0);
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn gemini_on_path_is_ready_with_its_version() {
    let root = scratch();
    let bin = root.join("bin");
    write_exec(
        &bin.join("gemini"),
        "#!/bin/sh\nprintf 'gemini version 0.71.1\\n'\n",
    );
    let registry = AgentRegistry::open(RegistryConfig {
        paths: paths(&root),
        version_timeout: Duration::from_secs(2),
        probe_timeout: Duration::from_secs(2),
        scan_interval: Duration::from_secs(600),
        path_dirs: Some(vec![bin]),
    })
    .unwrap();
    let gemini = registry.get("gemini").unwrap();
    assert_eq!(gemini.status.as_str(), "ready");
    assert_eq!(gemini.version.as_deref(), Some("gemini version 0.71.1"));
    let item = registry
        .list_agents()
        .agents
        .into_iter()
        .find(|agent| agent.id == "gemini")
        .unwrap();
    assert_eq!(item.status, "ready");
    assert_eq!(item.protocol, "acp");
    assert_eq!(item.install_hint, "npm install -g @google/gemini-cli");
    let summary = registry.section_summary();
    assert_eq!(summary.ready, 1);
    assert_eq!(summary.summary, "1 ready");
    assert_eq!(summary.badge.unwrap().count, 5);
    let _ = fs::remove_dir_all(&root);
}

/// Windows cannot execute a shell-script fixture. Use the crate's real ACP
/// fixture binary so the same locate -> version-probe path is covered.
#[cfg(windows)]
#[test]
fn gemini_on_path_is_ready_with_its_version() {
    let root = scratch();
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(fixture_agent(), bin.join("gemini.exe")).unwrap();
    let registry = AgentRegistry::open(RegistryConfig {
        paths: paths(&root),
        version_timeout: Duration::from_secs(2),
        probe_timeout: Duration::from_secs(2),
        scan_interval: Duration::from_secs(600),
        path_dirs: Some(vec![bin]),
    })
    .unwrap();
    let gemini = registry.get("gemini").unwrap();
    assert_eq!(gemini.status.as_str(), "ready");
    assert_eq!(gemini.version.as_deref(), Some("fake-acp 0.0.1"));
    let item = registry
        .list_agents()
        .agents
        .into_iter()
        .find(|agent| agent.id == "gemini")
        .unwrap();
    assert_eq!(item.status, "ready");
    assert_eq!(item.protocol, "acp");
    assert_eq!(item.install_hint, "npm install -g @google/gemini-cli");
    let summary = registry.section_summary();
    assert_eq!(summary.ready, 1);
    assert_eq!(summary.summary, "1 ready");
    assert_eq!(summary.badge.unwrap().count, 5);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn version_probe_kills_a_hung_command() {
    let root = scratch();
    let program = fixture_agent();
    let pid_file = root.join("hung.pid");
    let manifest = format!(
        r#"
id = "hung"
display_name = "Hung"
protocol = "acp"
detect.commands = ["{program}"]
detect.version_args = ["--hang", "--pid-file", "{pid}"]
launch.command = "{program}"
launch.args = []
launch.cwd = "project"
status = "stable"
install.hint = "echo hung"
permissions.default = "ask"
"#,
        program = toml_path(&program),
        pid = toml_path(&pid_file),
    );
    fs::create_dir_all(paths(&root).agents_dir()).unwrap();
    fs::write(paths(&root).agents_dir().join("hung.toml"), manifest).unwrap();
    let started = std::time::Instant::now();
    let registry = AgentRegistry::open(RegistryConfig {
        paths: paths(&root),
        version_timeout: Duration::from_millis(400),
        probe_timeout: Duration::from_millis(400),
        scan_interval: Duration::from_secs(600),
        path_dirs: Some(Vec::new()),
    })
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    let report = registry.get("hung").unwrap();
    assert_eq!(report.status.as_str(), "ready");
    assert!(report.version.is_none());
    let pid: u32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!process_alive(pid), "version probe left pid {pid} running");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn deep_probe_records_capabilities_and_kills_the_fixture() {
    let root = scratch();
    let program = fixture_agent();
    let pid_file = root.join("probe.pid");
    let manifest = format!(
        r#"
id = "fixture"
display_name = "Fixture ACP"
protocol = "acp"
detect.commands = ["{program}"]
detect.version_args = ["--version"]
launch.command = "{program}"
launch.args = ["--pid-file", "{pid}"]
launch.cwd = "project"
status = "stable"
install.hint = "echo fixture"
permissions.default = "ask"
"#,
        program = toml_path(&program),
        pid = toml_path(&pid_file),
    );
    fs::create_dir_all(paths(&root).agents_dir()).unwrap();
    fs::write(paths(&root).agents_dir().join("fixture.toml"), manifest).unwrap();
    let registry = AgentRegistry::open(RegistryConfig {
        paths: paths(&root),
        version_timeout: Duration::from_secs(2),
        probe_timeout: Duration::from_secs(2),
        scan_interval: Duration::from_secs(600),
        path_dirs: Some(Vec::new()),
    })
    .unwrap();
    assert_eq!(
        registry.get("fixture").unwrap().version.as_deref(),
        Some("fake-acp 0.0.1")
    );
    let report = registry.probe("fixture").unwrap();
    assert_eq!(report.status.as_str(), "ready");
    let caps = report.capabilities.expect("capabilities");
    assert_eq!(caps["protocolVersion"], 1);
    assert_eq!(caps["agentCapabilities"]["loadSession"], true);
    assert_eq!(report.auth_hints[0].id, "test-auth");
    assert_eq!(report.auth_hints[0].name, "Test Login");
    let pid: u32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!process_alive(pid), "probe left pid {pid} running");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn zcode_bundle_without_the_bridge_is_not_installed_and_is_not_executed() {
    let root = scratch();
    let ctx = paths(&root);
    let marker = root.join("executed");
    let bundle = ctx.zcode_bundle_candidates()[0].clone();
    write_exec(&bundle, &format!("#!/bin/sh\ntouch {}\n", marker.display()));
    let registry = AgentRegistry::open(RegistryConfig {
        paths: ctx,
        version_timeout: Duration::from_millis(500),
        probe_timeout: Duration::from_millis(500),
        scan_interval: Duration::from_secs(600),
        path_dirs: Some(Vec::new()),
    })
    .unwrap();
    let zcode = registry.get("zcode").unwrap();
    assert_eq!(zcode.status.as_str(), "not installed");
    assert!(zcode.experimental());
    assert!(zcode
        .notes
        .iter()
        .any(|note| note.contains("Zcode bundle found")));
    assert!(!marker.exists(), "the Zcode bundle was executed");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn disabling_an_agent_backs_up_the_user_manifest() {
    let root = scratch();
    let ctx = paths(&root);
    fs::create_dir_all(
        ctx.debugging_logs_root
            .clone()
            .unwrap_or(root.join("unused")),
    )
    .ok();
    let registry = AgentRegistry::open(RegistryConfig {
        paths: ctx.clone(),
        version_timeout: Duration::from_millis(200),
        probe_timeout: Duration::from_millis(200),
        scan_interval: Duration::from_secs(600),
        path_dirs: Some(Vec::new()),
    })
    .unwrap();
    registry.set_enabled("gemini", false).unwrap();
    assert!(!registry.get("gemini").unwrap().enabled);
    registry.set_enabled("gemini", true).unwrap();
    let backup_root = ctx.backup_dir();
    assert!(backup_root.is_dir());
    let mut found_manifest = false;
    for entry in fs::read_dir(&backup_root).unwrap() {
        let dir = entry.unwrap().path();
        let manifest = dir.join("manifest.json");
        if manifest.is_file() {
            let json: serde_json::Value =
                serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
            assert!(json["reason"].as_str().unwrap().contains("enabled"));
            assert_eq!(json["sha256"].as_str().unwrap().len(), 64);
            found_manifest = true;
        }
    }
    assert!(found_manifest);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn import_writes_a_new_agent_and_does_not_duplicate_a_builtin() {
    let root = scratch();
    let registry = AgentRegistry::open(RegistryConfig {
        paths: paths(&root),
        version_timeout: Duration::from_millis(200),
        probe_timeout: Duration::from_millis(200),
        scan_interval: Duration::from_secs(600),
        path_dirs: Some(Vec::new()),
    })
    .unwrap();
    let json = r#"{"version":"1.0.0","agents":[
        {"id":"cline","name":"Cline","version":"3.0.76","distribution":{"npx":{"package":"cline@3.0.76","args":["--acp"]}}},
        {"id":"gemini","name":"Gemini CLI","version":"0.71.1","distribution":{"npx":{"package":"@google/gemini-cli@0.71.1","args":["--acp"]}}}
    ]}"#;
    match registry
        .import_registry_json(json, "gemini", "windows-x86_64", false)
        .unwrap()
    {
        ImportOutcome::AlreadyCovered { builtin_id, .. } => assert_eq!(builtin_id, "gemini"),
        other => panic!("unexpected {other:?}"),
    }
    assert!(!paths(&root).agents_dir().join("gemini.toml").exists());
    match registry
        .import_registry_json(json, "cline", "windows-x86_64", false)
        .unwrap()
    {
        ImportOutcome::Wrote { id, path } => {
            assert_eq!(id, "cline");
            assert!(path.is_file());
        }
        other => panic!("unexpected {other:?}"),
    }
    let cline = registry.get("cline").unwrap();
    assert_eq!(cline.launch_args, vec!["--acp".to_string()]);
    assert_eq!(cline.install_hint, "npm install -g cline");
    assert_eq!(cline.status.as_str(), "not installed");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn install_plan_is_yellow_and_open_does_not_run_on_this_host() {
    let root = scratch();
    let registry = AgentRegistry::open(RegistryConfig {
        paths: paths(&root),
        version_timeout: Duration::from_millis(200),
        probe_timeout: Duration::from_millis(200),
        scan_interval: Duration::from_secs(600),
        path_dirs: Some(Vec::new()),
    })
    .unwrap();
    let plan = registry.install_console_plan("gemini").unwrap();
    assert!(plan.command_line.contains("color E0"));
    assert!(plan.title.starts_with("Agent Link - Install "));
    assert!(plan
        .command_line
        .contains("npm install -g @google/gemini-cli"));
    // Opening the console would start a real installer. Only the refusing
    // platform is exercised here; Windows coverage is manual.
    #[cfg(not(windows))]
    {
        let error = registry.open_install_console("gemini").unwrap_err();
        assert!(matches!(error, AgentsError::WindowsOnly));
    }
    let goose = registry.install_console_plan("goose").unwrap_err();
    assert!(matches!(goose, AgentsError::NoInstallCommand(_)));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn periodic_scan_runs_again() {
    let root = scratch();
    let registry = AgentRegistry::open(RegistryConfig {
        paths: paths(&root),
        version_timeout: Duration::from_millis(200),
        probe_timeout: Duration::from_millis(200),
        scan_interval: Duration::from_millis(40),
        path_dirs: Some(Vec::new()),
    })
    .unwrap();
    assert_eq!(registry.scan_count(), 1);
    let handle = registry.start_periodic_scan();
    assert!(registry.wait_for_scans(3, Duration::from_secs(3)));
    drop(handle);
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let path = format!("/proc/{pid}/status");
    match fs::read_to_string(path) {
        Err(_) => false,
        Ok(text) => !text
            .lines()
            .any(|line| line.starts_with("State:") && line.contains('Z')),
    }
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
}
