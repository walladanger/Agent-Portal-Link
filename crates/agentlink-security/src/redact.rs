//! One redaction layer for every log, audit line, and diagnostics export.
//!
//! Tokens, pairing codes, API-key shapes, and Authorization headers become
//! `[redacted]`. ACP message bodies are removed unless developer logging is on.
//! The replacement is the literal from the spec, not a length-preserving mask.

use std::borrow::Cow;
use std::io::{self, Write};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

pub const REDACTED: &str = "[redacted]";

/// Logging defaults from the spec. The hub applies retention; this crate owns
/// the redaction switch those files must pass through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RedactionPolicy {
    /// When false (the default), `t: acp` frames keep their envelope and lose
    /// the `msg` body. When true, bodies stay and secret patterns still run.
    pub developer_acp_bodies: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoggingPolicy {
    pub retention_days: u32,
    pub cap_bytes: u64,
    pub audit_retention_days: u32,
    pub level: &'static str,
    pub developer_acp_bodies: bool,
}

pub fn default_logging_policy() -> LoggingPolicy {
    LoggingPolicy {
        retention_days: 14,
        cap_bytes: 500 * 1024 * 1024,
        audit_retention_days: 90,
        level: "info",
        developer_acp_bodies: false,
    }
}

/// The only network fetch the spec allows. There is no telemetry endpoint.
pub fn allowed_network_fetches() -> &'static [&'static str] {
    &["https://github.com/walladanger/agent-link-companion/releases/latest/download/latest.json"]
}

struct Patterns {
    authorization: Regex,
    cf_access_secret: Regex,
    cf_access_id: Regex,
    query: Regex,
    json_string_field: Regex,
    connect_path: Regex,
    hcode_assign: Regex,
    code_assign: Regex,
    bearer_word: Regex,
    alk: Regex,
    anthropic: Regex,
    openai: Regex,
    google: Regex,
    github_pat: Regex,
    github: Regex,
    slack: Regex,
    aws_access_key: Regex,
    pem: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| {
        Patterns {
        authorization: Regex::new(
            r"(?i)(authorization\s*[:=]\s*)(?:bearer\s+)?([^\s,;]+)"
        )
        .expect("authorization regex"),
        cf_access_secret: Regex::new(
            r"(?i)(cf-access-client-secret\s*[:=]\s*)([^\s,;]+)"
        )
        .expect("cf secret regex"),
        cf_access_id: Regex::new(
            r"(?i)(cf-access-client-id\s*[:=]\s*)([^\s,;]+)"
        )
        .expect("cf id regex"),
        query: Regex::new(
            r"(?i)([?&#](?:hcode|code|token|api_key|apikey|access_token|client_secret)=)([^&#\s]+)"
        )
        .expect("query regex"),
        json_string_field: Regex::new(
            r#"(?i)("(?:token|hcode|code|api_key|apikey|apiKey|secret|password|pepper|authorization|client_secret|access_token|cf_access_client_secret)"\s*:\s*")([^"]*)(")"#
        )
        .expect("json field regex"),
        connect_path: Regex::new(r"(/auth/connect/)([A-Za-z0-9_\-]+)")
            .expect("connect path regex"),
        hcode_assign: Regex::new(r"(?i)(\bhcode\s*[=:]\s*)(\S+)")
            .expect("hcode regex"),
        code_assign: Regex::new(r"(?i)(\bcode\s*[=:]\s*)([A-Za-z0-9_\-]{20,})")
            .expect("code regex"),
        bearer_word: Regex::new(r"(?i)(\bbearer\s+)([A-Za-z0-9_\-\.=]{8,})")
            .expect("bearer regex"),
        alk: Regex::new(r"alk_[A-Za-z0-9_\-]{6,}").expect("alk regex"),
        anthropic: Regex::new(r"sk-ant-[A-Za-z0-9_\-]{10,}").expect("anthropic regex"),
        openai: Regex::new(r"sk-(?:proj-)?[A-Za-z0-9_\-]{16,}").expect("openai regex"),
        google: Regex::new(r"AIza[0-9A-Za-z_\-]{20,}").expect("google regex"),
        github_pat: Regex::new(r"github_pat_[A-Za-z0-9_]{16,}").expect("github pat regex"),
        github: Regex::new(r"ghp_[A-Za-z0-9]{16,}").expect("github regex"),
        slack: Regex::new(r"xox[baprs]-[A-Za-z0-9\-]{10,}").expect("slack regex"),
        aws_access_key: Regex::new(r"\bAKIA[0-9A-Z]{16}\b").expect("aws regex"),
        pem: Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----")
            .expect("pem regex"),
    }
    });
    &PATTERNS
}

/// True when `text` contains a high-confidence secret shape.
///
/// Used to refuse writing `config.toml`. Pairing-code shaped strings are not
/// included here: they are only 27 url-safe characters and collide with
/// ordinary ids. Those are redacted by field name and query parameter instead.
pub fn contains_high_confidence_secret(text: &str) -> bool {
    let p = patterns();
    p.alk.is_match(text)
        || p.anthropic.is_match(text)
        || p.openai.is_match(text)
        || p.google.is_match(text)
        || p.github_pat.is_match(text)
        || p.github.is_match(text)
        || p.slack.is_match(text)
        || p.aws_access_key.is_match(text)
        || p.pem.is_match(text)
}

/// Redact `text` with the default policy (ACP bodies off).
pub fn redact_text(text: &str) -> String {
    redact_text_with(text, RedactionPolicy::default())
}

pub fn redact_text_with(text: &str, policy: RedactionPolicy) -> String {
    // JSONL sinks are one event per line. ACP stripping is per line so a later
    // object does not hide an earlier frame. PEM blocks stay intact for the
    // pattern pass because that pass sees the whole buffer.
    let stripped = if policy.developer_acp_bodies || !text.contains('\n') {
        strip_acp_bodies(text, policy.developer_acp_bodies)
    } else {
        std::borrow::Cow::Owned(strip_acp_lines(text))
    };
    apply_patterns(&stripped).into_owned()
}

fn strip_acp_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body.strip_suffix('\r').unwrap_or(body), "\n"),
            None => (line, ""),
        };
        let stripped = strip_acp_bodies(body, false);
        out.push_str(&stripped);
        out.push_str(newline);
    }
    out
}

fn apply_patterns(text: &str) -> Cow<'_, str> {
    let p = patterns();
    let text = replace_group(Cow::Borrowed(text), &p.authorization);
    let text = replace_group(text, &p.cf_access_secret);
    let text = replace_group(text, &p.cf_access_id);
    let text = replace_group(text, &p.query);
    let text = replace_json_field(text, &p.json_string_field);
    let text = replace_group(text, &p.connect_path);
    let text = replace_group(text, &p.hcode_assign);
    let text = replace_group(text, &p.code_assign);
    let text = replace_group(text, &p.bearer_word);
    let text = replace_whole(text, &p.pem);
    let text = replace_whole(text, &p.anthropic);
    let text = replace_whole(text, &p.openai);
    let text = replace_whole(text, &p.google);
    let text = replace_whole(text, &p.github_pat);
    let text = replace_whole(text, &p.github);
    let text = replace_whole(text, &p.slack);
    let text = replace_whole(text, &p.aws_access_key);
    replace_whole(text, &p.alk)
}

fn replace_group<'a>(text: Cow<'a, str>, re: &Regex) -> Cow<'a, str> {
    if !re.is_match(&text) {
        return text;
    }
    Cow::Owned(
        re.replace_all(&text, format!("${{1}}{REDACTED}"))
            .into_owned(),
    )
}

fn replace_json_field<'a>(text: Cow<'a, str>, re: &Regex) -> Cow<'a, str> {
    if !re.is_match(&text) {
        return text;
    }
    Cow::Owned(
        re.replace_all(&text, format!("${{1}}{REDACTED}${{3}}"))
            .into_owned(),
    )
}

fn replace_whole<'a>(text: Cow<'a, str>, re: &Regex) -> Cow<'a, str> {
    if !re.is_match(&text) {
        return text;
    }
    Cow::Owned(re.replace_all(&text, REDACTED).into_owned())
}

fn strip_acp_bodies(text: &str, developer: bool) -> Cow<'_, str> {
    if developer {
        return Cow::Borrowed(text);
    }
    let Some(start) = text.find('{') else {
        return Cow::Borrowed(text);
    };
    let (prefix, json_and_rest) = text.split_at(start);
    let Ok(mut value) = serde_json::from_str::<Value>(json_and_rest) else {
        return Cow::Borrowed(text);
    };
    if !redact_acp_value(&mut value) {
        return Cow::Borrowed(text);
    }
    let Ok(rendered) = serde_json::to_string(&value) else {
        return Cow::Borrowed(text);
    };
    if prefix.is_empty() {
        Cow::Owned(rendered)
    } else {
        Cow::Owned(format!("{prefix}{rendered}"))
    }
}

fn redact_acp_value(value: &mut Value) -> bool {
    let mut changed = false;
    match value {
        Value::Object(map) => {
            let is_acp = map
                .get("t")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t == "acp");
            if is_acp && map.contains_key("msg") {
                map.insert("msg".to_string(), Value::String(REDACTED.to_string()));
                changed = true;
            }
            for child in map.values_mut() {
                changed |= redact_acp_value(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                changed |= redact_acp_value(child);
            }
        }
        _ => {}
    }
    changed
}

/// Line-buffering writer. Each complete line is redacted before it reaches `W`.
///
/// JSONL sinks should write one event per line. A secret split across two
/// `write` calls without a newline is held until the line finishes or `flush`.
pub struct RedactingWriter<W> {
    inner: W,
    buf: Vec<u8>,
    policy: RedactionPolicy,
}

impl<W> RedactingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self::with_policy(inner, RedactionPolicy::default())
    }

    pub fn with_policy(inner: W, policy: RedactionPolicy) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            policy,
        }
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    pub fn get_ref(&self) -> &W {
        &self.inner
    }
}

impl<W: Write> RedactingWriter<W> {
    fn drain_lines(&mut self, flush_tail: bool) -> io::Result<()> {
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            if line.last() == Some(&b'\n') {
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
            }
            let text = String::from_utf8_lossy(&line);
            let redacted = redact_text_with(&text, self.policy);
            self.inner.write_all(redacted.as_bytes())?;
            self.inner.write_all(b"\n")?;
        }
        if flush_tail && !self.buf.is_empty() {
            let text = String::from_utf8_lossy(&self.buf);
            let redacted = redact_text_with(&text, self.policy);
            self.buf.clear();
            self.inner.write_all(redacted.as_bytes())?;
        }
        Ok(())
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        self.drain_lines(false)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.drain_lines(true)?;
        self.inner.flush()
    }
}

/// Build one audit JSONL line and run it through the redaction layer.
///
/// Audit events are pair, revoke, permission decisions, auth failures, and
/// config changes. Callers pass ids, never raw tokens. If a token is passed by
/// mistake, the line still loses it.
pub fn audit_jsonl(kind: &str, fields: &[(&str, &str)]) -> String {
    let mut object = serde_json::Map::new();
    object.insert("kind".to_string(), Value::String(kind.to_string()));
    for (key, value) in fields {
        object.insert((*key).to_string(), Value::String((*value).to_string()));
    }
    let raw = Value::Object(object).to_string();
    redact_text(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn acceptance_token_is_redacted() {
        let line = "session started with token alk_test_SECRET123 in the message";
        let out = redact_text(line);
        assert!(!out.contains("SECRET123"));
        assert!(!out.contains("alk_test_SECRET123"));
        assert!(out.contains(REDACTED));
    }

    #[test]
    fn corpus_patterns_leave_no_secret() {
        let secrets = [
            "alk_test_SECRET123",
            "alk_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcd",
            "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCD",
            "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCD",
            "AIzaSyA1234567890abcdefghijklmnopqrstuv",
            "ghp_1234567890abcdefghijklmnopqrstuvwxyz",
            "github_pat_11AAAAAAA0123456789abcdefghijklmnop",
            "xoxb-123456789012-123456789012-abcdefghijklmnopqrstuvwx",
            "AKIAIOSFODNN7EXAMPLE",
            "AbCdEfGhIjKlMnOpQrStUvWxY12",
            "cfsecret_supersecretvalue123456",
        ];
        let lines = [
            "bearer token alk_test_SECRET123",
            "Authorization: Bearer alk_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcd",
            "authorization=Bearer sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCD",
            "using sk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCD for the call",
            "google key AIzaSyA1234567890abcdefghijklmnopqrstuv",
            "gh token ghp_1234567890abcdefghijklmnopqrstuvwxyz",
            "fine grained github_pat_11AAAAAAA0123456789abcdefghijklmnop",
            "slack xoxb-123456789012-123456789012-abcdefghijklmnopqrstuvwx",
            "aws AKIAIOSFODNN7EXAMPLE",
            "redeem hcode=AbCdEfGhIjKlMnOpQrStUvWxY12 now",
            "opencodemobile://connect?v=1&type=opencode&code=AbCdEfGhIjKlMnOpQrStUvWxY12&hcode=AbCdEfGhIjKlMnOpQrStUvWxY12",
            "https://opencode.example.com/auth/connect/AbCdEfGhIjKlMnOpQrStUvWxY12",
            "CF-Access-Client-Secret: cfsecret_supersecretvalue123456",
            "CF-Access-Client-Id: cfid_identifiervalue1234567890",
            r#"{"token":"alk_test_SECRET123","api_key":"sk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCD","hcode":"AbCdEfGhIjKlMnOpQrStUvWxY12"}"#,
            "-----BEGIN PRIVATE KEY-----\nMIIEsecret\n-----END PRIVATE KEY-----",
        ];
        for line in &lines {
            let out = redact_text(line);
            for secret in secrets {
                assert!(!out.contains(secret), "a known secret survived redaction");
            }
            assert!(
                !out.contains("cfid_identifiervalue1234567890"),
                "an access client id survived redaction"
            );
            assert!(!out.contains("MIIEsecret"), "a pem body survived redaction");
        }
    }

    #[test]
    fn ordinary_log_line_is_unchanged() {
        let line = "hub listening on 127.0.0.1:18765 protocol=1";
        assert_eq!(redact_text(line), line);
    }

    #[test]
    fn exit_code_number_is_not_a_secret() {
        let line = "runtime exited code=0";
        assert_eq!(redact_text(line), line);
    }

    #[test]
    fn redaction_is_idempotent() {
        let line = "Authorization: Bearer alk_test_SECRET123";
        let once = redact_text(line);
        let twice = redact_text(&once);
        assert_eq!(once, twice);
        assert!(!twice.contains("SECRET123"));
    }

    #[test]
    fn acp_body_dropped_unless_developer_logging() {
        let frame = r#"{"t":"acp","seq":1042,"msg":{"method":"session/prompt","token":"alk_test_SECRET123"}}"#;
        let off = redact_text(frame);
        assert!(off.contains(r#""msg":"[redacted]""#) || off.contains(r#""msg": "[redacted]""#));
        assert!(!off.contains("SECRET123"));
        assert!(!off.contains("session/prompt"));
        let on = redact_text_with(
            frame,
            RedactionPolicy {
                developer_acp_bodies: true,
            },
        );
        assert!(on.contains("session/prompt"));
        assert!(!on.contains("SECRET123"));
        assert!(on.contains(REDACTED));
    }

    #[test]
    fn writer_redacts_across_partial_writes() {
        let mut sink = Vec::new();
        let mut writer = RedactingWriter::new(&mut sink);
        write!(writer, "hello alk_test_").unwrap();
        write!(writer, "SECRET123\nnext").unwrap();
        writer.flush().unwrap();
        let text = String::from_utf8(sink).unwrap();
        assert!(!text.contains("SECRET123"));
        assert!(text.contains(REDACTED));
        assert!(text.contains("next"));
    }

    #[test]
    fn audit_line_cannot_carry_a_token() {
        let line = audit_jsonl(
            "pair",
            &[("device_id", "dev_1"), ("note", "token alk_test_SECRET123")],
        );
        assert!(line.contains("dev_1"));
        assert!(!line.contains("SECRET123"));
        assert!(line.contains(REDACTED));
    }

    #[test]
    fn logging_defaults_match_the_spec() {
        let policy = default_logging_policy();
        assert_eq!(policy.retention_days, 14);
        assert_eq!(policy.cap_bytes, 500 * 1024 * 1024);
        assert_eq!(policy.audit_retention_days, 90);
        assert_eq!(policy.level, "info");
        assert!(!policy.developer_acp_bodies);
        let fetches = allowed_network_fetches();
        assert_eq!(fetches.len(), 1);
        assert!(fetches[0].ends_with("latest.json"));
    }
}
