# Agent Link Companion

Free, open-source Windows companion for the Agent Link phone app. A per-user Rust hub (`agentlink-hub`) listens on loopback, and a tray app (added separately) talks to it over a named pipe.

The workspace contains the foundation (protocol, config, logging, admin pipe) plus the work packages that plug into it: agents and the process supervisor, the runtime gateway, pairing and OpenCode, Zcode and the PTY fallback, dependency/reachability management, and the security and packaging layer. Components attach through the wiring points in `crates/agentlink-hub`.

## License

[MIT](LICENSE). Dependencies must stay MIT or Apache-2.0 compatible. The hub does not send telemetry.

## Workspace

```text
crates/agentlink-protocol   Hub protocol and Tray IPC types
crates/agentlink-core       Config, paths, logging, lock, admin pipe, /v1/health
crates/agentlink-hub        Hub binary and wiring points
crates/agentlink-agents     Agent manifests, detection, registry import (WP-02)
crates/agentlink-supervisor Process supervisor, job objects, restart policy (WP-03)
crates/agentlink-gateway    Phone WebSocket, ACP relay, replay, remote listener (WP-04)
crates/agentlink-pairing    Device pairing, tokens, revocation, rate limits (WP-05)
crates/agentlink-opencode   OpenCode detection, repair, combined QR (WP-06)
crates/agentlink-pty        Zcode bridge and ConPTY fallback (WP-07)
crates/agentlink-deps       Dependency detection and one-prompt install (WP-18)
crates/agentlink-reach      Tailscale Funnel/Serve and Cloudflare tunnels (WP-08/09)
crates/agentlink-security   Secrets, origin checks, redaction, pipe ACLs (WP-13)
adapters/                   Shipped agent and PTY manifests
packaging/, installer/      NSIS installer, updater, winget, supply chain (WP-14)
apps/tray                   Tray app (separate package; optional until it lands)
```

The workspace `members` list is `crates/*`. New Rust components belong in their own crate under `crates/` and are picked up by the glob. `apps/tray` is owned by the Tray package and returns to the members list with its manifest; until then run `packaging/ensure-workspace.ps1` (or `.sh`) to verify the manifest loads from a clean checkout.

## Build

```bash
packaging/ensure-workspace.ps1   # verifies the manifest loads
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

`cargo check --target x86_64-pc-windows-gnu` typechecks the Windows-only pipe, job-object, and Credential Manager code. CI runs fmt, clippy, and tests on `ubuntu-latest` and `windows-latest`. The node job runs only when `apps/tray/package.json` exists. The `Windows installer` workflow (`.github/workflows/windows-installer.yml`) builds the unsigned per-user NSIS installer and a portable `agentlink-hub.exe`. It runs when started by hand from the Actions tab or when a `vX.Y.Z` tag is pushed, and uploads both files as one workflow artifact.

The hub binary:

```bash
cargo run -p agentlink-hub -- --version
cargo run -p agentlink-hub
```

A second copy exits with `already running` and status 3.

## Config and files

| Item | Location |
| --- | --- |
| Config | `%APPDATA%\AgentLink\config.toml` (no secrets) |
| Agent manifests | `%APPDATA%\AgentLink\agents\` |
| State | `%LOCALAPPDATA%\AgentLink\hub.db` |
| Logs | `D:\DEBUGGING LOGS\Agent Link\` when `D:\DEBUGGING LOGS` exists, otherwise `%LOCALAPPDATA%\AgentLink\logs` |
| Backups | `D:\DEBUGGING LOGS\_Backups and Restore Points\Config Backups\Agent Link\<yyyy-MM-dd_HHmmss>\`, otherwise `%LOCALAPPDATA%\AgentLink\backups` |
| Admin pipe | `\\.\pipe\agentlink-hub-<Windows user SID>` |

On non-Windows builds the same layout is rooted at the config and data directories, and the admin API is a user-only Unix socket with the same JSON-RPC framing. `AGENTLINK_APPDATA`, `AGENTLINK_LOCALAPPDATA`, and `AGENTLINK_DEBUG_LOGS_ROOT` override those roots.

The hub writes a backup of `config.toml`, with `manifest.json` (source path, sha256, reason), before it changes the file. Popup layout defaults to **B**. A brand-new config selects Tailscale Funnel as the reachability path. `GET /v1/health` on `127.0.0.1:18765` returns `ok`, `hubVersion`, and `protocol` only.

Log files are `hub-YYYY-MM-DD.jsonl` plus `audit.jsonl`. A redaction layer runs before either file is written.
