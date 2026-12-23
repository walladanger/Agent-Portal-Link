//! Scratch files for one user account.
//!
//! The process-wide temporary directory is shared on many systems. A file
//! created there under a predictable name can be planted or read by another
//! account before this process uses it. Scratch files go under the current
//! user's local state directory instead, in a directory this process created
//! that is not a symlink.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// A directory under the private scratch root. Removed when dropped.
pub struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    /// Create `<scratch-root>/<label>-<random>` with mode `0700` on Unix.
    pub fn unique(label: &str) -> io::Result<Self> {
        let root = try_private_scratch_root()?;
        let path = root.join(format!("{}-{}", sanitize_label(label), random_token()?));
        fs::create_dir(&path)?;
        if symlink_metadata_is_link(&path)? {
            let _ = fs::remove_dir(&path);
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "scratch directory is a symlink",
            ));
        }
        restrict_dir(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// `<local state>/AgentLink/scratch`, created if needed.
///
/// Tests use this as a base and add their own suffix. Production code that
/// writes a file another process will read should use [`ScratchDir`] so the
/// name is not predictable and the directory is removed afterwards.
pub fn private_scratch_root() -> PathBuf {
    try_private_scratch_root().expect("private scratch directory")
}

pub fn try_private_scratch_root() -> io::Result<PathBuf> {
    let root = scratch_base()?.join("AgentLink").join("scratch");
    fs::create_dir_all(&root)?;
    if symlink_metadata_is_link(&root)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "scratch root is a symlink",
        ));
    }
    restrict_dir(&root)?;
    Ok(root)
}

/// Write `name` inside `dir` with `create_new`, so an existing file is not
/// replaced. Unix mode is `0600`.
pub fn write_private_file(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    if !valid_file_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "scratch file name",
        ));
    }
    let path = dir.join(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(path)
}

fn scratch_base() -> io::Result<PathBuf> {
    if let Some(path) = env_path("AGENTLINK_SCRATCH_ROOT") {
        return Ok(path);
    }
    #[cfg(windows)]
    if let Some(path) = env_path("LOCALAPPDATA") {
        return Ok(path);
    }
    #[cfg(not(windows))]
    {
        if let Some(path) = env_path("XDG_STATE_HOME") {
            return Ok(path);
        }
        if let Some(home) = env_path("HOME") {
            return Ok(home.join(".local").join("state"));
        }
    }
    Ok(std::env::current_dir()?.join(".agentlink-scratch"))
}

fn env_path(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name)?;
    if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}

fn sanitize_label(label: &str) -> String {
    let mut out = String::new();
    for ch in label.chars().take(48) {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    if out.is_empty() {
        "scratch".to_string()
    } else {
        out
    }
}

fn valid_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
        && name.len() <= 80
}

fn random_token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|err| io::Error::new(io::ErrorKind::Other, err.to_string()))?;
    let mut out = String::with_capacity(32);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

fn symlink_metadata_is_link(path: &Path) -> io::Result<bool> {
    Ok(fs::symlink_metadata(path)?.file_type().is_symlink())
}

fn restrict_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_root_is_absolute_and_not_a_symlink() {
        let root = try_private_scratch_root().unwrap();
        assert!(root.is_absolute());
        assert!(root.ends_with(Path::new("AgentLink").join("scratch")));
        assert!(!fs::symlink_metadata(&root)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn unique_dir_is_removed_on_drop_and_file_is_create_new() {
        let dir = ScratchDir::unique("unit").unwrap();
        let path = dir.path().to_path_buf();
        assert!(path.is_dir());
        let file = write_private_file(&path, "note.txt", b"secret").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"secret");
        assert!(write_private_file(&path, "note.txt", b"other").is_err());
        assert!(write_private_file(&path, "../note.txt", b"x").is_err());
        drop(dir);
        assert!(!path.exists());
    }
}
