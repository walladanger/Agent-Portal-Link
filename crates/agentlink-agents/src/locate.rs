//! Find agent commands on PATH and in the known install folders.
//!
//! Search order: PATH (what `where.exe` searches), npm global prefix
//! (`%APPDATA%\npm`), `%LOCALAPPDATA%\Programs`, scoop shims, then the ZCode
//! bundle path. The first hit is the one a version probe runs.

use std::fs;
use std::path::{Path, PathBuf};

use crate::paths::PathContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocateSource {
    Path,
    NpmGlobal,
    LocalPrograms,
    ScoopShims,
    ZcodeInstall,
    WhereExe,
}

impl LocateSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::NpmGlobal => "npm-global",
            Self::LocalPrograms => "local-programs",
            Self::ScoopShims => "scoop-shims",
            Self::ZcodeInstall => "zcode-install",
            Self::WhereExe => "where.exe",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedCommand {
    pub path: PathBuf,
    pub source: LocateSource,
}

#[derive(Debug, Clone)]
pub struct LocateContext<'a> {
    pub paths: &'a PathContext,
    pub path_dirs: &'a [PathBuf],
    /// Ask `where.exe` as a last resort. Set only when `path_dirs` came from
    /// the process environment; an explicit list (tests, sandboxes) must not
    /// see host PATH entries.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub search_host_path: bool,
}

pub fn locate(command: &str, ctx: &LocateContext<'_>) -> Vec<LocatedCommand> {
    let direct = Path::new(command);
    if direct.is_absolute() || command.contains('/') || command.contains('\\') {
        if is_runnable(direct) {
            return vec![LocatedCommand {
                path: direct.to_path_buf(),
                source: LocateSource::Path,
            }];
        }
        return Vec::new();
    }
    let mut found = Vec::new();
    push_unique(
        &mut found,
        search_path_dirs(command, ctx.path_dirs),
        LocateSource::Path,
    );
    push_unique(
        &mut found,
        search_dir(&ctx.paths.npm_global_dir(), command),
        LocateSource::NpmGlobal,
    );
    push_unique(
        &mut found,
        search_programs(&ctx.paths.local_programs_dir(), command),
        LocateSource::LocalPrograms,
    );
    push_unique(
        &mut found,
        search_dir(&ctx.paths.scoop_shims_dir(), command),
        LocateSource::ScoopShims,
    );
    // The desktop bundle is the Zcode CLI, not the ACP bridge. Only report it
    // when the caller is looking for `zcode` itself.
    if command.eq_ignore_ascii_case("zcode") {
        push_unique(
            &mut found,
            zcode_bundles(ctx.paths),
            LocateSource::ZcodeInstall,
        );
    }
    #[cfg(windows)]
    if ctx.search_host_path {
        push_unique(&mut found, where_exe(command), LocateSource::WhereExe);
    }
    found
}

fn push_unique(found: &mut Vec<LocatedCommand>, paths: Vec<PathBuf>, source: LocateSource) {
    for path in paths {
        if found
            .iter()
            .any(|existing| same_file(&existing.path, &path))
        {
            continue;
        }
        found.push(LocatedCommand { path, source });
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn search_path_dirs(command: &str, dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    for dir in dirs {
        hits.extend(candidate_files(dir, command));
    }
    hits
}

fn search_dir(dir: &Path, command: &str) -> Vec<PathBuf> {
    candidate_files(dir, command)
}

fn search_programs(programs: &Path, command: &str) -> Vec<PathBuf> {
    let mut hits = candidate_files(programs, command);
    let nested = programs.join(command);
    hits.extend(candidate_files(&nested, command));
    hits
}

fn zcode_bundles(paths: &PathContext) -> Vec<PathBuf> {
    paths
        .zcode_bundle_candidates()
        .into_iter()
        .filter(|path| path.is_file())
        .collect()
}

fn candidate_files(dir: &Path, command: &str) -> Vec<PathBuf> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut names = vec![command.to_string()];
    #[cfg(windows)]
    {
        for ext in [".exe", ".cmd", ".bat", ".com"] {
            names.push(format!("{command}{ext}"));
        }
    }
    #[cfg(not(windows))]
    {
        names.push(format!("{command}.exe"));
        names.push(format!("{command}.cmd"));
    }
    names
        .into_iter()
        .map(|name| dir.join(name))
        .filter(|path| is_runnable(path))
        .collect()
}

#[allow(clippy::needless_bool)]
fn is_runnable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(windows)]
fn where_exe(command: &str) -> Vec<PathBuf> {
    let output = match std::process::Command::new("where.exe")
        .arg(command)
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return Vec::new(),
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .collect()
}

pub fn path_dirs_from_env() -> Vec<PathBuf> {
    match std::env::var_os("PATH") {
        Some(value) => std::env::split_paths(&value).collect(),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    fn touch_exec(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = File::create(path).unwrap();
        writeln!(file, "#!/bin/sh").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = file.metadata().unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn finds_npm_scoop_and_programs_before_using_path() {
        let root = agentlink_scratch::private_scratch_root().join(format!(
            "agentlink-locate-{}-{}",
            std::process::id(),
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
            debugging_logs_root: None,
        };
        touch_exec(&paths.npm_global_dir().join("gemini"));
        touch_exec(&paths.scoop_shims_dir().join("goose"));
        touch_exec(
            &paths
                .local_programs_dir()
                .join("codex-acp")
                .join("codex-acp"),
        );
        let path_dir = root.join("bin");
        touch_exec(&path_dir.join("opencode"));
        let ctx = LocateContext {
            paths: &paths,
            path_dirs: &[path_dir],
            search_host_path: false,
        };
        assert_eq!(locate("gemini", &ctx)[0].source, LocateSource::NpmGlobal);
        assert_eq!(locate("goose", &ctx)[0].source, LocateSource::ScoopShims);
        assert_eq!(
            locate("codex-acp", &ctx)[0].source,
            LocateSource::LocalPrograms
        );
        assert_eq!(locate("opencode", &ctx)[0].source, LocateSource::Path);
        assert!(locate("agentlink-missing-tool", &ctx).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_the_documented_zcode_bundle() {
        let root = agentlink_scratch::private_scratch_root().join(format!(
            "agentlink-zcode-{}-{}",
            std::process::id(),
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
            debugging_logs_root: None,
        };
        let bundle = paths.zcode_bundle_candidates()[0].clone();
        touch_exec(&bundle);
        let ctx = LocateContext {
            paths: &paths,
            path_dirs: &[],
            search_host_path: false,
        };
        let hits = locate("zcode", &ctx);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source, LocateSource::ZcodeInstall);
        assert!(locate("agentlink-missing-tool", &ctx).is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
