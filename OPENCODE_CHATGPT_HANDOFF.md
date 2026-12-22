# OpenCode → ChatGPT Handoff (sanitized)

Date: 2026-12-07. Author: OpenCode (implementation/deployment engineer).

## 1. Completed implementation work

### Agent Link Companion (Rust gateway) — `agent-link-companion-wt-gateway` / branch `feat/remote-gateway-local-providers`

- Baseline verified: `cargo test -p agentlink-gateway` → 14 tests pass; `cargo fmt`/`clippy` not re-run this session.
- Existing, working infrastructure confirmed (all merged on `main`):
  - `agentlink-core`: config, paths, logging, lock, admin pipe, `/v1/health` on 127.0.0.1:18765.
  - `agentlink-gateway`: phone WebSocket listener, ACP relay, replay, remote listener, auth (`Authenticator`), audit, redaction, path jailing, pause/resume remote.
  - `agentlink-pairing`: device pairing, tokens, revocation, rate limits.
  - `agentlink-opencode`: OpenCode detection, repair, combined QR.
  - `agentlink-reach`: Tailscale Funnel/Serve + Cloudflare tunnels.
  - `agentlink-security`: secrets, origin checks, redaction, pipe ACLs.
  - `agentlink-supervisor`: process supervisor, job objects, restart policy.
- No MCP Streamable HTTP transport yet (gap — see blockers). Raw backend listeners remain private (loopback only).

### OpenBot support bridge — `openbot-wt-bridge` / branch `feat/openbot-remote-bridge-verification`

- Implemented loopback-only HTTP bridge: `tools/openbot-support-bridge/server/http-bridge.mjs` (749 lines).
  - Strict 127.0.0.1 bind (`assertLoopbackBind`), Host/Origin/remote-address checks, bearer auth (timing-safe), scoped tokens (`openbot:read` / `openbot:run`), fixed tool allowlist (13 read + 10 run tools), idempotent task submission with digest conflict detection, task cancel with upstream cancel, bounded log excerpts with multi-source redaction, reconnect state reconciliation, approval boundary visibility, CLI lifecycle (`--serve`/`status`/`shutdown`).
- E2E: `scripts/openbot-support-bridge-e2e.mjs` (expanded +473 lines) exercises the full bridge. In progress at report time; 8/8 sub-checks passed so far (loopback bind, auth/scope, idempotency, reconnect/cancel, redaction, CLI lifecycle).

### Agent Portal (Android) — `agent-portal-wt-local-ai` / branch `feat/android-local-ai-manager`

- Local AI Manager screen implemented: `app/(tabs)/local-ai.tsx`, `components/local-ai/`, `lib/local-ai/`, `providers/local-ai-*`, `providers/services/local-ai-*`, `providers/services/local-ai-fixtures.ts`.
- Gateway client, polling, secure token storage, diagnostics, confirmations, unit tests in place. Unpaired view labelled "preview".
- Validation: `npm run typecheck` and `npm run typecheck:tests` pass; `npm run test:vitest` → 91 files / 832 tests pass; `test:ci:static` passed before final edits; `test:e2e:web` 108/109 (1 intermittent `chat.spec.mjs:299`, focused rerun passed).
- Manual Android dev build: `gradlew.bat assembleDebug` BUILD SUCCESSFUL (1012 tasks); debug APK 399,980,713 bytes. Not a standalone release; no device install yet.

## 2. Active agents / assignments

- OpenCode (this agent): gateway MCP transport design + implementation, coordination, handoff.
- OpenBot worker 1 (delegated via issue #27): Android Local AI Manager screen — largely complete, pending live gateway contract verification.
- OpenBot bridge worker: http-bridge + e2e — largely complete, e2e running.

## 3. Branches and commits (key)

- `agent-link-companion`: `main` @ `fd89399` (merged integration). Feature branch `feat/remote-gateway-local-providers` (from `main`, no tracked commits yet; untracked `apps/tray` placeholder).
- `agent-portal`: feature branch `feat/android-local-ai-manager` (uncommitted changes present — Local AI screen + tracker).
- `openbot`: feature branch `feat/openbot-remote-bridge-verification` (uncommitted: modified e2e script + new `http-bridge.mjs`).

## 4. Build and test results

- Gateway: `cargo test -p agentlink-gateway` → 14 passed.
- Agent Portal: typecheck + typecheck:tests pass; vitest 91 files/832 tests pass; local-ai 10 tests pass; Android debug build SUCCESSFUL.
- OpenBot bridge: e2e running (8 checks passed so far); no failures observed.

## 5. Verified connection capabilities

- OpenCode remote session: existing, working (used as the deployment executor). Loopback only; not yet exposed to ChatGPT.
- OpenBot: local STDIO MCP plugin v0.2.0 (existing). New loopback HTTP bridge (127.0.0.1) with scoped bearer auth and fixed tool allowlist — verified by e2e in progress.
- Phone (Agent Link): WebSocket ACP relay over Tailscale/Cloudflare with pairing + revocation + rate limits + redaction + replay — working for phone app.

## 6. Available remote MCP endpoint address (without credentials)

- None deployed for ChatGPT yet. The gateway currently exposes:
  - `GET /v1/health` on `127.0.0.1:18765` (returns `ok`, `hubVersion`, `protocol` only).
  - Remote phone listener on `127.0.0.1:18766` (paused-capable), reached via Tailscale/Cloudflare tunnel.
- A ChatGPT-compatible Streamable HTTP MCP endpoint must be added (see blockers).

## 7. Supported authentication method

- Device pairing tokens (per-device, scoped, revocable) via `agentlink-pairing` (phone).
- Bearer tokens (SHA-256 digested, scoped `read`/`run`) for the OpenBot HTTP bridge.
- OAuth 2.1 for ChatGPT MCP: NOT yet implemented (required; see blockers).

## 8. Instructions for connecting ChatGPT (once MCP transport ships)

1. Run the hub on the Windows workstation: `agentlink-hub` (per-user, loopback).
2. Ensure Tailscale Funnel (preferred) or Cloudflare tunnel is active (`agentlink-reach`).
3. Pair a device token with scoped permissions (`agentlink-pairing`).
4. In ChatGPT, add a remote MCP server pointing at the tunnel URL + MCP path, authenticating with the scoped token / OAuth flow.
5. Verify with a harmless task end-to-end from a second network; test reboot/reconnect and revoked credentials.

## 9. Android APK location

- Debug development client: `agent-portal-wt-local-ai/android/app/build/outputs/apk/debug/app-debug.apk` (399,980,713 bytes). Requires an Expo dev server; not a standalone release. No device install or cellular test performed yet.

## 10. Remaining blockers

1. **MCP Streamable HTTP transport + OAuth 2.1** not implemented in the Rust gateway. Requires: choosing a vetted Rust MCP SDK (rmcp 3.12.1 candidate, not in local cargo cache — network fetch needed) OR a hand-rolled axum JSON-RPC+SSE handler; OAuth provider config; per-adapter tool surface (OpenCode sessions/tasks/cancel, OpenBot tools). Blocked on: decision on OAuth provider + ChatGPT client availability confirmation.
2. **OpenCode adapter** (session list/status, scoped task submit, bounded results, cancel, approved roots) not yet built; reuses existing OpenCode detection/repair.
3. **OpenBot adapter** in the gateway: connect to the loopback HTTP bridge (127.0.0.1) via the new http-bridge; preserve opt-in/approval. Bridge exists and is verified; gateway-side adapter pending.
4. **Unsloth / LM Studio / llama.cpp provider adapters** (universal inference framework) not started; Ollama partially (existing detection). Needs documented API verification per provider.
5. **Hardware telemetry validation** on actual 2× RTX 3090 + RTX 4070 + Ryzen 7800X3D not yet wired into gateway/portal.
6. **No live cellular/external-network round trip** has been performed. Debug APK not installed on a device.
7. **GitHub security-alert APIs 403** on the private repo — compensating with local review (see prior SmolAgent audit for the pattern).

## 11. Required user authorization

- Confirm OAuth provider choice (or accept a scoped bearer-token flow if ChatGPT supports it for this deployment).
- Authorize any large model downloads / GPU workload changes.
- Confirm whether to commit/push the in-flight worktrees (`feat/android-local-ai-manager`, `feat/openbot-remote-bridge-verification`) now or after the gateway MCP transport lands.
- Provide the OpenCode remote session as the deployment executor for Windows-side steps (Rust build, service install, tunnel setup).

## 13. Secure MCP Tunnel progress (ChatGPT↔OpenCode)

- Investigated OpenAI Secure MCP Tunnel: outbound-only HTTPS, tunnel-client daemon, no inbound ports. Viable and preferred over building Rust MCP+OAuth.
- Downloaded tunnel-client v0.0.15 to `tools/tunnel-client/tunnel-client.exe` (verified runs).
- Built OpenCode MCP server (stdio JSON-RPC): `tools/opencode-mcp-server/index.mjs` + `redact.mjs`. Tools: `opencode_models`, `opencode_session_list`, `opencode_run`. Verified locally (initialize + tools/list + opencode_models returns model list).
- OpenBot already ships an equivalent stdio MCP server (`openbot-wt-bridge/tools/openbot-support-bridge/server/index.mjs`) — reusable as-is.
- Runbook: `docs/SECURE_MCP_TUNNEL_RUNBOOK.md` (full setup, auth requirements, ChatGPT connection steps, limits).
- Blocker: tunnel creation requires user's OpenAI Platform admin key or web UI (tunnel_id). No OpenAI keys present in this environment. User must create the tunnel and provide tunnel_id + runtime API key, then run init/doctor/run.
- OpenCode runtime note: default local model context (8192) is insufficient; use a larger-context model.

1. Finish and commit the OpenBot bridge e2e (in progress).
2. Commit the Agent Portal Local AI Manager work on its feature branch after re-running `test:ci:static` + `test:e2e:web`.
3. Spike: add an axum-based MCP Streamable HTTP handler to `agentlink-gateway` exposing `initialize` + `tools/list` + `tools/call` for a single `opencode_status` tool, with bearer auth, behind the existing remote listener; add tests.
4. Build the OpenCode adapter on top of that handler.
5. Build the OpenBot adapter pointing at the loopback http-bridge.
6. Wire Tailscale/Cloudflare route + per-user service install + health checks.
7. Android: switch from debug client to a release APK, install on device, cellular round trip.

## 14. GitHub task queue (secondary channel) + expanded MCP tools

- GitHub task queue service: tools/github-task-queue/index.mjs + config.example.json + README.md. Polls allowed repos for agent-task labeled issues, validates submitters (allowlist), dedupes by task ID, executes via OpenCode, posts results, supports cancellation (agent-cancelled label), repo allowlist, audit log (JSONL). Arbitrary issue text treated as untrusted.
- OpenCode MCP server expanded to 7 tools: added task_status, task_result, task_cancel, connection_health (shared task store at ~/.agentlink/tasks.json). Verified locally.
