use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::bundled::{verify_sha256, CloudflaredPin};
use crate::catalog::{
    manual_link, DependencyId, InstallScope, ItemStatus, ManualLink, NPM_GEMINI,
    WINGET_CLOUDFLARED, WINGET_NODE_LTS, WINGET_OPENCODE, WINGET_TAILSCALE,
};
use crate::detect::ScanReport;
use crate::error::DepsError;
use crate::host::{Clock, Downloader, Fs, HostPaths};
use crate::runner::{CommandOutput, CommandRequest, CommandRunner};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminCommand {
    pub id: DependencyId,
    pub display: String,
    pub script: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElevationPlan {
    pub commands: Vec<AdminCommand>,
    pub script: String,
}

pub fn build_elevation(commands: &[AdminCommand]) -> ElevationPlan {
    let mut script = String::from(
        "$ErrorActionPreference = 'Stop'\r\n$Host.UI.RawUI.WindowTitle = 'Agent Link - Install dependencies'\r\n$Host.UI.RawUI.BackgroundColor = 'Yellow'\r\n$Host.UI.RawUI.ForegroundColor = 'Black'\r\nClear-Host\r\n",
    );
    for command in commands {
        script.push_str(&command.script);
        if !command.script.ends_with('\n') {
            script.push_str("\r\n");
        }
    }
    ElevationPlan {
        commands: commands.to_vec(),
        script,
    }
}

pub fn merge_admin(groups: &[Vec<AdminCommand>]) -> Option<ElevationPlan> {
    let commands: Vec<AdminCommand> = groups.iter().flatten().cloned().collect();
    if commands.is_empty() {
        None
    } else {
        Some(build_elevation(&commands))
    }
}

/// One UAC prompt: a single `Start-Process -Verb RunAs -Wait` around the whole script.
pub fn windows_uac_command(script_path: &std::path::Path) -> CommandRequest {
    let args = format!(
        "-NoProfile -ExecutionPolicy Bypass -File {}",
        quote_ps(&script_path.display().to_string())
    );
    CommandRequest::new("powershell.exe").args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &format!("Start-Process -FilePath powershell.exe -Verb RunAs -Wait -ArgumentList '{args}'"),
    ])
}

fn quote_ps(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub trait Elevator: Send {
    fn run_elevated(&self, plan: &ElevationPlan) -> Result<CommandOutput, DepsError>;
}

/// Windows implementation. The command line is built by [`windows_uac_command`], which is
/// what tests inspect. This function is only compiled for Windows and was not executed here.
#[cfg(windows)]
pub struct WindowsElevator;

#[cfg(windows)]
impl Elevator for WindowsElevator {
    fn run_elevated(&self, plan: &ElevationPlan) -> Result<CommandOutput, DepsError> {
        let scratch = agentlink_scratch::ScratchDir::unique("deps-install")
            .map_err(|err| DepsError::message(format!("scratch dir: {err}")))?;
        let script_path = agentlink_scratch::write_private_file(
            scratch.path(),
            "install-dependencies.ps1",
            plan.script.as_bytes(),
        )
        .map_err(|err| DepsError::io(scratch.path(), err))?;
        let launch = windows_uac_command(&script_path);
        crate::runner::StdCommandRunner.run(&launch)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepKind {
    UserCommand(CommandRequest),
    Admin(AdminCommand),
    BundledCloudflared,
    Manual(ManualLink),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedStep {
    pub id: DependencyId,
    pub title: String,
    pub kind: StepKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixPlan {
    pub steps: Vec<PlannedStep>,
}

impl FixPlan {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    pub fn admin_commands(&self) -> Vec<AdminCommand> {
        self.steps
            .iter()
            .filter_map(|step| match &step.kind {
                StepKind::Admin(command) => Some(command.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn needs_uac(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step.kind, StepKind::Admin(_)))
    }

    pub fn elevation(&self) -> Option<ElevationPlan> {
        let commands = self.admin_commands();
        if commands.is_empty() {
            None
        } else {
            Some(build_elevation(&commands))
        }
    }

    pub fn preview(&self) -> String {
        let mut lines = Vec::new();
        if let Some(plan) = self.elevation() {
            lines.push("One UAC prompt will run:".to_string());
            lines.push(plan.script);
        }
        for step in &self.steps {
            match &step.kind {
                StepKind::UserCommand(command) => lines.push(command.display()),
                StepKind::Admin(command) => lines.push(format!("(admin) {}", command.display)),
                StepKind::BundledCloudflared => lines.push(
                    "Copy the pinned cloudflared.exe after a SHA-256 check (no UAC).".to_string(),
                ),
                StepKind::Manual(link) => {
                    lines.push(format!("Manual: {} — {}", link.label, link.url))
                }
            }
        }
        lines.join("\n")
    }
}

pub fn plan_fix_all(report: &ScanReport) -> FixPlan {
    plan_fix_ids(report, DependencyId::fix_all_targets())
}

pub fn plan_fix_ids(report: &ScanReport, ids: &[DependencyId]) -> FixPlan {
    let mut wanted: Vec<DependencyId> = Vec::new();
    for id in ids {
        if *id == DependencyId::GeminiCli && report.status(DependencyId::Node).needs_install() {
            push_unique(&mut wanted, DependencyId::Node);
        }
        push_unique(&mut wanted, *id);
    }
    let winget_ok = report.status(DependencyId::Winget) == ItemStatus::Ready;
    let mut steps = Vec::new();
    for id in wanted {
        if !report.status(id).needs_install() {
            continue;
        }
        match id {
            DependencyId::OpenCode => push_winget(
                &mut steps,
                id,
                WINGET_OPENCODE,
                InstallScope::User,
                winget_ok,
            ),
            DependencyId::Node => push_winget(
                &mut steps,
                id,
                WINGET_NODE_LTS,
                InstallScope::Machine,
                winget_ok,
            ),
            DependencyId::Cloudflared => {
                if winget_ok {
                    push_winget(&mut steps, id, WINGET_CLOUDFLARED, InstallScope::User, true);
                } else {
                    steps.push(PlannedStep {
                        id,
                        title: "Pinned cloudflared.exe".into(),
                        kind: StepKind::BundledCloudflared,
                    });
                }
            }
            DependencyId::Tailscale => push_winget(
                &mut steps,
                id,
                WINGET_TAILSCALE,
                InstallScope::Machine,
                winget_ok,
            ),
            DependencyId::GeminiCli => {
                let node_will_exist = !report.status(DependencyId::Node).needs_install()
                    || (winget_ok && wanted_contains(ids, DependencyId::Node))
                    || steps.iter().any(|step| {
                        step.id == DependencyId::Node && !matches!(step.kind, StepKind::Manual(_))
                    });
                if node_will_exist
                    && (winget_ok || !report.status(DependencyId::Node).needs_install())
                {
                    let command = CommandRequest::new("npm")
                        .args(["install", "-g", NPM_GEMINI])
                        .timeout(Duration::from_secs(600));
                    steps.push(PlannedStep {
                        id,
                        title: format!("npm install -g {NPM_GEMINI}"),
                        kind: StepKind::UserCommand(command),
                    });
                } else {
                    steps.push(manual_step(id));
                }
            }
            other => steps.push(manual_step(other)),
        }
    }
    // Admin steps first so Node is installed before npm, still inside one elevation.
    steps.sort_by_key(|step| match &step.kind {
        StepKind::Admin(_) => 0,
        StepKind::BundledCloudflared => 1,
        StepKind::UserCommand(_) => 2,
        StepKind::Manual(_) => 3,
    });
    FixPlan { steps }
}

fn wanted_contains(ids: &[DependencyId], id: DependencyId) -> bool {
    ids.contains(&id)
}

fn push_unique(list: &mut Vec<DependencyId>, id: DependencyId) {
    if !list.contains(&id) {
        list.push(id);
    }
}

fn push_winget(
    steps: &mut Vec<PlannedStep>,
    id: DependencyId,
    package: &str,
    scope: InstallScope,
    winget_ok: bool,
) {
    if !winget_ok {
        steps.push(manual_step(id));
        return;
    }
    let command = winget_install(package, scope);
    let step = match scope {
        InstallScope::User => PlannedStep {
            id,
            title: command.display(),
            kind: StepKind::UserCommand(command),
        },
        InstallScope::Machine => {
            let display = command.display();
            PlannedStep {
                id,
                title: display.clone(),
                kind: StepKind::Admin(AdminCommand {
                    id,
                    display,
                    script: command.display(),
                }),
            }
        }
    };
    steps.push(step);
}

fn manual_step(id: DependencyId) -> PlannedStep {
    let link = manual_link(id);
    PlannedStep {
        id,
        title: link.label.clone(),
        kind: StepKind::Manual(link),
    }
}

pub fn winget_install(package: &str, scope: InstallScope) -> CommandRequest {
    let scope_flag = match scope {
        InstallScope::User => "user",
        InstallScope::Machine => "machine",
    };
    CommandRequest::new("winget")
        .args([
            "install",
            "-e",
            "--id",
            package,
            "--silent",
            "--accept-package-agreements",
            "--accept-source-agreements",
            "--disable-interactivity",
            "--scope",
            scope_flag,
        ])
        .timeout(Duration::from_secs(900))
}

pub fn winget_uninstall(package: &str, scope: InstallScope) -> CommandRequest {
    let scope_flag = match scope {
        InstallScope::User => "user",
        InstallScope::Machine => "machine",
    };
    CommandRequest::new("winget").args([
        "uninstall",
        "-e",
        "--id",
        package,
        "--silent",
        "--disable-interactivity",
        "--scope",
        scope_flag,
    ])
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMethod {
    Winget,
    Npm,
    Bundled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRecord {
    pub id: DependencyId,
    pub method: InstallMethod,
    pub package: String,
    pub scope: Option<String>,
    pub installed_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallLedger {
    pub records: Vec<InstallRecord>,
}

impl InstallLedger {
    pub fn load(fs: &dyn Fs, paths: &HostPaths) -> Result<Self, DepsError> {
        let path = paths.ledger_path();
        if !fs.exists(&path) {
            return Ok(Self::default());
        }
        let text = fs.read_string(&path)?;
        serde_json::from_str(&text).map_err(|err| DepsError::message(err.to_string()))
    }

    pub fn save(&self, fs: &dyn Fs, paths: &HostPaths) -> Result<(), DepsError> {
        let path = paths.ledger_path();
        let text = serde_json::to_string_pretty(self)
            .map_err(|err| DepsError::message(err.to_string()))?;
        fs.write_string(&path, &text)
    }

    pub fn record(&mut self, record: InstallRecord) {
        if self
            .records
            .iter()
            .any(|existing| existing.id == record.id && existing.package == record.package)
        {
            return;
        }
        self.records.push(record);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallStep {
    pub id: DependencyId,
    pub preview: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallPlan {
    pub steps: Vec<UninstallStep>,
}

pub fn plan_uninstall(ledger: &InstallLedger) -> UninstallPlan {
    let steps = ledger
        .records
        .iter()
        .map(|record| {
            let preview = match record.method {
                InstallMethod::Winget => {
                    let scope = if record.scope.as_deref() == Some("machine") {
                        InstallScope::Machine
                    } else {
                        InstallScope::User
                    };
                    winget_uninstall(&record.package, scope).display()
                }
                InstallMethod::Npm => format!("npm uninstall -g {}", record.package),
                InstallMethod::Bundled => format!("delete {}", record.package),
            };
            UninstallStep {
                id: record.id,
                preview,
                note: "Only packages this companion installed are listed.".into(),
            }
        })
        .collect();
    UninstallPlan { steps }
}

pub struct ExecEnv<'a> {
    pub runner: &'a dyn CommandRunner,
    pub fs: &'a dyn Fs,
    pub elevator: &'a dyn Elevator,
    pub downloader: &'a dyn Downloader,
    pub clock: &'a dyn Clock,
    pub paths: &'a HostPaths,
    pub pin: &'a CloudflaredPin,
    /// When set, used instead of downloading. Still SHA-256 checked.
    pub bundled_bytes: Option<&'a [u8]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixReport {
    pub installed: Vec<DependencyId>,
    pub manual: Vec<ManualLink>,
    pub uac_prompts: usize,
}

pub fn execute_fix_all(
    plan: &FixPlan,
    confirmed: bool,
    env: &ExecEnv<'_>,
    ledger: &mut InstallLedger,
) -> Result<FixReport, DepsError> {
    let actionable = plan
        .steps
        .iter()
        .any(|step| !matches!(step.kind, StepKind::Manual(_)));
    if plan.is_empty() || !actionable {
        return Ok(FixReport {
            installed: Vec::new(),
            manual: manual_from(plan),
            uac_prompts: 0,
        });
    }
    if !confirmed {
        return Err(DepsError::NeedsConfirmation {
            preview: plan.preview(),
        });
    }
    let mut installed = Vec::new();
    let mut uac_prompts = 0;
    if let Some(elevation) = plan.elevation() {
        env.elevator.run_elevated(&elevation)?;
        uac_prompts = 1;
        let stamp = env.clock.now_utc().format_rfc3339();
        for command in &elevation.commands {
            let (package, scope) = package_for(command.id);
            ledger.record(InstallRecord {
                id: command.id,
                method: InstallMethod::Winget,
                package: package.to_string(),
                scope: Some(scope.to_string()),
                installed_at: stamp.clone(),
            });
            installed.push(command.id);
        }
        ledger.save(env.fs, env.paths)?;
    }
    for step in &plan.steps {
        match &step.kind {
            StepKind::BundledCloudflared => {
                install_pinned_cloudflared(env)?;
                ledger.record(InstallRecord {
                    id: DependencyId::Cloudflared,
                    method: InstallMethod::Bundled,
                    package: env
                        .paths
                        .bin_dir()
                        .join(&env.pin.file_name)
                        .display()
                        .to_string(),
                    scope: None,
                    installed_at: env.clock.now_utc().format_rfc3339(),
                });
                installed.push(DependencyId::Cloudflared);
                ledger.save(env.fs, env.paths)?;
            }
            StepKind::UserCommand(command) => {
                let output = env.runner.run(command)?;
                if !output.success() {
                    return Err(DepsError::Command {
                        program: command.program.clone(),
                        status: output.status,
                        message: output.combined(),
                    });
                }
                let method = if command.program == "npm" {
                    InstallMethod::Npm
                } else {
                    InstallMethod::Winget
                };
                let package = if command.program == "npm" {
                    NPM_GEMINI.to_string()
                } else {
                    package_for(step.id).0.to_string()
                };
                ledger.record(InstallRecord {
                    id: step.id,
                    method,
                    package,
                    scope: if command.program == "npm" {
                        None
                    } else {
                        Some("user".into())
                    },
                    installed_at: env.clock.now_utc().format_rfc3339(),
                });
                installed.push(step.id);
                ledger.save(env.fs, env.paths)?;
            }
            StepKind::Admin(_) | StepKind::Manual(_) => {}
        }
    }
    Ok(FixReport {
        installed,
        manual: manual_from(plan),
        uac_prompts,
    })
}

fn manual_from(plan: &FixPlan) -> Vec<ManualLink> {
    plan.steps
        .iter()
        .filter_map(|step| match &step.kind {
            StepKind::Manual(link) => Some(link.clone()),
            _ => None,
        })
        .collect()
}

fn package_for(id: DependencyId) -> (&'static str, &'static str) {
    match id {
        DependencyId::OpenCode => (WINGET_OPENCODE, "user"),
        DependencyId::Node => (WINGET_NODE_LTS, "machine"),
        DependencyId::Cloudflared => (WINGET_CLOUDFLARED, "user"),
        DependencyId::Tailscale => (WINGET_TAILSCALE, "machine"),
        DependencyId::GeminiCli => (NPM_GEMINI, "user"),
        _ => ("", ""),
    }
}

pub fn install_pinned_cloudflared(env: &ExecEnv<'_>) -> Result<PathBuf, DepsError> {
    let bytes = if let Some(bytes) = env.bundled_bytes {
        bytes.to_vec()
    } else {
        env.downloader.get(&env.pin.url)?
    };
    if !verify_sha256(&bytes, &env.pin.sha256) {
        return Err(DepsError::HashMismatch {
            name: env.pin.file_name.clone(),
            expected: env.pin.sha256.clone(),
            actual: crate::bundled::sha256_hex(&bytes),
        });
    }
    let dest = env.paths.bin_dir().join(&env.pin.file_name);
    env.fs.write(&dest, &bytes)?;
    Ok(dest)
}

pub fn execute_uninstall(
    plan: &UninstallPlan,
    confirmed: bool,
    env: &ExecEnv<'_>,
    ledger: &mut InstallLedger,
) -> Result<(), DepsError> {
    if plan.steps.is_empty() {
        return Ok(());
    }
    if !confirmed {
        let preview = plan
            .steps
            .iter()
            .map(|step| step.preview.clone())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(DepsError::NeedsConfirmation { preview });
    }
    let mut keep = Vec::new();
    for record in ledger.records.drain(..) {
        let listed = plan.steps.iter().any(|step| step.id == record.id);
        if !listed {
            keep.push(record);
            continue;
        }
        match record.method {
            InstallMethod::Bundled => {
                let path = PathBuf::from(&record.package);
                if env.fs.exists(&path) {
                    env.fs.remove_file(&path)?;
                }
            }
            InstallMethod::Npm => {
                let command = CommandRequest::new("npm").args(["uninstall", "-g", &record.package]);
                let output = env.runner.run(&command)?;
                if !output.success() {
                    return Err(DepsError::Command {
                        program: command.program,
                        status: output.status,
                        message: output.combined(),
                    });
                }
            }
            InstallMethod::Winget => {
                let scope = if record.scope.as_deref() == Some("machine") {
                    InstallScope::Machine
                } else {
                    InstallScope::User
                };
                let command = winget_uninstall(&record.package, scope);
                if scope == InstallScope::Machine {
                    let admin = AdminCommand {
                        id: record.id,
                        display: command.display(),
                        script: command.display(),
                    };
                    env.elevator.run_elevated(&build_elevation(&[admin]))?;
                } else {
                    let output = env.runner.run(&command)?;
                    if !output.success() {
                        return Err(DepsError::Command {
                            program: command.program,
                            status: output.status,
                            message: output.combined(),
                        });
                    }
                }
            }
        }
    }
    ledger.records = keep;
    ledger.save(env.fs, env.paths)?;
    Ok(())
}

/// Insert an allow ACE for start, stop, and query if this SID is not already present.
/// The generated PowerShell does the same transform; this function is the tested form.
pub fn grant_start_stop_sddl(sddl: &str, sid: &str) -> String {
    let sddl = sddl.trim();
    if sddl.contains(&format!(";;;{sid}")) {
        return sddl.to_string();
    }
    let ace = format!("(A;;LCRPWP;;;{sid})");
    if let Some(idx) = sddl.find("S:") {
        format!("{}{}{}", &sddl[..idx], ace, &sddl[idx..])
    } else {
        format!("{sddl}{ace}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sddl_ace_is_inserted_once() {
        let sddl = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)S:(AU;FA;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;WD)";
        let once = grant_start_stop_sddl(sddl, "S-1-5-21-1");
        assert!(once.contains("(A;;LCRPWP;;;S-1-5-21-1)S:"));
        let twice = grant_start_stop_sddl(&once, "S-1-5-21-1");
        assert_eq!(once, twice);
    }

    #[test]
    fn uac_command_is_a_single_runas() {
        let command = windows_uac_command(std::path::Path::new(r"C:\temp\install.ps1"));
        let rendered = command.args.join(" ");
        assert_eq!(rendered.matches("RunAs").count(), 1, "{rendered}");
        assert!(rendered.contains("-Wait"), "{rendered}");
        assert!(rendered.contains("Start-Process"), "{rendered}");
    }
}
