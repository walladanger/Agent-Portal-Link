# Security

Agent Link Companion keeps the hub on the loopback interface, talks to the tray over a per-user named pipe, and does not send telemetry.

## Reporting

Please use the GitHub private vulnerability reporting flow for this repository. Do not open a public issue for an unfixed security bug.

## Expectations

- `config.toml` holds no secrets. Tokens and API keys belong in Windows Credential Manager.
- Logs pass through a redaction layer before they are written. Do not log pairing links, `hcode` values, device tokens, or `Authorization` headers.
- The admin pipe is `\\.\pipe\agentlink-hub-<user SID>`. SID means the Windows security identifier of the current user. Its ACL (access control list) grants that user only.
- Unauthenticated HTTP is `GET /v1/health` only. GET is the read-only request method. That response is `ok`, `hubVersion`, and `protocol`.

## Scope

This file covers the companion hub and tray. It does not cover the Agent Link phone app.
