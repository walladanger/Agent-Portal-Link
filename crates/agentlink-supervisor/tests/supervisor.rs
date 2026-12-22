use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentlink_agents::EnvValue;
use agentlink_supervisor::{
    backoff_delay, hub_logon_task_xml, schtasks_create_args, Attachment, HubLogonTask,
    MemorySecretStore, ProcessPhase, ProcessSupervisor, RestartPolicy, RuntimeEvent, RuntimeMode,
    StartRequest, Supervisor, SupervisorError, CREATE_NO_WINDOW,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, TASK_NAME,
};

// Windows `SystemTime` ticks coarsely (tens of ms), so two tests that start in
// the same tick would otherwise share one scratch dir and the first to finish
// would delete it out from under the other. The per-process sequence keeps
// every call unique regardless of clock resolution.
static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch() -> PathBuf {
    let dir = agentlink_scratch::private_scratch_root().join(format!(
        "agentlink-supervisor-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The crate's own fixture binary keeps these tests free of `sh`, `touch`, and
/// `printf`, which Windows does not provide.
fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spawn-tree"))
}

fn request(dir: &std::path::Path, program: PathBuf, args: Vec<String>) -> StartRequest {
    let project = dir.join("project");
    fs::create_dir_all(&project).unwrap();
    StartRequest {
        agent_id: "fixture".into(),
        runtime_id: None,
        program: program.into(),
        args: args.into_iter().map(Into::into).collect(),
        cwd: project,
        allowed_roots: vec![dir.join("project")],
        env: BTreeMap::new(),
        restart: RestartPolicy::Never,
        log_dir: dir.join("logs"),
        mode: RuntimeMode::Acp,
    }
}

#[tokio::test]
async fn cwd_outside_allowed_roots_is_403_and_does_not_spawn() {
    let dir = scratch();
    let allowed = dir.join("allowed");
    let outside = dir.join("outside");
    fs::create_dir_all(&allowed).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let marker = dir.join("should-not-run");
    let mut req = request(
        &dir,
        fixture(),
        vec![
            "--exit".into(),
            "0".into(),
            "--marker".into(),
            marker.display().to_string(),
        ],
    );
    req.cwd = outside;
    req.allowed_roots = vec![allowed];
    let supervisor = Supervisor::new(std::sync::Arc::new(MemorySecretStore::new()));
    let err = must_err(supervisor.start(req).await);
    assert_eq!(err.http_status(), 403);
    assert!(matches!(err, SupervisorError::Forbidden(_)));
    assert!(!marker.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_that_escapes_the_root_is_403() {
    let dir = scratch();
    let allowed = dir.join("allowed");
    let outside = dir.join("outside");
    fs::create_dir_all(&allowed).unwrap();
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, allowed.join("link")).unwrap();
    let mut req = request(&dir, fixture(), vec!["--exit".into(), "0".into()]);
    req.cwd = allowed.join("link");
    req.allowed_roots = vec![allowed];
    let supervisor = Supervisor::new(std::sync::Arc::new(MemorySecretStore::new()));
    let err = must_err(supervisor.start(req).await);
    assert_eq!(err.http_status(), 403);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn empty_allow_list_is_refused() {
    let dir = scratch();
    let mut req = request(&dir, fixture(), vec!["--exit".into(), "0".into()]);
    req.allowed_roots.clear();
    let supervisor = Supervisor::new(std::sync::Arc::new(MemorySecretStore::new()));
    let err = must_err(supervisor.start(req).await);
    assert_eq!(err.http_status(), 403);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stopping_a_runtime_kills_grandchildren_and_detach_does_not() {
    let dir = scratch();
    let tree = dir.join("tree");
    fs::create_dir_all(&tree).unwrap();
    let program = PathBuf::from(env!("CARGO_BIN_EXE_spawn-tree"));
    let mut req = request(
        &dir,
        program.clone(),
        vec!["--tree".into(), tree.display().to_string()],
    );
    req.env.insert(
        "AGENTLINK_SPAWN_TREE_EXE".into(),
        EnvValue::Literal(program.display().to_string()),
    );
    let supervisor = Supervisor::new(std::sync::Arc::new(MemorySecretStore::new()));
    let started = supervisor.start(req.clone()).await.unwrap();
    let pid_file = tree.join("grandchild.pid");
    let grandchild = wait_pid(&pid_file).await;
    assert!(alive(grandchild), "grandchild did not stay up");
    supervisor
        .note_client_disconnected(&started.info.runtime_id)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(alive(grandchild), "detach killed the grandchild");
    let info = supervisor.get(&started.info.runtime_id).unwrap();
    assert_eq!(info.attachment, Attachment::Detached);
    assert_eq!(info.phase, ProcessPhase::Running);
    supervisor.stop(&started.info.runtime_id).await.unwrap();
    wait_until(|| !alive(grandchild), Duration::from_secs(3)).await;
    assert!(
        !alive(grandchild),
        "stop left grandchild {grandchild} alive"
    );
    let child_pid = fs::read_to_string(tree.join("child.pid")).unwrap();
    let child_pid: u32 = child_pid.trim().parse().unwrap();
    wait_until(|| !alive(child_pid), Duration::from_secs(3)).await;
    assert!(!alive(child_pid));
    drop(req);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stderr_is_redacted_into_the_runtime_log() {
    let dir = scratch();
    let req = request(
        &dir,
        fixture(),
        vec!["--stderr".into(), "alk_test_SECRET123".into()],
    );
    let supervisor = Supervisor::new(std::sync::Arc::new(MemorySecretStore::new()));
    let mut events = supervisor.subscribe();
    let started = supervisor.start(req).await.unwrap();
    wait_for_exit(&mut events, &started.info.runtime_id).await;
    // The exit event fires when the process dies; the stderr copy task flushes
    // on its own schedule, so wait for the redacted line to land.
    let text = wait_for_log(&started.info.log_path, "[redacted]").await;
    assert!(text.contains("[redacted]"), "{text}");
    assert!(!text.contains("SECRET123"), "{text}");
    assert!(!text.contains("alk_test"), "{text}");
    assert!(started
        .info
        .log_path
        .ends_with(format!("runtimes/fixture-{}.log", started.info.runtime_id)));
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn secrets_are_resolved_and_a_missing_secret_does_not_spawn() {
    let dir = scratch();
    let output = dir.join("secret-out");
    let store = MemorySecretStore::new();
    store.insert("gemini-api-key", "s3cr3t-value");
    let mut req = request(
        &dir,
        fixture(),
        vec![
            "--env".into(),
            "GEMINI_API_KEY".into(),
            "--out".into(),
            output.display().to_string(),
        ],
    );
    req.env.insert(
        "GEMINI_API_KEY".into(),
        EnvValue::Secret {
            secret: "gemini-api-key".into(),
        },
    );
    let supervisor = Supervisor::new(std::sync::Arc::new(store));
    let mut events = supervisor.subscribe();
    let started = supervisor.start(req).await.unwrap();
    wait_for_exit(&mut events, &started.info.runtime_id).await;
    assert_eq!(fs::read_to_string(&output).unwrap(), "s3cr3t-value");
    let log = fs::read_to_string(&started.info.log_path).unwrap_or_default();
    assert!(!log.contains("s3cr3t-value"));

    let marker = dir.join("missing-secret-ran");
    let mut missing = request(
        &dir,
        fixture(),
        vec![
            "--exit".into(),
            "0".into(),
            "--marker".into(),
            marker.display().to_string(),
        ],
    );
    missing.env.insert(
        "TOKEN".into(),
        EnvValue::Secret {
            secret: "not-stored".into(),
        },
    );
    let err = must_err(supervisor.start(missing).await);
    assert_eq!(err.http_status(), 409);
    assert!(matches!(err, SupervisorError::SecretMissing(_)));
    assert!(!marker.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn restart_is_off_by_default_and_backs_off_when_enabled() {
    let dir = scratch();
    let program = PathBuf::from(env!("CARGO_BIN_EXE_spawn-tree"));
    let once = dir.join("once.txt");
    let req = request(
        &dir,
        program.clone(),
        vec![
            "--exit".into(),
            "1".into(),
            "--marker".into(),
            once.display().to_string(),
        ],
    );
    let supervisor = Supervisor::new(std::sync::Arc::new(MemorySecretStore::new()));
    let mut events = supervisor.subscribe();
    let started = supervisor.start(req).await.unwrap();
    wait_for_exit(&mut events, &started.info.runtime_id).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(fs::read_to_string(&once).unwrap().lines().count(), 1);
    assert_eq!(
        supervisor.get(&started.info.runtime_id).unwrap().phase,
        ProcessPhase::Exited
    );

    let many = dir.join("many.txt");
    let mut restarting = request(
        &dir,
        program,
        vec![
            "--exit".into(),
            "1".into(),
            "--marker".into(),
            many.display().to_string(),
        ],
    );
    restarting.restart = RestartPolicy::OnFailure {
        max_restarts: 2,
        initial_backoff: Duration::from_millis(80),
        max_backoff: Duration::from_secs(1),
        multiplier: 2,
    };
    let started = supervisor.start(restarting).await.unwrap();
    wait_for_exit(&mut events, &started.info.runtime_id).await;
    let lines: Vec<u128> = fs::read_to_string(&many)
        .unwrap()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect();
    assert_eq!(
        lines.len(),
        3,
        "expected the initial start plus two restarts"
    );
    assert!(lines[1] - lines[0] >= 50, "first gap {:?}", lines);
    assert!(lines[2] - lines[1] >= 120, "second gap {:?}", lines);
    assert_eq!(
        supervisor.get(&started.info.runtime_id).unwrap().restarts,
        2
    );
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn clean_exit_does_not_restart_and_stop_during_backoff_does_not_either() {
    let dir = scratch();
    let program = PathBuf::from(env!("CARGO_BIN_EXE_spawn-tree"));
    let marker = dir.join("clean.txt");
    let mut req = request(
        &dir,
        program.clone(),
        vec![
            "--exit".into(),
            "0".into(),
            "--marker".into(),
            marker.display().to_string(),
        ],
    );
    req.restart = RestartPolicy::on_failure_default();
    let supervisor = Supervisor::new(std::sync::Arc::new(MemorySecretStore::new()));
    let mut events = supervisor.subscribe();
    let started = supervisor.start(req).await.unwrap();
    wait_for_exit(&mut events, &started.info.runtime_id).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(fs::read_to_string(&marker).unwrap().lines().count(), 1);

    let marker = dir.join("stopped.txt");
    let mut req = request(
        &dir,
        program,
        vec![
            "--exit".into(),
            "1".into(),
            "--marker".into(),
            marker.display().to_string(),
        ],
    );
    req.restart = RestartPolicy::OnFailure {
        max_restarts: 3,
        initial_backoff: Duration::from_secs(30),
        max_backoff: Duration::from_secs(30),
        multiplier: 2,
    };
    let started = supervisor.start(req).await.unwrap();
    wait_until_phase(
        &supervisor,
        &started.info.runtime_id,
        ProcessPhase::Restarting,
        Duration::from_secs(3),
    )
    .await;
    supervisor.stop(&started.info.runtime_id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fs::read_to_string(&marker).unwrap().lines().count(), 1);
    let phase = supervisor.get(&started.info.runtime_id).unwrap().phase;
    assert_eq!(phase, ProcessPhase::Stopped);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn hidden_window_and_job_limit_use_the_win32_values() {
    assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
    assert_eq!(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0x0000_2000);
    assert_eq!(
        backoff_delay(1, Duration::from_secs(1), Duration::from_secs(30), 2),
        Duration::from_secs(1)
    );
}

#[test]
fn hub_task_xml_is_a_per_user_logon_task() {
    let xml = hub_logon_task_xml(&HubLogonTask {
        executable: PathBuf::from(r"C:\Program Files\Agent Link\agentlink-hub.exe"),
        arguments: "--hub".into(),
    });
    assert!(xml.contains("<LogonTrigger>"));
    assert!(xml.contains("<Count>3</Count>"));
    assert!(xml.contains("LeastPrivilege"));
    assert!(xml.contains("InteractiveToken"));
    assert!(xml.contains("Program Files"));
    assert!(!xml.contains("HighestAvailable"));
    let args = schtasks_create_args(std::path::Path::new("hub.xml"));
    assert!(args.contains(&TASK_NAME.to_string()));
    assert!(!args.iter().any(|arg| arg.eq_ignore_ascii_case("/RU")));
}

fn must_err(
    result: Result<agentlink_supervisor::StartedRuntime, SupervisorError>,
) -> SupervisorError {
    match result {
        Err(err) => err,
        Ok(_) => panic!("expected the supervisor to reject the start"),
    }
}

async fn wait_pid(path: &std::path::Path) -> u32 {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse() {
                return pid;
            }
        }
        if std::time::Instant::now() > deadline {
            panic!("timed out waiting for {}", path.display());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_until(mut pred: impl FnMut() -> bool, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while !pred() {
        if std::time::Instant::now() > deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Read a runtime log, waiting for `needle` to appear. A process exit does not
/// imply the stderr copy task has flushed, so reading once races the writer.
async fn wait_for_log(path: &std::path::Path, needle: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let text = fs::read_to_string(path).unwrap_or_default();
        if text.contains(needle) || tokio::time::Instant::now() > deadline {
            return text;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_exit(
    events: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
    runtime_id: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = tokio::time::timeout(left, events.recv()).await;
        match event {
            Ok(Ok(RuntimeEvent::Exited { runtime_id: id, .. })) if id == runtime_id => return,
            Ok(Ok(_)) => continue,
            _ => panic!("timed out waiting for {runtime_id} to exit"),
        }
    }
}

async fn wait_until_phase(
    supervisor: &Supervisor,
    runtime_id: &str,
    phase: ProcessPhase,
    timeout: Duration,
) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if supervisor.get(runtime_id).map(|info| info.phase) == Some(phase) {
            return;
        }
        if std::time::Instant::now() > deadline {
            panic!(
                "timed out waiting for {phase:?}, last {:?}",
                supervisor.get(runtime_id).map(|info| info.phase)
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/status")) {
        Err(_) => false,
        Ok(text) => !text
            .lines()
            .any(|line| line.starts_with("State:") && line.contains('Z')),
    }
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    let Ok(output) = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().any(|line| {
        line.split(',')
            .nth(1)
            .map(|field| field.trim_matches('"').trim() == pid.to_string())
            .unwrap_or(false)
    })
}

#[cfg(not(any(unix, windows)))]
fn alive(_pid: u32) -> bool {
    false
}
