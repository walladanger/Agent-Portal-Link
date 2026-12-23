use rand::RngCore;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::PairingError;

/// 32-byte HMAC pepper for device-token hashes.
///
/// Windows uses Credential Manager (see `credential_pepper`) and falls back to a
/// file only when that API fails. Other platforms use the file, because this
/// crate is developed on Linux. The file is not `config.toml`.
pub trait PepperStore: Send + Sync {
    fn pepper(&self) -> Result<Vec<u8>, PairingError>;
}

/// Pepper kept in memory. Tests use this so they never touch the disk secret.
#[derive(Clone)]
pub struct MemoryPepper {
    bytes: Vec<u8>,
}

impl MemoryPepper {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    pub fn random() -> Self {
        let mut bytes = vec![0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        Self { bytes }
    }
}

impl PepperStore for MemoryPepper {
    fn pepper(&self) -> Result<Vec<u8>, PairingError> {
        Ok(self.bytes.clone())
    }
}

/// Raw 32-byte file, created on first use. Unix mode is `0600`.
pub struct FilePepper {
    path: PathBuf,
}

impl FilePepper {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl PepperStore for FilePepper {
    fn pepper(&self) -> Result<Vec<u8>, PairingError> {
        if self.path.is_file() {
            let bytes = fs::read(&self.path).map_err(|e| PairingError::Pepper(e.to_string()))?;
            if bytes.len() != 32 {
                return Err(PairingError::Pepper(format!(
                    "pepper file {} is {} bytes, expected 32",
                    self.path.display(),
                    bytes.len()
                )));
            }
            return Ok(bytes);
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| PairingError::Pepper(e.to_string()))?;
        }
        let mut bytes = vec![0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        write_new_secret(&self.path, &bytes)?;
        Ok(bytes)
    }
}

fn write_new_secret(path: &Path, bytes: &[u8]) -> Result<(), PairingError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => file
            .write_all(bytes)
            .map_err(|e| PairingError::Pepper(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(PairingError::Pepper(e.to_string())),
    }
}

/// Credential Manager on Windows, file pepper everywhere else (and as a fallback).
pub fn system_pepper(state_dir: &Path) -> Arc<dyn PepperStore> {
    let file = FilePepper::new(state_dir.join("device-token.pepper"));
    #[cfg(windows)]
    {
        Arc::new(CredentialManagerPepper { fallback: file })
    }
    #[cfg(not(windows))]
    {
        Arc::new(file)
    }
}

#[cfg(windows)]
struct CredentialManagerPepper {
    fallback: FilePepper,
}

#[cfg(windows)]
impl PepperStore for CredentialManagerPepper {
    fn pepper(&self) -> Result<Vec<u8>, PairingError> {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        let entry = match keyring::Entry::new("AgentLink", "device-token-pepper") {
            Ok(entry) => entry,
            Err(_) => return self.fallback.pepper(),
        };
        match entry.get_password() {
            Ok(stored) => {
                let bytes = STANDARD
                    .decode(stored.trim())
                    .map_err(|e| PairingError::Pepper(e.to_string()))?;
                if bytes.len() != 32 {
                    return Err(PairingError::Pepper(
                        "credential manager pepper is not 32 bytes".into(),
                    ));
                }
                Ok(bytes)
            }
            Err(keyring::Error::NoEntry) => {
                let mut bytes = vec![0u8; 32];
                rand::thread_rng().fill_bytes(&mut bytes);
                let encoded = STANDARD.encode(&bytes);
                if entry.set_password(&encoded).is_err() {
                    return self.fallback.pepper();
                }
                Ok(bytes)
            }
            Err(_) => self.fallback.pepper(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn file_pepper_round_trips_and_is_stable() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = agentlink_scratch::private_scratch_root().join(format!("agentlink-pepper-{n}"));
        let store = FilePepper::new(&path);
        let first = store.pepper().unwrap();
        let second = store.pepper().unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = fs::remove_file(&path);
    }
}
