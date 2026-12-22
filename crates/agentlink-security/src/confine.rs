//! Keep agent working directories and hub file/terminal paths inside a root.
//!
//! The check is lexical and treats `/` and `\` as separators on every host, so
//! Windows paths are testable on Linux. `C:\proj` does not contain
//! `C:\proj-evil`. `..` cannot climb out of the root.
//!
//! [`confine_canonical`] asks the filesystem when the path exists, which refuses
//! a symlink that leaves the root. Junctions and 8.3 short names were not
//! executed on Windows by this agent.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfineError {
    #[error("project root must be absolute")]
    RootMustBeAbsolute,
    #[error("path escapes the project root")]
    OutsideRoot,
    #[error("path contains an empty or illegal component")]
    IllegalComponent,
    #[error("path could not be resolved")]
    Resolve,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinedPath {
    pub path: PathBuf,
    pub resolved_symlinks: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LexicalPath {
    drive: Option<String>,
    unc: Option<(String, String)>,
    absolute: bool,
    parts: Vec<String>,
    sep: char,
}

pub fn confine_lexical(root: &Path, candidate: &Path) -> Result<ConfinedPath, ConfineError> {
    let root_text = root.to_string_lossy();
    let candidate_text = candidate.to_string_lossy();
    let root_path = parse_lexical(&root_text)?;
    if !root_path.absolute {
        return Err(ConfineError::RootMustBeAbsolute);
    }
    let candidate_path = parse_lexical(&candidate_text)?;
    let mut combined = if candidate_path.absolute {
        candidate_path
    } else {
        let mut joined = root_path.clone();
        joined.parts.extend(candidate_path.parts);
        joined
    };
    combined.parts = resolve_dots(&combined.parts)?;
    if combined.drive != root_path.drive || combined.unc != root_path.unc {
        return Err(ConfineError::OutsideRoot);
    }
    if !combined.parts.starts_with(&root_path.parts) {
        return Err(ConfineError::OutsideRoot);
    }
    combined.sep = root_path.sep;
    Ok(ConfinedPath {
        path: PathBuf::from(combined.render()),
        resolved_symlinks: false,
    })
}

pub fn confine_canonical(root: &Path, candidate: &Path) -> Result<ConfinedPath, ConfineError> {
    let lexical = confine_lexical(root, candidate)?;
    let root_real = match root.canonicalize() {
        Ok(path) => path,
        Err(_) => return Err(ConfineError::Resolve),
    };
    match lexical.path.canonicalize() {
        Ok(path_real) => confine_lexical(&root_real, &path_real).map(|mut confined| {
            confined.resolved_symlinks = true;
            confined.path = path_real;
            confined
        }),
        Err(_) => Ok(lexical),
    }
}

fn parse_lexical(raw: &str) -> Result<LexicalPath, ConfineError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(ConfineError::IllegalComponent);
    }
    let sep = if raw.contains('\\') { '\\' } else { '/' };
    let unified = raw.replace('/', "\\");
    // Windows `canonicalize` returns verbatim paths prefixed with `\\?\` (or
    // `\\?\UNC\` for UNC shares). Strip that prefix so the rest parses as an
    // ordinary drive or UNC path.
    let unified = if let Some(rest) = unified.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{rest}")
    } else if let Some(rest) = unified.strip_prefix("\\\\?\\") {
        rest.to_string()
    } else {
        unified
    };
    let unc = unified.starts_with("\\\\");
    let mut rest = unified.as_str();
    let mut drive = None;
    let mut unc_parts = None;
    let mut absolute = false;
    if unc {
        rest = rest.trim_start_matches('\\');
        let mut bits = rest.split('\\').filter(|part| !part.is_empty());
        let server = bits.next().unwrap_or("");
        let share = bits.next().unwrap_or("");
        if server.is_empty() || share.is_empty() {
            return Err(ConfineError::IllegalComponent);
        }
        validate_component(server)?;
        validate_component(share)?;
        unc_parts = Some((server.to_string(), share.to_string()));
        absolute = true;
        let consumed = format!("\\\\{server}\\{share}");
        rest = unified
            .get(consumed.len()..)
            .unwrap_or("")
            .trim_start_matches('\\');
    } else if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
        let letter = rest.as_bytes()[0];
        if !letter.is_ascii_alphabetic() {
            return Err(ConfineError::IllegalComponent);
        }
        drive = Some(format!("{}:", (letter as char).to_ascii_uppercase()));
        rest = &rest[2..];
        if rest.starts_with('\\') {
            absolute = true;
            rest = rest.trim_start_matches('\\');
        }
    } else if rest.starts_with('\\') {
        absolute = true;
        rest = rest.trim_start_matches('\\');
    }
    let mut parts = Vec::new();
    if !rest.is_empty() {
        for part in rest.split('\\') {
            if part.is_empty() || part == "." {
                continue;
            }
            validate_component(part)?;
            parts.push(part.to_string());
        }
    }
    Ok(LexicalPath {
        drive,
        unc: unc_parts,
        absolute,
        parts,
        sep,
    })
}

fn validate_component(part: &str) -> Result<(), ConfineError> {
    if part.is_empty() || part.contains('\0') || part.contains(':') || part == ".." {
        // `..` is handled by the resolver, not rejected as a component name here.
        if part == ".." {
            return Ok(());
        }
        return Err(ConfineError::IllegalComponent);
    }
    Ok(())
}

fn resolve_dots(parts: &[String]) -> Result<Vec<String>, ConfineError> {
    let mut out = Vec::new();
    for part in parts {
        if part == "." {
            continue;
        }
        if part == ".." {
            if out.pop().is_none() {
                return Err(ConfineError::OutsideRoot);
            }
            continue;
        }
        validate_component(part)?;
        out.push(part.clone());
    }
    Ok(out)
}

impl LexicalPath {
    fn render(&self) -> String {
        let sep = self.sep;
        let body = self.parts.join(&sep.to_string());
        if let Some((server, share)) = &self.unc {
            if body.is_empty() {
                format!("{sep}{sep}{server}{sep}{share}")
            } else {
                format!("{sep}{sep}{server}{sep}{share}{sep}{body}")
            }
        } else if let Some(drive) = &self.drive {
            if self.absolute {
                if body.is_empty() {
                    format!("{drive}{sep}")
                } else {
                    format!("{drive}{sep}{body}")
                }
            } else if body.is_empty() {
                drive.clone()
            } else {
                format!("{drive}{body}")
            }
        } else if self.absolute {
            format!("{sep}{body}")
        } else {
            body
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_children_and_rejects_siblings_and_dotdot() {
        let root = Path::new("/home/ada/proj");
        let child = confine_lexical(root, Path::new("src/main.rs")).unwrap();
        assert_eq!(child.path, Path::new("/home/ada/proj/src/main.rs"));
        assert!(confine_lexical(root, Path::new("../other")).is_err());
        assert!(confine_lexical(root, Path::new("/home/ada/proj-evil/file")).is_err());
        assert!(confine_lexical(root, Path::new("foo/../../etc/passwd")).is_err());
        assert!(confine_lexical(root, Path::new("/home/ada/proj/../../etc/passwd")).is_err());
        let same = confine_lexical(root, Path::new("/home/ada/proj")).unwrap();
        assert_eq!(same.path, PathBuf::from("/home/ada/proj"));
    }

    #[test]
    fn windows_prefixes_do_not_collapse_into_a_sibling() {
        let root = Path::new(r"C:\projects\app");
        let ok = confine_lexical(root, Path::new(r"src\main.rs")).unwrap();
        assert_eq!(ok.path, PathBuf::from(r"C:\projects\app\src\main.rs"));
        assert!(confine_lexical(root, Path::new(r"C:\projects\app-evil\file")).is_err());
        assert!(confine_lexical(root, Path::new(r"..\windows\system32")).is_err());
        assert!(confine_lexical(root, Path::new(r"C:\projects\app\foo\..\..\windows")).is_err());
        assert!(confine_lexical(root, Path::new(r"D:\projects\app\src")).is_err());
        assert!(confine_lexical(root, Path::new(r"src\file:stream")).is_err());
    }

    #[test]
    fn unc_roots_stay_on_their_share() {
        let root = Path::new(r"\\server\share\proj");
        let ok = confine_lexical(root, Path::new("a.txt")).unwrap();
        assert_eq!(ok.path, PathBuf::from(r"\\server\share\proj\a.txt"));
        assert!(confine_lexical(root, Path::new(r"\\server\share\other")).is_err());
        assert!(confine_lexical(root, Path::new(r"\\other\share\proj")).is_err());
    }

    #[test]
    fn relative_roots_are_rejected() {
        assert_eq!(
            confine_lexical(Path::new("relative"), Path::new("a")).unwrap_err(),
            ConfineError::RootMustBeAbsolute
        );
    }

    #[test]
    fn canonical_confine_accepts_a_real_child_and_rejects_a_symlink_escape() {
        let unique = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos();
        let root =
            agentlink_scratch::private_scratch_root().join(format!("agentlink-confine-{unique}"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let confined = confine_canonical(&root, Path::new("src/main.rs")).unwrap();
        assert!(!confined.resolved_symlinks);
        assert!(confined.path.ends_with("main.rs"));
        let file = root.join("src").join("main.rs");
        std::fs::write(&file, b"ok").unwrap();
        let resolved = confine_canonical(&root, &file).unwrap();
        assert!(resolved.resolved_symlinks);
        assert!(confine_canonical(&root, Path::new("../outside")).is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/passwd", root.join("escape")).unwrap();
            assert!(confine_canonical(&root, Path::new("escape")).is_err());
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
