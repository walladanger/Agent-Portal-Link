//! Scoped authorization for the remote v1 API (WP-04 extension).
//!
//! The runtime gateway authenticates *devices*; the remote API also needs to
//! know what a device may do. A bearer token that is missing, unknown or
//! revoked is `401`; a live token without the route's scope is `403`.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;

use crate::error::GatewayError;

/// Scopes are intentionally coarse and additive. No scope grants shell access
/// or unconfined filesystem access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    LocalAiRead,
    LocalAiManage,
    AgentsRead,
    AgentsRun,
    McpInvoke,
}

impl Scope {
    pub const ALL: [Scope; 5] = [
        Scope::LocalAiRead,
        Scope::LocalAiManage,
        Scope::AgentsRead,
        Scope::AgentsRun,
        Scope::McpInvoke,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Scope::LocalAiRead => "local_ai:read",
            Scope::LocalAiManage => "local_ai:manage",
            Scope::AgentsRead => "agents:read",
            Scope::AgentsRun => "agents:run",
            Scope::McpInvoke => "mcp:invoke",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Scope::ALL.into_iter().find(|scope| scope.as_str() == value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedPrincipal {
    pub device_id: String,
    pub token_id: String,
    pub scopes: BTreeSet<Scope>,
}

impl ScopedPrincipal {
    pub fn new(
        device_id: impl Into<String>,
        token_id: impl Into<String>,
        scopes: impl IntoIterator<Item = Scope>,
    ) -> Self {
        Self {
            device_id: device_id.into(),
            token_id: token_id.into(),
            scopes: scopes.into_iter().collect(),
        }
    }

    pub fn has(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }

    /// `403` when the token is live but lacks the route's scope.
    pub fn require(&self, scope: Scope) -> Result<(), GatewayError> {
        if self.has(scope) {
            Ok(())
        } else {
            Err(GatewayError::Forbidden(format!(
                "missing required scope {}",
                scope.as_str()
            )))
        }
    }
}

#[async_trait]
pub trait ScopedAuthenticator: Send + Sync {
    async fn authenticate_scoped(&self, token: &str) -> Result<ScopedPrincipal, GatewayError>;
}

/// In-memory token table for tests and for a hub that has not wired WP-05.
///
/// Lookups and comparisons run in constant time with respect to the token, so
/// a wrong token cannot be discovered byte by byte.
#[derive(Debug, Default, Clone)]
pub struct MapScopedAuthenticator {
    entries: Vec<(Vec<u8>, ScopedPrincipal)>,
    revoked: HashSet<String>,
}

impl MapScopedAuthenticator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, token: impl Into<String>, principal: ScopedPrincipal) -> &mut Self {
        self.entries.push((token.into().into_bytes(), principal));
        self
    }

    pub fn revoke(&mut self, token: &str) {
        self.revoked.insert(token.to_string());
    }

    pub fn is_revoked(&self, token: &str) -> bool {
        self.revoked.contains(token)
    }
}

#[async_trait]
impl ScopedAuthenticator for MapScopedAuthenticator {
    async fn authenticate_scoped(&self, token: &str) -> Result<ScopedPrincipal, GatewayError> {
        if token.is_empty() || token.len() > 512 || self.is_revoked(token) {
            return Err(GatewayError::Unauthorized);
        }
        let presented = token.as_bytes();
        let mut found: Option<&ScopedPrincipal> = None;
        for (candidate, principal) in &self.entries {
            if constant_time_eq(candidate, presented) {
                found = Some(principal);
            }
        }
        found.cloned().ok_or(GatewayError::Unauthorized)
    }
}

/// Compare two byte strings without an early exit on the first difference.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    let len = left.len().max(right.len());
    for index in 0..len {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_round_trips_wire_names() {
        for scope in Scope::ALL {
            assert_eq!(Scope::parse(scope.as_str()), Some(scope));
        }
        assert_eq!(Scope::parse("local_ai:write"), None);
    }

    #[test]
    fn constant_time_compare_matches_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(constant_time_eq(b"", b""));
    }

    #[tokio::test]
    async fn missing_scope_is_forbidden_and_revoked_token_is_unauthorized() {
        let mut auth = MapScopedAuthenticator::new();
        auth.insert(
            "alk_read_only_token_value",
            ScopedPrincipal::new("phone-a", "tok-1", [Scope::LocalAiRead]),
        );
        let principal = auth
            .authenticate_scoped("alk_read_only_token_value")
            .await
            .unwrap();
        assert!(principal.require(Scope::LocalAiRead).is_ok());
        assert!(matches!(
            principal.require(Scope::LocalAiManage),
            Err(GatewayError::Forbidden(_))
        ));

        auth.revoke("alk_read_only_token_value");
        assert!(matches!(
            auth.authenticate_scoped("alk_read_only_token_value").await,
            Err(GatewayError::Unauthorized)
        ));
        assert!(matches!(
            auth.authenticate_scoped("alk_unknown").await,
            Err(GatewayError::Unauthorized)
        ));
    }
}

// --- Owner key and chaining -------------------------------------------------

/// Local owner credential: a single 256-bit random token in an owner-only file.
///
/// This is what makes the v1 API usable before the hub serves pairing routes.
/// It grants every scope because it is the machine owner's own key, and the
/// file is created with owner-only permissions.
pub struct OwnerKeyAuthenticator {
    principal: ScopedPrincipal,
    token: Vec<u8>,
}

impl std::fmt::Debug for OwnerKeyAuthenticator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnerKeyAuthenticator")
            .field("token_id", &self.principal.token_id)
            .finish_non_exhaustive()
    }
}

impl OwnerKeyAuthenticator {
    /// Read an existing key file. A short or empty file is refused, and so is
    /// a file that anyone beyond the owner (or SYSTEM/Administrators) can read.
    pub fn from_file(path: &std::path::Path) -> Result<Self, GatewayError> {
        verify_owner_only(path)?;
        let raw = std::fs::read_to_string(path)
            .map_err(|error| GatewayError::Internal(format!("owner key unreadable: {error}")))?;
        Self::from_token(raw.trim())
    }

    pub fn from_token(token: &str) -> Result<Self, GatewayError> {
        let token = token.trim();
        if token.len() < 32 || token.len() > 512 || token.contains(char::is_whitespace) {
            return Err(GatewayError::Internal(
                "owner key must be a single 32-512 character token".into(),
            ));
        }
        Ok(Self {
            principal: ScopedPrincipal::new("local-owner", "owner-key", Scope::ALL),
            token: token.as_bytes().to_vec(),
        })
    }

    /// Load the key file, creating a random one (owner-only) on first run.
    pub fn load_or_create(path: &std::path::Path) -> Result<Self, GatewayError> {
        if path.exists() {
            return Self::from_file(path);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let token = random_token()?;
        write_owner_only(path, &token)?;
        Self::from_token(&token)
    }

    pub fn token_id(&self) -> &str {
        &self.principal.token_id
    }
}

#[async_trait]
impl ScopedAuthenticator for OwnerKeyAuthenticator {
    async fn authenticate_scoped(&self, token: &str) -> Result<ScopedPrincipal, GatewayError> {
        if constant_time_eq(self.token.as_slice(), token.as_bytes()) {
            Ok(self.principal.clone())
        } else {
            Err(GatewayError::Unauthorized)
        }
    }
}

/// 32 bytes from the operating system CSPRNG, hex encoded.
///
/// `getrandom` maps to `BCryptGenRandom` on Windows and `getrandom(2)` on
/// Linux, so the owner key always has full 256-bit entropy. There is no
/// fallback: if the OS source fails, key creation fails closed.
fn random_token() -> Result<String, GatewayError> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| GatewayError::Internal(format!("OS CSPRNG unavailable: {error}")))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(windows)]
fn system_binary(name: &str) -> std::path::PathBuf {
    match std::env::var("SystemRoot") {
        Ok(root) if !root.is_empty() => std::path::Path::new(&root).join("System32").join(name),
        _ => std::path::PathBuf::from(name),
    }
}

/// Current user's SID. Used for the ACL grant and the verification allowlist.
#[cfg(windows)]
fn current_user_sid() -> Result<String, GatewayError> {
    let whoami = system_binary("whoami.exe");
    let output = std::process::Command::new(&whoami)
        .args(["/user", "/fo", "csv", "/nh"])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| {
            GatewayError::Internal(format!("owner key ACL: cannot read the user SID: {error}"))
        })?;
    if !output.status.success() {
        return Err(GatewayError::Internal(
            "owner key ACL: whoami failed; refusing to trust the key file".into(),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let sid = stdout
        .split(['"', ','])
        .map(str::trim)
        .find(|part| part.starts_with("S-1-5-"))
        .map(str::to_string);
    sid.ok_or_else(|| GatewayError::Internal("owner key ACL: no user SID found".into()))
}

/// Restrict the file to the owner (plus SYSTEM, which Windows needs) and fail
/// on any error.
#[cfg(windows)]
fn restrict_to_owner(path: &std::path::Path) -> Result<(), GatewayError> {
    let sid = current_user_sid()?;
    let icacls = system_binary("icacls.exe");
    let target = path.to_string_lossy().to_string();
    let grant_owner = format!("*{sid}:F");
    let status = std::process::Command::new(&icacls)
        .args([
            target.as_str(),
            "/inheritance:r",
            "/grant:r",
            grant_owner.as_str(),
            "*S-1-5-18:F",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|error| {
            GatewayError::Internal(format!("owner key ACL: icacls unavailable: {error}"))
        })?;
    if !status.success() {
        return Err(GatewayError::Internal(format!(
            "owner key ACL: icacls exited with {status}; refusing an unprotected key file"
        )));
    }
    Ok(())
}

#[cfg(not(windows))]
fn restrict_to_owner(path: &std::path::Path) -> Result<(), GatewayError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Fail closed unless only the owner, SYSTEM and Administrators can read the key.
fn verify_owner_only(path: &std::path::Path) -> Result<(), GatewayError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(GatewayError::Internal(format!(
                "owner key file {path:?} is readable by group or others (mode {mode:o}); refusing to use it"
            )));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let sid = current_user_sid()?;
        let sddl = read_dacl_sddl(path)?;
        dacl_grants_only(&sddl, &sid).map_err(|ace| {
            GatewayError::Internal(format!(
                "owner key file {path:?} is readable beyond the owner ({ace}); refusing to use it"
            ))
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(GatewayError::Internal(
            "owner key permissions cannot be verified on this platform".into(),
        ))
    }
}

/// Read the file's DACL as SDDL through `icacls /save`.
///
/// `icacls` is the same tool used to restrict the key, it prints raw SIDs and
/// aliases (not localised account names), and it needs no PowerShell module
/// autoloading, so the result does not depend on the caller's environment.
#[cfg(windows)]
fn read_dacl_sddl(path: &std::path::Path) -> Result<String, GatewayError> {
    let icacls = system_binary("icacls.exe");
    let scratch = agentlink_scratch::ScratchDir::unique("owner-key-acl")
        .map_err(|error| GatewayError::Internal(format!("owner key ACL: scratch dir: {error}")))?;
    let out_file = scratch.path().join("owner.sddl");
    let output = std::process::Command::new(&icacls)
        .arg(path)
        .arg("/save")
        .arg(&out_file)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| {
            GatewayError::Internal(format!("owner key ACL: icacls unavailable: {error}"))
        })?;
    let saved = std::fs::read(&out_file);
    drop(scratch);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(GatewayError::Internal(format!(
            "owner key ACL: icacls /save exited with {}{}; refusing to trust the key file",
            output.status,
            if detail.is_empty() {
                String::new()
            } else {
                format!(" ({detail})")
            }
        )));
    }
    let bytes = saved.map_err(|error| {
        GatewayError::Internal(format!("owner key ACL: cannot read the saved ACL: {error}"))
    })?;
    Ok(decode_icacls_save(&bytes))
}

/// `icacls /save` writes UTF-16LE (no BOM on current Windows); accept a BOM
/// or plain UTF-8 as well.
#[cfg_attr(not(windows), allow(dead_code))]
fn decode_icacls_save(bytes: &[u8]) -> String {
    let (has_bom, body) = match bytes.strip_prefix(&[0xFF, 0xFE]) {
        Some(rest) => (true, rest),
        None => (false, bytes),
    };
    if body.len() >= 2 && (has_bom || body[1] == 0) {
        let units: Vec<u16> = body
            .iter()
            .step_by(2)
            .zip(body.iter().skip(1).step_by(2))
            .map(|(low, high)| u16::from_le_bytes([*low, *high]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(body).into_owned()
    }
}

/// Check the saved DACL: every ACE that grants access must name the current
/// user, SYSTEM or the Administrators group. Returns the offending ACE (or a
/// reason) so the refusal is diagnosable; unknown ACE kinds, unknown
/// aliases such as Everyone (`WD`), Users (`BU`) or Authenticated Users
/// (`AU`), a missing or NULL (`D:NO_ACCESS_CONTROL`) DACL, and empty or
/// malformed DACLs are all refused. Deny ACEs only narrow access and are
/// ignored.
#[cfg_attr(not(windows), allow(dead_code))]
fn dacl_grants_only(saved: &str, user_sid: &str) -> Result<(), String> {
    // `icacls /save` prints the file name on the first line, then the SDDL.
    let sddl = saved
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .nth(1)
        .ok_or_else(|| "no ACL was saved".to_string())?;
    let dacl = sddl
        .find("D:")
        .map(|start| &sddl[start + 2..])
        .ok_or_else(|| "no DACL present (everyone has access)".to_string())?;
    // The DACL starts with zero or more flag characters (`P`, `A`, `R`, `I`)
    // followed immediately by one or more `(...)` ACEs. Refuse a NULL DACL
    // (`D:NO_ACCESS_CONTROL`), an empty DACL with no ACEs, or unknown flags.
    let first_ace = dacl
        .find('(')
        .ok_or_else(|| "DACL has no ACEs (or is a NULL DACL)".to_string())?;
    let flags = &dacl[..first_ace];
    if !flags.chars().all(|ch| matches!(ch, 'P' | 'A' | 'R' | 'I')) {
        return Err(format!("unexpected DACL flags ({flags})"));
    }
    let mut rest = &dacl[first_ace..];
    while let Some(after_open) = rest.strip_prefix('(') {
        let close = after_open
            .find(')')
            .ok_or_else(|| "malformed ACE".to_string())?;
        let ace = &after_open[..close];
        rest = &after_open[close + 1..];
        let fields: Vec<&str> = ace.split(';').collect();
        let kind = fields.first().copied().unwrap_or_default();
        match kind {
            // Deny, audit and alarm entries never widen access.
            "D" | "OD" | "XD" | "ZD" | "AU" | "AL" | "OU" | "OL" | "XU" | "ML" | "RA" | "SP" => {
                continue
            }
            "A" | "OA" | "XA" | "ZA" => {}
            _ => return Err(format!("unrecognised ACE ({ace})")),
        }
        let trustee = fields.get(5).copied().unwrap_or_default();
        let trusted = match trustee {
            "SY" | "BA" => true,
            // SDDL abbreviates the built-in local Administrator (RID 500) and
            // local/network service SIDs; accept each alias only when it names
            // the current user.
            "LA" => user_sid.ends_with("-500"),
            "LS" => user_sid.eq_ignore_ascii_case("S-1-5-19"),
            "NS" => user_sid.eq_ignore_ascii_case("S-1-5-20"),
            other => {
                other.eq_ignore_ascii_case("S-1-5-18")
                    || other.eq_ignore_ascii_case("S-1-5-32-544")
                    || other.eq_ignore_ascii_case(user_sid)
            }
        };
        if !trusted {
            return Err(format!("allow ACE for {trustee}"));
        }
    }
    // Only end-of-string or a SACL (`S:...`) may follow the DACL ACE list.
    if !rest.is_empty() && !rest.starts_with("S:") {
        return Err(format!("unexpected trailing DACL text ({rest})"));
    }
    Ok(())
}

fn write_owner_only(path: &std::path::Path, token: &str) -> Result<(), GatewayError> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    drop(file);
    restrict_to_owner(path)?;
    verify_owner_only(path)
}

/// Try every authenticator; a token is accepted if any one accepts it.
///
/// Failure is always `401` so a caller cannot learn which store a token came
/// from, and a revoked token from one store stays rejected.
pub struct ChainAuthenticator {
    authenticators: Vec<Arc<dyn ScopedAuthenticator>>,
}

impl ChainAuthenticator {
    pub fn new(authenticators: Vec<Arc<dyn ScopedAuthenticator>>) -> Self {
        Self { authenticators }
    }
}

#[async_trait]
impl ScopedAuthenticator for ChainAuthenticator {
    async fn authenticate_scoped(&self, token: &str) -> Result<ScopedPrincipal, GatewayError> {
        for authenticator in &self.authenticators {
            if let Ok(principal) = authenticator.authenticate_scoped(token).await {
                return Ok(principal);
            }
        }
        Err(GatewayError::Unauthorized)
    }
}

#[cfg(test)]
mod owner_key_tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn owner_key_grants_every_scope_and_rejects_others() {
        let authenticator = OwnerKeyAuthenticator::from_token(&"a".repeat(64)).unwrap();
        let principal = authenticator
            .authenticate_scoped(&"a".repeat(64))
            .await
            .unwrap();
        for scope in Scope::ALL {
            assert!(principal.has(scope), "{}", scope.as_str());
        }
        assert!(authenticator
            .authenticate_scoped(&"b".repeat(64))
            .await
            .is_err());
        assert!(OwnerKeyAuthenticator::from_token("short").is_err());
        assert!(OwnerKeyAuthenticator::from_token("has space in the token value here").is_err());
    }

    #[tokio::test]
    async fn load_or_create_writes_once_and_reloads() {
        let dir = agentlink_scratch::private_scratch_root()
            .join(format!("agentlink-owner-key-{}", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let path = dir.join("v1-api.key");
        let first = OwnerKeyAuthenticator::load_or_create(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.trim().len(), 64);
        let second = OwnerKeyAuthenticator::load_or_create(&path).unwrap();
        assert!(second.authenticate_scoped(raw.trim()).await.is_ok());
        assert!(first.authenticate_scoped(raw.trim()).await.is_ok());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn chain_accepts_either_store_and_fails_closed() {
        let owner = Arc::new(OwnerKeyAuthenticator::from_token(&"c".repeat(64)).unwrap());
        let mut map = MapScopedAuthenticator::new();
        map.insert(
            "alk_paired_device_token_value",
            ScopedPrincipal::new("phone", "tok-1", [Scope::LocalAiRead]),
        );
        let chain = ChainAuthenticator::new(vec![owner, Arc::new(map)]);
        assert!(chain
            .authenticate_scoped(&"c".repeat(64))
            .await
            .unwrap()
            .has(Scope::LocalAiManage));
        assert!(chain
            .authenticate_scoped("alk_paired_device_token_value")
            .await
            .is_ok());
        assert!(chain.authenticate_scoped("alk_nope").await.is_err());
    }
}

#[cfg(test)]
mod owner_key_permission_tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_key(name: &str) -> PathBuf {
        let dir = agentlink_scratch::private_scratch_root()
            .join(format!("agentlink-key-acl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("v1-api.key")
    }

    #[tokio::test]
    async fn creates_a_verified_owner_only_key_and_reloads_it() {
        let path = temp_key("create");
        let created = OwnerKeyAuthenticator::load_or_create(&path).expect("key creation");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.trim().len(), 64);
        assert!(verify_owner_only(&path).is_ok());
        assert!(created.authenticate_scoped(raw.trim()).await.is_ok());
        // A second open reuses the same key after re-verifying permissions.
        let reopened = OwnerKeyAuthenticator::load_or_create(&path).expect("reload");
        assert!(reopened.authenticate_scoped(raw.trim()).await.is_ok());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn refuses_a_key_readable_by_everyone() {
        let path = temp_key("everyone");
        OwnerKeyAuthenticator::load_or_create(&path).expect("seed key");
        let icacls = system_binary("icacls.exe");
        let status = std::process::Command::new(&icacls)
            .args([path.to_string_lossy().as_ref(), "/grant", "*S-1-1-0:(R)"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "fixture must add the Everyone ACE");
        let refusal = OwnerKeyAuthenticator::from_file(&path)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("readable beyond the owner") && refusal.contains("WD"),
            "a world-readable key must be refused for the Everyone ACE, got: {refusal}"
        );
        assert!(OwnerKeyAuthenticator::load_or_create(&path).is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn refuses_a_key_that_inherits_foreign_aces() {
        let path = temp_key("inherited");
        // Give the directory an inheritable ACE for Authenticated Users, so a
        // plain write below it inherits a foreign grant on any machine.
        let icacls = system_binary("icacls.exe");
        let status = std::process::Command::new(&icacls)
            .args([
                path.parent().unwrap().to_string_lossy().as_ref(),
                "/grant",
                "*S-1-5-11:(OI)(CI)(R)",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "fixture must add the inheritable ACE");
        let raw = "b".repeat(64);
        std::fs::write(&path, format!("{raw}\n")).unwrap();
        assert!(
            OwnerKeyAuthenticator::from_file(&path).is_err(),
            "an inherited, non-owner-only key must be refused"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_a_group_readable_key() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_key("mode");
        OwnerKeyAuthenticator::load_or_create(&path).expect("seed key");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(OwnerKeyAuthenticator::from_file(&path).is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}

#[cfg(test)]
mod dacl_parser_tests {
    use super::{dacl_grants_only, decode_icacls_save};

    const USER: &str = "S-1-5-21-1-2-3-1001";

    fn saved(sddl: &str) -> String {
        format!("v1-api.key\r\n{sddl}\r\n\r\n")
    }

    #[test]
    fn owner_system_and_administrators_pass() {
        let sddl = saved("D:PAI(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;S-1-5-21-1-2-3-1001)");
        assert!(dacl_grants_only(&sddl, USER).is_ok());
        let lowercase = saved("D:P(A;;FA;;;s-1-5-21-1-2-3-1001)(A;;FA;;;S-1-5-18)");
        assert!(dacl_grants_only(&lowercase, USER).is_ok());
        // Built-in local Administrator (RID 500) is abbreviated as `LA` in SDDL.
        let builtin_admin = saved("D:PAI(A;;FA;;;SY)(A;;FA;;;LA)");
        assert!(dacl_grants_only(&builtin_admin, "S-1-5-21-1-2-3-500").is_ok());
        assert!(dacl_grants_only(&builtin_admin, USER).is_err());
        // Trailing SACL is allowed without leaking into the DACL.
        let with_sacl = saved("D:PAI(A;;FA;;;SY)(A;;FA;;;S-1-5-21-1-2-3-1001)S:AI(ML;;NW;;;ME)");
        assert!(dacl_grants_only(&with_sacl, USER).is_ok());
    }

    #[test]
    fn owner_prefix_is_ignored_and_deny_aces_are_harmless() {
        let sddl = saved("O:BAG:SYD:PAI(D;;FR;;;WD)(A;;FA;;;SY)");
        assert!(dacl_grants_only(&sddl, USER).is_ok());
    }

    #[test]
    fn everyone_users_and_authenticated_users_are_refused() {
        for alias in ["WD", "BU", "AU", "IU", "AN", "S-1-1-0", "S-1-5-11"] {
            let sddl = saved(&format!("D:PAI(A;;FA;;;SY)(A;;FR;;;{alias})"));
            let err = dacl_grants_only(&sddl, USER).unwrap_err();
            assert!(err.contains(alias), "{alias}: {err}");
        }
    }

    #[test]
    fn another_user_is_refused_even_with_the_same_prefix() {
        let sddl = saved("D:P(A;;FA;;;S-1-5-21-1-2-3-1002)");
        assert!(dacl_grants_only(&sddl, USER).is_err());
        let sddl = saved("D:P(A;;FA;;;S-1-5-21-1-2-3-10011)");
        assert!(dacl_grants_only(&sddl, USER).is_err());
    }

    #[test]
    fn missing_dacl_unknown_ace_kinds_and_garbage_fail_closed() {
        assert!(dacl_grants_only("v1-api.key\r\nO:BAG:SY\r\n", USER).is_err());
        assert!(dacl_grants_only("v1-api.key\r\n", USER).is_err());
        assert!(dacl_grants_only("", USER).is_err());
        // NULL DACL grants Everyone full access; empty DACL has no valid ACEs.
        assert!(dacl_grants_only(&saved("D:NO_ACCESS_CONTROL"), USER).is_err());
        assert!(dacl_grants_only(&saved("D:P"), USER).is_err());
        assert!(dacl_grants_only(&saved("D:P(Q;;FA;;;SY)"), USER).is_err());
        assert!(dacl_grants_only(&saved("D:P(A;;FA;;;SY"), USER).is_err());
        assert!(dacl_grants_only(&saved("D:P(A;;FA;;;SY)garbage"), USER).is_err());
        // An object-allow ACE for Everyone is an allow, not a deny.
        assert!(dacl_grants_only(&saved("D:P(OA;;FA;;;WD)"), USER).is_err());
    }

    #[test]
    fn decodes_utf16le_with_and_without_bom() {
        let text = "v1-api.key\r\nD:P(A;;FA;;;SY)\r\n";
        let mut plain: Vec<u8> = Vec::new();
        for unit in text.encode_utf16() {
            plain.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_icacls_save(&plain), text);
        let mut with_bom = vec![0xFF, 0xFE];
        with_bom.extend_from_slice(&plain);
        assert_eq!(decode_icacls_save(&with_bom), text);
        assert_eq!(decode_icacls_save(text.as_bytes()), text);
    }
}
