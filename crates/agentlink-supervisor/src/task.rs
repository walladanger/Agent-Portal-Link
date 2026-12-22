//! Per-user Task Scheduler task for the hub itself.
//!
//! Spec: at log on, restart on failure 3 times, the current user, not SYSTEM
//! and not session 0. The interval of one minute is an assumption; the spec
//! states the count and not the gap.
//!
//! [`register_hub_logon_task`] is Windows-only and was not executed here.
//! [`hub_logon_task_xml`] is what that call would register.

use std::path::Path;

#[cfg(windows)]
use crate::error::SupervisorError;

pub const TASK_NAME: &str = r"\Agent Link\Hub";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubLogonTask {
    pub executable: std::path::PathBuf,
    pub arguments: String,
}

pub fn hub_logon_task_xml(task: &HubLogonTask) -> String {
    let command = xml_escape(&task.executable.display().to_string());
    let arguments = xml_escape(&task.arguments);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Agent Link hub. Per-user, at log on. Not a Windows service.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{arguments}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

pub fn schtasks_create_args(xml_path: &Path) -> Vec<String> {
    vec![
        "/Create".to_string(),
        "/TN".to_string(),
        TASK_NAME.to_string(),
        "/XML".to_string(),
        xml_path.display().to_string(),
        "/F".to_string(),
    ]
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Register the task for the current user. Not called from tests.
#[cfg(windows)]
pub fn register_hub_logon_task(task: &HubLogonTask) -> Result<(), SupervisorError> {
    let xml = hub_logon_task_xml(task);
    let mut wide: Vec<u16> = xml.encode_utf16().collect();
    // Task Scheduler wants UTF-16 LE with a BOM.
    wide.insert(0, 0xFEFF);
    let bytes: Vec<u8> = wide.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    let scratch = agentlink_scratch::ScratchDir::unique("hub-logon-task")?;
    let path = agentlink_scratch::write_private_file(scratch.path(), "hub-task.xml", &bytes)?;
    let status = std::process::Command::new("schtasks")
        .args(schtasks_create_args(&path))
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(SupervisorError::Spawn(format!(
            "schtasks exited with {status}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_task_is_per_user_at_logon_and_restarts_three_times() {
        let xml = hub_logon_task_xml(&HubLogonTask {
            executable: std::path::PathBuf::from(r"C:\Agent Link\agentlink-hub.exe"),
            arguments: String::new(),
        });
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<Count>3</Count>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("InteractiveToken"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(!xml.to_ascii_lowercase().contains("system"));
        assert!(!xml.contains("HighestAvailable"));
        let args = schtasks_create_args(std::path::Path::new(r"C:\temp\hub.xml"));
        assert!(!args.iter().any(|arg| arg.eq_ignore_ascii_case("SYSTEM")));
        assert!(args.iter().any(|arg| arg == TASK_NAME));
    }
}
