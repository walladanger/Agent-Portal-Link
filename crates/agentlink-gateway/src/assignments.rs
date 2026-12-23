//! Durable per-agent model assignments for the v1 API.
//!
//! A `POST /v1/local-ai/agents/:id/model` request is only reported as applied
//! once the provider load succeeded **and** the routing record was written.
//! The record is what `GET /v1/local-ai/status` returns, so the Portal can show
//! the agent's current model instead of a transient receipt.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::GatewayError;
use crate::portal::now_rfc3339;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAssignment {
    #[serde(rename = "agentId")]
    pub agent_id: String,
    pub provider: String,
    #[serde(rename = "modelId")]
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<u32>,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
}

impl AgentAssignment {
    pub fn new(
        agent_id: impl Into<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
        gpu: Option<u32>,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            provider: provider.into(),
            model: model.into(),
            gpu,
            updated_at: now_rfc3339(),
        }
    }
}

pub trait AssignmentStore: Send + Sync {
    fn list(&self) -> Vec<AgentAssignment>;
    fn put(&self, assignment: AgentAssignment) -> Result<(), GatewayError>;
}

/// In-memory store for tests and for a hub whose state directory is unavailable.
#[derive(Debug, Default)]
pub struct MemoryAssignmentStore {
    inner: Mutex<BTreeMap<String, AgentAssignment>>,
}

impl MemoryAssignmentStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl AssignmentStore for MemoryAssignmentStore {
    fn list(&self) -> Vec<AgentAssignment> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .cloned()
            .collect()
    }

    fn put(&self, assignment: AgentAssignment) -> Result<(), GatewayError> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(assignment.agent_id.clone(), assignment);
        Ok(())
    }
}

/// JSON file store. Written atomically (temp file + rename) with owner-only
/// permissions; assignments hold no credential, only provider/model names.
#[derive(Debug)]
pub struct FileAssignmentStore {
    path: PathBuf,
    inner: Mutex<BTreeMap<String, AgentAssignment>>,
}

impl FileAssignmentStore {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, GatewayError> {
        let path = path.into();
        let mut entries = BTreeMap::new();
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                // Tolerate a UTF-8 BOM from an editor or PowerShell writer.
                let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
                let stored: Vec<AgentAssignment> = serde_json::from_str(raw).map_err(|error| {
                    GatewayError::Internal(format!("assignments file is invalid: {error}"))
                })?;
                for assignment in stored {
                    entries.insert(assignment.agent_id.clone(), assignment);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(GatewayError::Internal(format!(
                    "assignments file unreadable: {error}"
                )))
            }
        }
        Ok(Self {
            path,
            inner: Mutex::new(entries),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl AssignmentStore for FileAssignmentStore {
    fn list(&self) -> Vec<AgentAssignment> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .cloned()
            .collect()
    }

    fn put(&self, assignment: AgentAssignment) -> Result<(), GatewayError> {
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let mut staged = guard.clone();
        staged.insert(assignment.agent_id.clone(), assignment);
        let body = serde_json::to_vec_pretty(&staged.values().collect::<Vec<_>>())
            .map_err(|error| GatewayError::Internal(format!("assignments encode: {error}")))?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temp = self.path.with_extension("json.tmp");
        {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp)?;
            file.write_all(&body)?;
            file.sync_all()?;
        }
        if let Err(error) = std::fs::rename(&temp, &self.path) {
            let _ = std::fs::remove_file(&temp);
            return Err(error.into());
        }
        *guard = staged;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_puts_and_replaces() {
        let store = MemoryAssignmentStore::new();
        store
            .put(AgentAssignment::new("agent-1", "ollama", "llama3:8b", None))
            .unwrap();
        store
            .put(AgentAssignment::new(
                "agent-1",
                "ollama",
                "qwen:7b",
                Some(1),
            ))
            .unwrap();
        let rows = store.list();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].model, "qwen:7b");
        assert_eq!(rows[0].gpu, Some(1));
    }

    #[test]
    fn file_store_survives_a_reopen() {
        let dir = agentlink_scratch::private_scratch_root()
            .join(format!("agentlink-assign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("assignments.json");
        {
            let store = FileAssignmentStore::open(&path).unwrap();
            store
                .put(AgentAssignment::new(
                    "agent-1",
                    "lmstudio",
                    "qwen.gguf",
                    Some(0),
                ))
                .unwrap();
        }
        let reopened = FileAssignmentStore::open(&path).unwrap();
        let rows = reopened.list();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].agent_id, "agent-1");
        assert_eq!(rows[0].model, "qwen.gguf");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_store_accepts_a_utf8_bom() {
        let dir = agentlink_scratch::private_scratch_root()
            .join(format!("agentlink-assign-bom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("assignments.json");
        std::fs::write(
            &path,
            "\u{feff}[{\"agentId\":\"a\",\"provider\":\"ollama\",\"modelId\":\"m\",\"updatedAt\":\"now\"}]",
        )
        .unwrap();
        let store = FileAssignmentStore::open(&path).unwrap();
        assert_eq!(store.list().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_store_rejects_corrupt_state() {
        let dir = agentlink_scratch::private_scratch_root()
            .join(format!("agentlink-assign-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("assignments.json");
        std::fs::write(&path, "not json").unwrap();
        assert!(FileAssignmentStore::open(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_store_leaves_in_memory_state_unchanged_when_rename_fails() {
        let dir = agentlink_scratch::private_scratch_root()
            .join(format!("agentlink-assign-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("assignments.json");
        let store = FileAssignmentStore::open(&path).unwrap();
        store
            .put(AgentAssignment::new("agent-1", "ollama", "llama3:8b", None))
            .unwrap();
        // Replace the target file with a non-empty directory so rename fails on
        // both Windows and Unix (even when running as root).
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir_all(path.join("blocker")).unwrap();
        std::fs::write(path.join("blocker").join("keep"), "x").unwrap();

        let err = store.put(AgentAssignment::new(
            "agent-1",
            "lmstudio",
            "qwen3:8b",
            Some(0),
        ));
        assert!(err.is_err(), "rename onto a non-empty directory must fail");
        let rows = store.list();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider, "ollama");
        assert_eq!(rows[0].model, "llama3:8b");
        assert_eq!(rows[0].gpu, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
