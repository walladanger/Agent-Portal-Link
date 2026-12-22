use std::path::PathBuf;

/// Where the house-rule folders live. Tests point these at temporary directories.
#[derive(Debug, Clone)]
pub struct PathProbe {
    /// `D:\DEBUGGING LOGS` on Windows. Logs are used only when this directory exists.
    pub debug_logs_root: PathBuf,
    /// `%LOCALAPPDATA%` (or the platform local-data directory).
    pub local_app_data: Option<PathBuf>,
}

impl PathProbe {
    /// Windows house-rule root, plus the current user's local data directory.
    ///
    /// On Linux `D:\DEBUGGING LOGS` does not exist, so callers fall through to
    /// the local-data directory. That is the intended fallback, not a second default.
    pub fn system() -> Self {
        Self {
            debug_logs_root: PathBuf::from(r"D:\DEBUGGING LOGS"),
            local_app_data: dirs::data_local_dir(),
        }
    }
}

/// `D:\DEBUGGING LOGS\Agent Link` when that parent exists, otherwise
/// `%LOCALAPPDATA%\AgentLink\logs`.
pub fn resolve_log_dir(probe: &PathProbe) -> PathBuf {
    if probe.debug_logs_root.is_dir() {
        probe.debug_logs_root.join("Agent Link")
    } else if let Some(local) = &probe.local_app_data {
        local.join("AgentLink").join("logs")
    } else {
        PathBuf::from("AgentLink").join("logs")
    }
}

/// `D:\DEBUGGING LOGS\_Backups and Restore Points\Config Backups\Agent Link`
/// when the debug-logs parent exists, otherwise `%LOCALAPPDATA%\AgentLink\backups`.
pub fn resolve_backup_dir(probe: &PathProbe) -> PathBuf {
    if probe.debug_logs_root.is_dir() {
        probe
            .debug_logs_root
            .join("_Backups and Restore Points")
            .join("Config Backups")
            .join("Agent Link")
    } else if let Some(local) = &probe.local_app_data {
        local.join("AgentLink").join("backups")
    } else {
        PathBuf::from("AgentLink").join("backups")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch() -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = agentlink_scratch::private_scratch_root().join(format!("agentlink-paths-{n}"));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn logs_use_the_debug_drive_when_it_exists() {
        let root = scratch();
        let local = root.join("local");
        std::fs::create_dir_all(&local).unwrap();
        let probe = PathProbe {
            debug_logs_root: root.clone(),
            local_app_data: Some(local),
        };
        assert_eq!(resolve_log_dir(&probe), root.join("Agent Link"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn logs_and_backups_fall_back_when_the_drive_is_missing() {
        let root = scratch();
        let missing = root.join("no-such-drive");
        let local = root.join("local");
        std::fs::create_dir_all(&local).unwrap();
        let probe = PathProbe {
            debug_logs_root: missing,
            local_app_data: Some(local.clone()),
        };
        assert_eq!(
            resolve_log_dir(&probe),
            local.join("AgentLink").join("logs")
        );
        assert_eq!(
            resolve_backup_dir(&probe),
            local.join("AgentLink").join("backups")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
