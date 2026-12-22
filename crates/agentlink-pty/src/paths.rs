//! House-rule log and backup locations.
//!
//! Logs default to `D:\DEBUGGING LOGS\Agent Link` when `D:\DEBUGGING LOGS`
//! exists, otherwise `%LOCALAPPDATA%\AgentLink\logs`. Backups follow the same
//! drive check. Every config write goes through [`backup_then_write`].

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::env::Environment;

pub const LOG_DIR_NAME: &str = "Agent Link";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRoots {
    pub logs: PathBuf,
    pub backups: PathBuf,
    /// True when the D: house-rule folder was used.
    pub used_debugging_drive: bool,
}

#[derive(Debug, Error)]
pub enum PathError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRecord {
    pub backup_path: PathBuf,
    pub manifest_path: PathBuf,
    pub sha256: String,
    pub source: PathBuf,
}

pub fn resolve_paths(env: &dyn Environment) -> PathRoots {
    if env.debugging_logs_drive_ready() {
        let root = PathBuf::from(r"D:\DEBUGGING LOGS");
        PathRoots {
            logs: root.join(LOG_DIR_NAME),
            backups: root
                .join("_Backups and Restore Points")
                .join("Config Backups")
                .join(LOG_DIR_NAME),
            used_debugging_drive: true,
        }
    } else {
        let base = env.local_app_data().join("AgentLink");
        PathRoots {
            logs: base.join("logs"),
            backups: base.join("backups"),
            used_debugging_drive: false,
        }
    }
}

/// Copy `dest` into the backup folder when it already exists, then write `new_bytes`.
///
/// Returns `None` when there was nothing to back up. `stamp` is the folder name
/// (`yyyy-MM-dd_HHmmss` in production). The caller supplies it so tests stay stable.
pub fn backup_then_write(
    dest: &Path,
    new_bytes: &[u8],
    backups_root: &Path,
    stamp: &str,
    reason: &str,
) -> Result<Option<BackupRecord>, PathError> {
    let record = if dest.is_file() {
        let previous = fs::read(dest)?;
        let sha256 = hex_sha256(&previous);
        let dir = backups_root.join(stamp);
        fs::create_dir_all(&dir)?;
        let file_name = dest
            .file_name()
            .map(|s| s.to_os_string())
            .unwrap_or_else(|| "config".into());
        let backup_path = dir.join(&file_name);
        fs::write(&backup_path, &previous)?;
        let manifest_path = dir.join("manifest.json");
        let manifest = serde_json::json!({
            "source": dest,
            "sha256": sha256,
            "reason": reason,
        });
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )?;
        Some(BackupRecord {
            backup_path,
            manifest_path,
            sha256,
            source: dest.to_path_buf(),
        })
    } else {
        None
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(dest, new_bytes)?;
    Ok(record)
}

pub fn timestamp_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Not a local calendar stamp. Callers that display a folder name to a person
    // should format local time on Windows; tests pass an explicit stamp.
    format!("{secs}")
}

fn hex_sha256(bytes: &[u8]) -> String {
    let dig = Sha256::digest(bytes);
    let mut s = String::with_capacity(dig.len() * 2);
    for b in dig {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnvironment;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn falls_back_when_debugging_drive_is_missing() {
        let env = MapEnvironment::default();
        let paths = resolve_paths(&env);
        assert!(!paths.used_debugging_drive);
        assert!(paths.logs.ends_with(Path::new("AgentLink").join("logs")));
        assert!(paths
            .backups
            .ends_with(Path::new("AgentLink").join("backups")));
    }

    #[test]
    fn uses_debugging_drive_when_present() {
        let env = MapEnvironment {
            debugging_logs_ready: true,
            ..MapEnvironment::default()
        };
        let paths = resolve_paths(&env);
        assert!(paths.used_debugging_drive);
        let root = PathBuf::from(r"D:\DEBUGGING LOGS");
        assert_eq!(paths.logs, root.join("Agent Link"));
        assert_eq!(
            paths.backups,
            root.join("_Backups and Restore Points")
                .join("Config Backups")
                .join("Agent Link")
        );
    }

    #[test]
    fn backs_up_existing_config_before_replacing_it() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            agentlink_scratch::private_scratch_root().join(format!("agentlink-pty-backup-{nanos}"));
        let dest = root.join("agents").join("zcode.toml");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"old = true\n").unwrap();
        let backups = root.join("backups");
        let record = backup_then_write(
            &dest,
            b"new = true\n",
            &backups,
            "2026-11-29_120000",
            "test",
        )
        .unwrap()
        .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new = true\n");
        assert_eq!(fs::read(&record.backup_path).unwrap(), b"old = true\n");
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&record.manifest_path).unwrap()).unwrap();
        assert_eq!(manifest["reason"], "test");
        assert_eq!(manifest["sha256"], record.sha256);
        let _ = fs::remove_dir_all(&root);
    }
}
