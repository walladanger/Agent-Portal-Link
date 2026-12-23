/// Redact secrets before they reach a log file. The UI still receives the real sign-in URL.
pub fn redact(input: &str) -> String {
    let mut out = input.to_string();
    out = redact_pem(&out);
    out = redact_prefixed(&out, "--token");
    out = redact_prefixed(&out, "--token=");
    out = redact_bearer(&out);
    out = redact_assignment(&out, "hcode");
    out = redact_assignment(&out, "TunnelSecret");
    out = redact_prefix_token(&out, "sk-");
    out = redact_prefix_token(&out, "ghp_");
    out = redact_url_host(&out, "login.tailscale.com");
    out = redact_jwt(&out);
    out
}

fn redact_bearer(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut lower_rest = lower.as_str();
    while let Some(idx) = lower_rest.find("bearer ") {
        out.push_str(&rest[..idx]);
        out.push_str("Bearer [redacted]");
        let after = idx + "bearer ".len();
        let skip = rest[after..]
            .find(char::is_whitespace)
            .unwrap_or(rest.len() - after);
        rest = &rest[after + skip..];
        lower_rest = &lower_rest[after + skip..];
    }
    out.push_str(rest);
    out
}

fn redact_prefixed(input: &str, flag: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    let glued = flag.ends_with('=');
    while let Some(idx) = rest.find(flag) {
        out.push_str(&rest[..idx]);
        out.push_str(if glued {
            "--token=[redacted]"
        } else {
            "--token [redacted]"
        });
        let after = idx + flag.len();
        if glued {
            let skip = rest[after..]
                .find(char::is_whitespace)
                .unwrap_or(rest.len() - after);
            rest = &rest[after + skip..];
        } else {
            let trimmed = rest[after..].trim_start();
            let lead = rest[after..].len() - trimmed.len();
            let skip = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
            rest = &rest[after + lead + skip..];
        }
    }
    out.push_str(rest);
    out
}

fn redact_assignment(input: &str, key: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    let lower_key = key.to_ascii_lowercase();
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(idx) = lower.find(&lower_key) else {
            break;
        };
        let after_key = idx + key.len();
        let sep = rest[after_key..].chars().next();
        if !matches!(sep, Some('=' | ':' | ' ')) {
            out.push_str(&rest[..after_key]);
            rest = &rest[after_key..];
            continue;
        }
        out.push_str(&rest[..after_key]);
        out.push_str("=[redacted]");
        let mut skip = 1;
        let bytes = rest.as_bytes();
        let bytes = &bytes[after_key..];
        if !bytes.is_empty() && (bytes[0] == b'=' || bytes[0] == b':') {
            skip = 1;
        } else {
            while skip < bytes.len() && bytes[skip].is_ascii_whitespace() {
                skip += 1;
            }
        }
        while skip < bytes.len() && !bytes[skip].is_ascii_whitespace() {
            skip += 1;
        }
        rest = &rest[after_key + skip..];
    }
    out.push_str(rest);
    out
}

fn redact_prefix_token(input: &str, prefix: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    while let Some(idx) = rest.find(prefix) {
        out.push_str(&rest[..idx]);
        out.push_str("[redacted]");
        let after = idx + prefix.len();
        let skip = rest[after..]
            .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
            .unwrap_or(rest.len() - after);
        rest = &rest[after + skip..];
    }
    out.push_str(rest);
    out
}

fn redact_url_host(input: &str, host: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    let needle = format!("https://{host}");
    while let Some(idx) = rest.find(&needle) {
        out.push_str(&rest[..idx]);
        out.push_str(&needle);
        out.push_str("/[redacted]");
        let after = idx + needle.len();
        let skip = rest[after..]
            .find(char::is_whitespace)
            .unwrap_or(rest.len() - after);
        rest = &rest[after + skip..];
    }
    out.push_str(rest);
    out
}

fn redact_jwt(input: &str) -> String {
    let mut out = String::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"eyJ") {
            let start = i;
            let mut end = i;
            while end < bytes.len() && is_jwt_char(bytes[end]) {
                end += 1;
            }
            let token = &input[start..end];
            if token.matches('.').count() >= 2 && token.len() > 20 {
                out.push_str("[redacted]");
                i = end;
                continue;
            }
        }
        out.push(input[i..].chars().next().unwrap_or(' '));
        i += input[i..]
            .chars()
            .next()
            .map(|ch| ch.len_utf8())
            .unwrap_or(1);
    }
    out
}

fn is_jwt_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte == b'.'
}

fn redact_pem(input: &str) -> String {
    const BEGIN: &str = "-----BEGIN ";
    const END: &str = "-----END ";
    let mut out = String::new();
    let mut rest = input;
    while let Some(idx) = rest.find(BEGIN) {
        out.push_str(&rest[..idx]);
        out.push_str("[redacted-pem]");
        if let Some(end_rel) = rest[idx..].find(END) {
            if let Some(line_end) = rest[idx + end_rel..].find('\n') {
                rest = &rest[idx + end_rel + line_end + 1..];
                continue;
            }
            rest = "";
            break;
        }
        rest = "";
        break;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn known_secrets_do_not_survive() {
        let secrets = [
            "super-secret-token",
            "hcode_abc123",
            "sk-live-abcdef0123",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload.signature",
        ];
        let line = concat!(
            "Authorization: Bearer super-secret-token --token super-secret-token ",
            "hcode=hcode_abc123 TunnelSecret=tunnel-secret-value sk-live-abcdef0123 ",
            "https://login.tailscale.com/a/secretlogin ",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload.signature"
        );
        let out = redact(line);
        for secret in secrets {
            assert!(!out.contains(secret), "a known secret survived redaction");
        }
        assert!(
            !out.contains("tunnel-secret-value"),
            "a tunnel secret survived redaction"
        );
        assert!(out.contains("[redacted]"), "{out}");
    }
}
