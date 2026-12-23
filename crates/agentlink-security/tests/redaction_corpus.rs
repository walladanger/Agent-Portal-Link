//! File corpus for the spec's redaction acceptance check.
//! Feeds known secrets and asserts none of them survive.

use agentlink_security::redact_text;

#[test]
fn corpus_file_has_zero_secret_hits() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let sample = std::fs::read_to_string(root.join("sample.log")).expect("sample.log");
    let secrets = std::fs::read_to_string(root.join("secrets.txt")).expect("secrets.txt");
    let redacted = redact_text(&sample);
    for secret in secrets
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        assert!(
            !redacted.contains(secret),
            "a corpus secret survived redaction"
        );
    }
    assert!(redacted.contains("127.0.0.1:18765"));
    assert!(redacted.contains("code=0"));
    assert!(redacted.contains("[redacted]"));
    assert!(!redacted.contains("session/prompt"));
}
