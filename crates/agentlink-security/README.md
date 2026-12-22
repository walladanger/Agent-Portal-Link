# agentlink-security

Security controls for Agent Link Companion. The hub should construct `SecurityHub` and call it. This crate does not bind a socket and it does not edit `crates/agentlink-hub`.

## What the hub calls

| Need | API |
| --- | --- |
| Unauthenticated route check | `SecurityHub::unauthenticated_status` — 200 only for `GET /v1/health` on an allowed origin, 403 for a bad origin, 401 otherwise |
| Pairing redeem | `SecurityHub::redeem` |
| Device token | `TokenVault::issue_device_token`, `verify_device_token` |
| Pepper, agent API keys, Cloudflare Access | `TokenVault` on `WindowsCredentialStore` (Credential Manager / DPAPI) or `MemorySecretStore` in tests |
| Log line | `redact_text` or `RedactingWriter` |
| Config write | `prepare_config_change` (backup hook, then no secrets in the file) |
| Agent cwd and fs paths | `confine_lexical`, then `confine_canonical` when the path exists |
| Tray pipe | `pipe_acl_for_sid` |
| Yellow console | `select_console` |
| Log folder | `resolve_paths` |

`protocol_shim` is a local copy of the hub routes and frame shapes. Replace it with `agentlink-protocol` at integration. The field names follow the spec's Hub protocol section.

The threat checklist is `THREAT_CHECKLIST.md` and `threat_checklist()`.

## Windows

Credential Manager, DPAPI, and the named-pipe security descriptor are behind `cfg(windows)`. Linux tests use the memory store and check the SDDL string. `cargo check --target x86_64-pc-windows-gnu` typechecks the Windows code. It does not execute Credential Manager, DPAPI, or `CreateNamedPipe`.

The workspace manifest lists `crates/*`. Run `../../packaging/ensure-workspace.sh` to verify it loads from a clean checkout.
