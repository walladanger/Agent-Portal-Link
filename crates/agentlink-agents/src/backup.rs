//! Copy a config file before it is changed.
//!
//! Layout matches the spec: `<backup root>\<yyyy-MM-dd_HHmmss>\` plus
//! `manifest.json` with the source path, sha256, and reason. WP-10's backup
//! service should replace this if it grows a rollback index.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use sha2::{Digest, Sha256};

use crate::error::AgentsError;
use crate::paths::PathContext;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRecord {
    pub source: String,
    pub sha256: String,
    pub reason: String,
    pub backed_up_at: String,
    pub backup_dir: PathBuf,
}

pub fn backup_file(
    paths: &PathContext,
    source: &Path,
    reason: &str,
) -> Result<Option<BackupRecord>, AgentsError> {
    if !source.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(source).map_err(|err| AgentsError::io_path(source, err))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let sha256 = hex_encode(&hasher.finalize());
    let stamp = Utc::now().format("%Y-%m-%d_%H%M%S").to_string();
    let root = paths.backup_dir();
    fs::create_dir_all(&root).map_err(|err| AgentsError::io_path(&root, err))?;
    let mut dir = root.join(&stamp);
    let mut n = 2u32;
    while dir.exists() {
        dir = root.join(format!("{stamp}-{n}"));
        n += 1;
    }
    fs::create_dir_all(&dir).map_err(|err| AgentsError::io_path(&dir, err))?;
    let file_name = source
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("config"));
    let copy_path = dir.join(file_name);
    fs::write(&copy_path, &bytes).map_err(|err| AgentsError::io_path(&copy_path, err))?;
    let record = BackupRecord {
        source: source.display().to_string(),
        sha256,
        reason: reason.to_string(),
        backed_up_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        backup_dir: dir.clone(),
    };
    let manifest_path = dir.join("manifest.json");
    let json =
        serde_json::to_vec_pretty(&record).map_err(|err| AgentsError::Message(err.to_string()))?;
    fs::write(&manifest_path, json).map_err(|err| AgentsError::io_path(&manifest_path, err))?;
    Ok(Some(record))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backs_up_before_a_change_and_records_the_hash() {
        let root = agentlink_scratch::private_scratch_root().join(format!(
            "agentlink-backup-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = PathContext {
            app_data: root.join("app"),
            local_app_data: root.join("local"),
            user_profile: root.join("home"),
            program_files: None,
            debugging_logs_root: Some(root.join("D")),
        };
        fs::create_dir_all(paths.debugging_logs_root.as_ref().unwrap()).unwrap();
        let agents = paths.agents_dir();
        fs::create_dir_all(&agents).unwrap();
        let source = agents.join("gemini.toml");
        fs::write(&source, b"id = \"gemini\"\n").unwrap();
        let record = backup_file(&paths, &source, "test change")
            .unwrap()
            .unwrap();
        let copied = fs::read(record.backup_dir.join("gemini.toml")).unwrap();
        assert_eq!(copied, b"id = \"gemini\"\n");
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(record.backup_dir.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["reason"], "test change");
        assert_eq!(manifest["sha256"].as_str().unwrap().len(), 64);
        assert!(record.backup_dir.starts_with(paths.backup_dir()));
        assert!(backup_file(&paths, &agents.join("missing.toml"), "nope")
            .unwrap()
            .is_none());
        let _ = fs::remove_dir_all(&root);
    }
}
