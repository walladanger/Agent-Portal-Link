//! Zcode adapter. Launches the community `zcode-acp` bridge as an ACP agent.
//!
//! A translator for Zcode's private NDJSON protocol is intentionally absent.

mod acp;
mod detect;
mod facts;

pub use acp::{
    AcpConversation, AcpError, FakeZcode, InitializeCache, PermissionDecision, PermissionOption,
    PermissionRequest, PromptRoundTrip, SelectKind, SpawnedProcess,
};
pub use detect::{find_launch, zcode_candidates};
pub use facts::{
    bridge_trust, BRIDGE_LICENSE, BRIDGE_NPM_PACKAGE, BRIDGE_PACKAGE_VERSION_OBSERVED,
    BRIDGE_REGISTRY_VERSION_OBSERVED, BRIDGE_REPOSITORY, INSTALL_COMMAND, LIVE_ROUND_TRIP_VERIFIED,
    LOGIN_COMMAND, NODE_MIN_MAJOR, VERIFIED_ON, ZCODE_CLI_FULL_SUPPORT_FROM,
    ZCODE_CLI_INCOMPATIBLE_BELOW,
};

use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;

use crate::console::{self, ConsolePlan};
use crate::env::Environment;
use crate::manifest::AgentManifest;
use crate::paths::{self, BackupRecord, PathError};
use crate::redact;

pub const MANIFEST_TOML: &str = include_str!("../../../../adapters/zcode/zcode.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Ready,
    NeedsLogin,
    NotInstalled,
    FailedProbe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verification {
    Verified,
    Unverified,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LaunchError {
    #[error("zcode-acp is not installed")]
    NotInstalled,
    #[error("node.js {0} or newer is required")]
    NodeTooOld(u64),
    #[error("cwd is outside the allowed project roots")]
    CwdNotAllowed,
    #[error("refusing a secret in launch.env; put it in Credential Manager")]
    SecretInEnv,
    #[error("{0}")]
    Probe(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// `ZCODE_BIN` when the desktop bundle was found and `zcode` is not on PATH.
    pub env: Vec<(String, String)>,
    pub no_window: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZcodeReport {
    pub id: &'static str,
    pub display_name: &'static str,
    pub presence: Presence,
    /// Always experimental. The popup shows Ready with an Experimental badge.
    pub stability: crate::manifest::Stability,
    pub reason: String,
    pub bridge_path: Option<PathBuf>,
    pub bridge_version: Option<String>,
    pub node_version: Option<String>,
    pub zcode_path: Option<PathBuf>,
    pub zcode_version: Option<String>,
    /// `Some(false)` when a parsed version is below 0.14.8. `None` when no version was read.
    pub zcode_version_claimed_compatible: Option<bool>,
    pub credentials_file_present: bool,
    pub tested_zcode_version: String,
    pub live_round_trip: Verification,
    pub launch: Option<LaunchPlan>,
}

#[derive(Debug, Default)]
pub struct ZcodeAdapter;

impl ZcodeAdapter {
    pub fn manifest(&self) -> Result<AgentManifest, crate::manifest::ManifestError> {
        AgentManifest::parse(MANIFEST_TOML)
    }

    pub fn detect(&self, env: &dyn Environment) -> ZcodeReport {
        detect::detect(env)
    }

    pub fn launch_plan(
        &self,
        report: &ZcodeReport,
        cwd: &Path,
        allowed_roots: &[PathBuf],
    ) -> Result<LaunchPlan, LaunchError> {
        let plan = match (&report.presence, report.launch.clone()) {
            (Presence::NotInstalled, _) | (_, None) => return Err(LaunchError::NotInstalled),
            (Presence::FailedProbe, _) if report.reason.contains("Node.js") => {
                return Err(LaunchError::NodeTooOld(NODE_MIN_MAJOR));
            }
            (Presence::FailedProbe, _) => return Err(LaunchError::Probe(report.reason.clone())),
            (Presence::Ready | Presence::NeedsLogin, Some(plan)) => plan,
        };
        ensure_cwd(cwd, allowed_roots)?;
        for (_key, value) in &plan.env {
            if redact::looks_like_secret(value) {
                return Err(LaunchError::SecretInEnv);
            }
        }
        Ok(plan)
    }

    pub fn install_console(&self, env: &dyn Environment) -> ConsolePlan {
        let report = self.detect(env);
        let note = if report.node_version.is_none() {
            Some("Node.js 22 or newer is required and was not found")
        } else if !node_ok(&report) {
            Some("Node.js 22 or newer is required")
        } else {
            None
        };
        console::plan(
            "Install Zcode bridge",
            INSTALL_COMMAND,
            env.bot_console_script().as_ref(),
            note,
        )
    }

    pub fn login_console(&self, env: &dyn Environment) -> ConsolePlan {
        console::plan(
            "Zcode login",
            LOGIN_COMMAND,
            env.bot_console_script().as_ref(),
            Some("The key is typed at the hidden prompt, not on the command line"),
        )
    }

    pub fn write_user_manifest(
        &self,
        dest: &Path,
        backups_root: &Path,
        stamp: &str,
    ) -> Result<Option<BackupRecord>, PathError> {
        paths::backup_then_write(
            dest,
            MANIFEST_TOML.as_bytes(),
            backups_root,
            stamp,
            "write zcode agent manifest",
        )
    }
}

fn node_ok(report: &ZcodeReport) -> bool {
    match report
        .node_version
        .as_deref()
        .and_then(parse_dotted_version)
    {
        Some((major, _, _)) => major >= NODE_MIN_MAJOR,
        None => false,
    }
}

pub fn ensure_cwd(cwd: &Path, allowed_roots: &[PathBuf]) -> Result<(), LaunchError> {
    let cwd = cwd.canonicalize().map_err(|_| LaunchError::CwdNotAllowed)?;
    let ok = allowed_roots.iter().any(|root| {
        root.canonicalize()
            .map(|root| cwd.starts_with(&root))
            .unwrap_or(false)
    });
    if ok {
        Ok(())
    } else {
        Err(LaunchError::CwdNotAllowed)
    }
}

/// First `major.minor.patch` in `text`.
pub fn parse_dotted_version(text: &str) -> Option<(u64, u64, u64)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            if let Some(parsed) = parse_at(text, i) {
                return Some(parsed);
            }
        }
        i += 1;
    }
    None
}

fn parse_at(text: &str, start: usize) -> Option<(u64, u64, u64)> {
    let rest = &text[start..];
    let (major, n1) = take_u64(rest)?;
    let rest = &rest[n1..];
    if !rest.starts_with('.') {
        return None;
    }
    let (minor, n2) = take_u64(&rest[1..])?;
    let rest = &rest[1 + n2..];
    if !rest.starts_with('.') {
        return None;
    }
    let (patch, _) = take_u64(&rest[1..])?;
    Some((major, minor, patch))
}

fn take_u64(text: &str) -> Option<(u64, usize)> {
    let digits: String = text.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    Some((digits.parse().ok()?, digits.len()))
}

pub fn version_at_least(found: (u64, u64, u64), floor: (u64, u64, u64)) -> bool {
    found >= floor
}

/// Spawn `plan` with piped stdio. On Windows the process is created with
/// `CREATE_NO_WINDOW` so the bridge does not flash a console.
pub fn spawn_bridge(plan: &LaunchPlan, cwd: &Path) -> std::io::Result<SpawnedProcess> {
    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in &plan.env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if plan.no_window {
            cmd.creation_flags(crate::env::no_window_flag());
        }
    }
    let mut child = cmd.spawn()?;
    let pid = child.id();
    Ok(SpawnedProcess {
        stdin: child.stdin.take(),
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
        child,
        pid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::ConsoleLauncher;
    use crate::env::{MapEnvironment, ProbeOutput};
    use crate::manifest::{Protocol, Stability};
    use std::fs;

    #[test]
    fn shipped_manifest_is_experimental_and_launches_the_server_subcommand() {
        let m = ZcodeAdapter.manifest().unwrap();
        assert_eq!(m.id, "zcode");
        assert_eq!(m.display_name, "Zcode");
        assert_eq!(m.protocol, Protocol::Acp);
        assert_eq!(m.status, Stability::Experimental);
        assert_eq!(m.launch.command, "zcode-acp");
        assert_eq!(m.launch.args, vec!["server"]);
        assert_eq!(m.install.hint, INSTALL_COMMAND);
        assert_eq!(m.permissions.default, "ask");
        assert_eq!(BRIDGE_LICENSE, "Apache-2.0");
        assert!(BRIDGE_REPOSITORY.contains("william0wang/zcode-acp"));
    }

    #[test]
    fn missing_bridge_is_not_installed_and_offers_the_readme_command() {
        let env = MapEnvironment::default();
        let report = ZcodeAdapter.detect(&env);
        assert_eq!(report.presence, Presence::NotInstalled);
        assert_eq!(report.stability, Stability::Experimental);
        assert_eq!(report.live_round_trip, Verification::Unverified);
        let launcher = crate::console::RecordingLauncher::default();
        assert!(launcher.plans().is_empty());
        let plan = ZcodeAdapter.install_console(&env);
        assert_eq!(plan.command, "npm install -g zcode-acp-server");
        assert_eq!(plan.title, "Agent Link - Install Zcode bridge");
        assert!(plan
            .args
            .iter()
            .any(|a| a.contains("color E0") || a.contains("Yellow")));
        launcher.open(&plan).unwrap();
        assert_eq!(launcher.plans().len(), 1);
    }

    fn ready_env(dir: &Path) -> MapEnvironment {
        let bridge = dir.join("zcode-acp");
        let zcode = dir.join("zcode");
        let creds = dir
            .join("home")
            .join(".zcode")
            .join("v2")
            .join("config.json");
        let mut env = MapEnvironment {
            home: dir.join("home"),
            ..MapEnvironment::default()
        };
        env.commands.insert("zcode-acp".into(), bridge.clone());
        env.commands.insert("node".into(), dir.join("node"));
        env.commands.insert("zcode".into(), zcode.clone());
        env.files.insert(creds);
        env.files.insert(zcode);
        env.outputs.insert(
            MapEnvironment::output_key(&bridge, &["--version".into()]),
            ProbeOutput {
                exit_code: Some(0),
                stdout: "0.97.0\n".into(),
                stderr: String::new(),
            },
        );
        env.outputs.insert(
            MapEnvironment::output_key(&dir.join("node"), &["--version".into()]),
            ProbeOutput {
                exit_code: Some(0),
                stdout: "v22.11.0\n".into(),
                stderr: String::new(),
            },
        );
        env.outputs.insert(
            MapEnvironment::output_key(&dir.join("zcode"), &["--version".into()]),
            ProbeOutput {
                exit_code: Some(0),
                stdout: "0.16.2\n".into(),
                stderr: String::new(),
            },
        );
        env
    }

    #[test]
    fn ready_when_bridge_node_zcode_and_credentials_exist() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            agentlink_scratch::private_scratch_root().join(format!("agentlink-zcode-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let env = ready_env(&dir);
        let report = ZcodeAdapter.detect(&env);
        assert_eq!(report.presence, Presence::Ready);
        assert_eq!(report.stability, Stability::Experimental);
        assert_eq!(report.zcode_version_claimed_compatible, Some(true));
        assert!(report.tested_zcode_version.contains("0.16.2"));
        assert!(report.tested_zcode_version.contains("unverified"));
        let root = dir.join("proj");
        fs::create_dir_all(&root).unwrap();
        let plan = ZcodeAdapter
            .launch_plan(&report, &root, std::slice::from_ref(&dir))
            .unwrap();
        assert_eq!(plan.args, vec!["server".to_string()]);
        assert!(plan.no_window);
        let outside = agentlink_scratch::private_scratch_root();
        let err = ZcodeAdapter
            .launch_plan(&report, &outside, &[root])
            .unwrap_err();
        assert_eq!(err, LaunchError::CwdNotAllowed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_credentials_needs_login() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = agentlink_scratch::private_scratch_root()
            .join(format!("agentlink-zcode-login-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let mut env = ready_env(&dir);
        env.files.clear();
        let report = ZcodeAdapter.detect(&env);
        assert_eq!(report.presence, Presence::NeedsLogin);
        let login = ZcodeAdapter.login_console(&env);
        assert_eq!(login.command, LOGIN_COMMAND);
        assert_eq!(login.title, "Agent Link - Zcode login");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_node_fails_the_probe() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            agentlink_scratch::private_scratch_root().join(format!("agentlink-zcode-node-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let mut env = ready_env(&dir);
        env.outputs.insert(
            MapEnvironment::output_key(&dir.join("node"), &["--version".into()]),
            ProbeOutput {
                exit_code: Some(0),
                stdout: "v20.0.0\n".into(),
                stderr: String::new(),
            },
        );
        let report = ZcodeAdapter.detect(&env);
        assert_eq!(report.presence, Presence::FailedProbe);
        assert!(report.reason.contains("22"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn incompatible_zcode_cli_is_recorded() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            agentlink_scratch::private_scratch_root().join(format!("agentlink-zcode-old-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let mut env = ready_env(&dir);
        env.outputs.insert(
            MapEnvironment::output_key(&dir.join("zcode"), &["--version".into()]),
            ProbeOutput {
                exit_code: Some(0),
                stdout: "0.13.0\n".into(),
                stderr: String::new(),
            },
        );
        let report = ZcodeAdapter.detect(&env);
        assert_eq!(report.presence, Presence::FailedProbe);
        assert_eq!(report.zcode_version_claimed_compatible, Some(false));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_bundle_sets_zcode_bin_and_rejects_secrets() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = agentlink_scratch::private_scratch_root()
            .join(format!("agentlink-zcode-bundle-{nanos}"));
        let cjs = dir
            .join("local")
            .join("Programs")
            .join("ZCode")
            .join("resources")
            .join("glm")
            .join("zcode.cjs");
        fs::create_dir_all(cjs.parent().unwrap()).unwrap();
        let mut env = ready_env(&dir);
        env.local_app_data = dir.join("local");
        env.commands.remove("zcode");
        env.files.insert(cjs.clone());
        let mut report = ZcodeAdapter.detect(&env);
        assert_eq!(report.zcode_path, Some(cjs.clone()));
        let plan = report.launch.clone().unwrap();
        assert_eq!(
            plan.env,
            vec![("ZCODE_BIN".into(), cjs.display().to_string())]
        );
        report
            .launch
            .as_mut()
            .unwrap()
            .env
            .push(("API_KEY".into(), "sk-test-secret".into()));
        let root = dir.join("proj");
        fs::create_dir_all(&root).unwrap();
        let err = ZcodeAdapter
            .launch_plan(&report, &root, std::slice::from_ref(&dir))
            .unwrap_err();
        assert_eq!(err, LaunchError::SecretInEnv);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_bin_launches_without_a_subcommand() {
        let mut env = MapEnvironment::default();
        env.commands.insert(
            "zcode-acp-server".into(),
            PathBuf::from(r"C:\npm\zcode-acp-server.cmd"),
        );
        let (path, args) = find_launch(&env).unwrap();
        assert_eq!(path, PathBuf::from(r"C:\npm\zcode-acp-server.cmd"));
        assert!(args.is_empty());
    }

    #[test]
    fn dotted_versions_parse() {
        assert_eq!(parse_dotted_version("v22.11.0\n"), Some((22, 11, 0)));
        assert_eq!(parse_dotted_version("zcode 0.16.2"), Some((0, 16, 2)));
        assert!(version_at_least((0, 16, 0), (0, 14, 8)));
        assert!(!version_at_least((0, 13, 9), (0, 14, 8)));
    }
}
