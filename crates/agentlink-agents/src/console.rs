//! Yellow install console.
//!
//! House rule: bright yellow background, black text, title
//! `Agent Link - <purpose>`. The command matches the spec's cmd fallback
//! (`color E0`). `C:\Tools\BotConsole\BotConsole.ps1` is detected and reported.
//! Its parameters besides `-Name "Agent Link"` are not in the spec, so the
//! command that actually runs is the fully specified cmd form. WP-10 can
//! replace [`open_yellow_console`] with the BotConsole launcher.

use std::path::Path;
use std::process::Command;

use crate::error::AgentsError;
use crate::CREATE_NEW_CONSOLE;

pub const BOTCONSOLE_SCRIPT: &str = r"C:\Tools\BotConsole\BotConsole.ps1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsolePlan {
    pub title: String,
    pub program: String,
    pub args: Vec<String>,
    /// Full command line, for tests and the preview shown before launch.
    pub command_line: String,
    pub install_command: String,
    pub creation_flags: u32,
    pub botconsole_detected: bool,
}

pub fn yellow_console_plan(
    purpose: &str,
    install_command: &str,
) -> Result<ConsolePlan, AgentsError> {
    if install_command.chars().any(|c| c == '\n' || c == '\r') {
        return Err(AgentsError::Message(
            "install command must be a single line".into(),
        ));
    }
    let purpose = sanitize_purpose(purpose);
    let title = format!("Agent Link - {purpose}");
    let script = format!("title {title} & color E0 & {install_command}");
    let args = vec!["/d".to_string(), "/k".to_string(), script.clone()];
    Ok(ConsolePlan {
        title,
        program: "cmd.exe".to_string(),
        args,
        command_line: format!("cmd.exe /d /k {script}"),
        install_command: install_command.to_string(),
        creation_flags: CREATE_NEW_CONSOLE,
        botconsole_detected: Path::new(BOTCONSOLE_SCRIPT).is_file(),
    })
}

fn sanitize_purpose(purpose: &str) -> String {
    let trimmed = purpose.trim();
    let cleaned: String = trimmed
        .chars()
        .map(|c| match c {
            '&' | '"' | '|' | '<' | '>' | '^' => ' ',
            other => other,
        })
        .collect();
    if cleaned.is_empty() {
        "Install agent".to_string()
    } else {
        cleaned
    }
}

pub fn open_yellow_console(plan: &ConsolePlan) -> Result<(), AgentsError> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        Command::new(&plan.program)
            .args(&plan.args)
            .creation_flags(plan.creation_flags)
            .spawn()
            .map_err(AgentsError::Io)?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (plan, Command::new("true"));
        Err(AgentsError::WindowsOnly)
    }
}

#[cfg(test)]
mod tests {
    use super::yellow_console_plan;

    #[test]
    fn plan_is_a_yellow_agent_link_console_and_does_not_run() {
        let marker = agentlink_scratch::private_scratch_root().join(format!(
            "agentlink-console-should-not-exist-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&marker);
        let command = format!("touch {}", marker.display());
        let plan = yellow_console_plan("Install Gemini CLI", &command).unwrap();
        assert!(plan.title.starts_with("Agent Link - "));
        assert!(plan.command_line.contains("color E0"));
        assert!(plan
            .command_line
            .contains("title Agent Link - Install Gemini CLI"));
        assert!(plan.command_line.contains(&command));
        assert_eq!(plan.creation_flags & 0x0800_0000, 0);
        assert!(!marker.exists());
    }
}
