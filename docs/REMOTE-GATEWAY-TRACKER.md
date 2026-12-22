# Remote Gateway Tracker (`feat/remote-gateway-local-providers`)

Scope: `walladanger/agent-link-companion#8`. Base: `origin/main` `fd89399`.
Status date: 2026-12-07. Worktree: `D:\GitHub-Triage\agent-link-companion-wt-gateway`.

All work is local on this feature branch. Nothing is pushed, no PR is opened, and no
GitHub comment is posted from this worktree.

## Implemented

| Area | Module | Notes |
| --- | --- | --- |
| Scoped authorization | `crates/agentlink-gateway/src/scope.rs` | `local_ai:read`, `local_ai:manage`, `agents:read`, `agents:run`, `mcp:invoke`; constant-time token compare; revocation |
| Bounded loopback HTTP | `http_client.rs` | Only `http://127.0.0.1:<port>`; timeout; byte cap; chunked decode |
| Provider adapters | `providers.rs` | Ollama, LM Studio, Unsloth, llama.cpp with explicit capability flags; no Ollama parity faking |
| Telemetry | `telemetry.rs` | `nvidia-smi` CSV parser, host RAM/CPU probe, VRAM fit plan |
| Agent adapters | `agents.rs` | OpenCode sessions/tasks/cancel with workspace confinement; OpenBot bridge with opt-in and approval boundary |
| MCP Streamable HTTP | `mcp.rs` | `initialize`, `tools/list`, `tools/call`, SSE or JSON; scope-filtered allowlist |
| v1 HTTP API | `remote.rs` | Auth middleware, per-device rate limit, idempotency, audit, timeouts, bounded output |

## Routes

Read (`local_ai:read` / `agents:read`, bearer token):

- `GET /v1/local-ai/status`
- `GET /v1/local-ai/providers`
- `GET /v1/local-ai/telemetry`
- `GET /v1/local-ai/models/unsloth`
- `GET /v1/agents/opencode/sessions`
- `GET /v1/agents/openbot/status`
- `GET /v1/agents/openbot/tasks/:task_id`

Writes (`local_ai:manage` / `agents:run`, bearer token **and** `Idempotency-Key`):

- `POST /v1/local-ai/providers/:provider/models/load|unload|pull`
- `POST /v1/local-ai/operations/:op_id/cancel`
- `POST /v1/local-ai/agents/:agent_id/model`
- `POST /v1/agents/opencode/tasks`, `POST /v1/agents/opencode/tasks/:task_id/cancel`
- `POST /v1/agents/openbot/tasks`

MCP (`mcp:invoke` plus the tool's own scope): `POST /v1/mcp`.

Load, unload and pull additionally require `"confirm": true`; a missing flag is
`400 confirmation_required`. Model load also runs the VRAM pre-check and returns
`409 vram_oversubscription` with the plan when the model cannot fit.

## Security controls

- `401` for a missing, unknown, malformed or revoked bearer token; `403` with
  `requiredScope` for a live token without the route scope.
- Per-device fixed-window rate limiting, separate read and write budgets, `429`
  with `Retry-After`.
- Idempotency: same key and payload replays the stored response, same key with a
  different payload is `409 idempotency_conflict`, and an in-flight duplicate is
  refused. The key is required on every write.
- Upstream traffic is loopback-only; arbitrary URLs, `localhost`, LAN and HTTPS
  targets are refused before a socket is opened.
- OpenCode workspaces are canonicalized and must live under configured roots;
  `..` traversal and non-existent paths are rejected before any request.
- OpenBot keeps Local-scripts opt-in and local approval: `requires_approval`
  without local confirmation is `403`, and the gateway never answers a prompt.
- Bounded output: provider model lists, tool payloads, prompts, text and log
  bodies are capped and marked `truncated`.
- Every request writes a redacted audit line (device, token id, method, path,
  status, duration, idempotency key); bearer values never reach the audit file.
- `#![forbid(unsafe_code)]` stays in force for the crate.

## Verification (this host, 2026-12-07)

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` | pass |
| `cargo clippy --workspace --all-targets` | pass, 0 warnings |
| `cargo test --workspace` | pass — all suites, including 26 new `tests/remote_gateway.rs` cases |
| Live adapters (read-only GETs) | Ollama `:11434` reachable (models listed); LM Studio `:1234` reachable; OpenCode `:4096/session` returns 200; llama.cpp `:8080` and Unsloth `:8888` not running on this host at check time |

Deterministic tests cover: unauthenticated/invalid/revoked tokens, scope
separation, path traversal denial, duplicate idempotency and task IDs, upstream
timeout, bounded model lists, secret redaction in errors and audit, VRAM
oversubscription (`409`), unavailable providers, cancellation, rate limiting,
and MCP `initialize` / `tools/list` / `tools/call` over JSON and SSE.

## Stage 2 — real startup wiring, Portal contract, live adapters

### Startup wiring (head `f413572`)

`serve_v1` is no longer test-only. `agentlink-hub` starts it in `run()`:

- `crates/agentlink-hub/src/remote.rs` builds the `RemoteState` (providers,
  telemetry, OpenCode, OpenBot, audit, limits), binds `127.0.0.1:<hub.remote_port>`
  (default 18766, override `AGENTLINK_V1_LISTEN`) and serves until the hub's
  shutdown watch fires.
- A listener that is not loopback is refused before binding.
- If the API cannot start (key or bind failure) the hub logs and continues:
  health, the admin pipe and the tray keep running.
- `GET /v1/health` is the only unauthenticated route (ok, service, version), so a
  tunnel probe can tell "listener up" from "runner down".
- `agentlink-hub --help` documents the listener and the key path.

Configuration is environment-driven; the hub config file stays secret-free:

| Variable | Default | Purpose |
| --- | --- | --- |
| `AGENTLINK_V1_LISTEN` | `127.0.0.1:<remote_port>` | Listener; must be loopback |
| `AGENTLINK_V1_KEY_FILE` | `<state dir>/v1-api.key` | Owner key (created owner-only, 64 hex chars) |
| `AGENTLINK_OLLAMA_URL` | `http://127.0.0.1:11434` | Ollama |
| `AGENTLINK_LMSTUDIO_URL` | `http://127.0.0.1:1234` | LM Studio |
| `AGENTLINK_UNSLOTH_URL` | `http://127.0.0.1:8888` | Unsloth Studio |
| `AGENTLINK_LLAMACPP_URL` | `http://127.0.0.1:8787` | llama-server (verified host port) |
| `AGENTLINK_LLAMACPP_KEY_FILE` | — | File holding the llama-server bearer key |
| `AGENTLINK_OPENCODE_URL` | `http://127.0.0.1:4096` | OpenCode |
| `OPENCODE_SERVER_PASSWORD` | — | OpenCode HTTP Basic password (user `opencode`) |
| `AGENTLINK_OPENBOT_BRIDGE_URL` | bridge record, else `http://127.0.0.1:8788` | Support bridge |
| `AGENTLINK_OPENBOT_BRIDGE_TOKEN_FILE` | — | Bridge bearer token |
| `AGENTLINK_OPENBOT_OPT_IN` | `0` | Local-scripts opt-in (`1`/`true`) |
| `AGENTLINK_OPENBOT_AGENT` | — | Default OpenBot agent for Portal task payloads |
| `AGENTLINK_PAIRING_ORIGIN` | — | Public HTTPS tunnel origin for the tray `pair.start` QR code |

The OpenBot bridge is discovered from `%APPDATA%\OpenBotSupportBridge\http-bridge.json`
(`origin`, loopback-only) with `http-bridge.key` as the bearer token, so the hub
does not guess a port and no secret is copied into configuration.

Auth is a `ChainAuthenticator`: the owner key (all five scopes) today, plus any
device store added later. A paired-device token store is **not** wired because
the hub still has no pairing HTTP routes (`WIRING(agentlink-pairing)` is open);
the owner key is the supported credential for this stage.

### Workspace clean-checkout fix

Base `Cargo.toml` listed `apps/tray/src-tauri`, which is not tracked, so a fresh
clone could not even resolve the workspace. `members` is now `["crates/*"]`; the
untracked placeholder is removed. When the tray crate lands it can return with
its manifest.

### OpenCode: authenticated v2 API

The unversioned paths returned the SPA HTML, so the previous "200" was not an API
response. Verified against the live server:

- API base is `/api` (from `/openapi.json`), not `/api/v2`.
- Auth is HTTP Basic with user `opencode` and `OPENCODE_SERVER_PASSWORD`;
  unauthenticated API calls are `401`, unknown paths return HTML.
- `GET /api/session` → `{"data":[...]}` (50 sessions on this host).
- `POST /api/session` creates a session (`location.directory` pins the
  workspace), `POST /api/session/{id}/prompt` takes `{text}`,
  `POST /api/session/{id}/interrupt` cancels.

### llama.cpp

The host runs `llama-server` on `127.0.0.1:8787` with `--api-key-file`; `/health`
is open and `/v1/models` needs the bearer key. The adapter now defaults to 8787
and sends the key when `AGENTLINK_LLAMACPP_KEY_FILE` is set.

### Portal contract alignment

Matched to `agent-portal` `lib/local-ai/{client,parsers}.ts`:

| Area | Change |
| --- | --- |
| Bodies | Accept `modelId`, `confirmed`, `providerId`, `gpuPlacement.gpuIndices[]`, `action`, `workingDirectory`, `prompt`; older `model`/`confirm`/`workspace` still work |
| Provider paths | `lm_studio` and `llama_cpp` accepted next to `lmstudio`/`llamacpp` |
| Providers | `availability`, `label`, Portal capability names (`pauseDownload`, `cancelOperation`, …), models with `status`, `sizeBytes`, `contextLength` |
| Telemetry | Root-level document with `gpus[].vramUsedMb/vramTotalMb/temperatureC/utilizationPercent` and `aggregateVram{Used,Total}Mb` |
| Sessions | `{sessions:[…]}` normalized from `/api/session` `{data:[…]}` |
| OpenBot | Flattened `{connected, mode, activeTasks, detail, approvalBypassAllowed:false}` |
| Writes | Every 202/200 response carries `receiptId`, `action`, `status`, `timestamp`, `operationId` |
| Assign | `POST /v1/local-ai/agents/:id/model` now requires `confirmed:true` (Portal already sends it) |
| Cancel | `action` accepted; `pause` returns `501` because no adapter can pause a download |
| Unsloth | `artifacts[]` built only from HF-style model ids (`owner/repo/file.gguf`); otherwise empty, never invented |

### Verification (this host, head `f413572`)

- `cargo fmt --all -- --check` clean.
- `cargo clippy --workspace --all-targets` 0 warnings.
- `cargo test --workspace`: 323 passed, 0 failed, 1 ignored (live probe).
- Clean checkout: `git archive f413572` into an empty directory, then
  `cargo metadata --offline` (12 members) and
  `cargo check --workspace --all-targets --offline` pass, and
  `cargo test -p agentlink-gateway -p agentlink-hub --offline` gives 92 passed.
- The real `agentlink-hub.exe` was started with a temporary profile
  (`APPDATA`/`LOCALAPPDATA` redirected, `AGENTLINK_V1_LISTEN=127.0.0.1:18866`):
  `/v1/local-ai/{status,providers,telemetry,models/unsloth}` and
  `/v1/agents/opencode/sessions` returned 200 with the owner key, the same
  routes without a token returned 401, `/v1/health` returned 200
  unauthenticated, and the hub log recorded `v1 API started` and
  `authenticated v1 API listening on loopback`. Audit lines carry
  `deviceId`/`tokenId`/method/path/status only.
  Side effect to note: that run appended hub-log and audit lines under
  `D:\DEBUGGING LOGS\Agent Link` (logs only; the state database was temporary).
- The captured responses were parsed with the Portal's own
  `lib/local-ai/parsers.ts` (copied read-only, run under Node type stripping):
  status `protocolVersion=1, remoteState=on, scopes=5, activeAgentSessionCount=50`;
  providers `ollama=online/2, lm_studio=online/4, unsloth=offline/0,
  llama_cpp=online/1`; a model row with `quantization`, `sizeBytes`,
  `estimatedVramMb`, `status`; telemetry `healthy`, 3 GPUs,
  `aggregateVramTotalMb=61434`; 50 sessions; 0 Unsloth artifacts.

### Remaining external deployment steps

1. A tunnel in front of `127.0.0.1:18766` (Tailscale Funnel or Cloudflare) with
   TLS; nothing here opens a non-loopback port.
2. Set `OPENCODE_SERVER_PASSWORD` and `AGENTLINK_LLAMACPP_KEY_FILE` in the hub's
   service environment so the adapters authenticate.
3. Pair the phone through the tray flow. The hub now accepts persisted paired
   device tokens, but `pair.start` is still a tray IPC placeholder, so do not
   treat phone pairing as end-to-end until that flow is wired and verified.
4. Live write verification (load/unload/pull, task submission) against the real
   runtimes — deliberately not run here to avoid disturbing running inference.

## Stage 3 — independent review remediation

Fixes for the blockers raised in the independent review; each has a regression
test using synthetic fixtures.

| Review finding | Fix | Regression test |
| --- | --- | --- |
| Owner key had 64-bit entropy on Windows and unchecked ACLs | `random_token` uses `getrandom` (BCryptGenRandom / getrandom(2)); key files are restricted and verified before use, and startup fails closed otherwise | `owner_key_permission_tests` — Everyone-readable file, inherited-ACE file, 0644 file refused; created key verified |
| Assignment claimed `completed` without persisting routing | `assignments.rs` stores the routing after a successful load; status returns it; a write failure is reported, not swallowed | `assignment_is_persisted_and_reported_in_status` |
| OpenCode accepted a task model but never sent it | session create carries `model: {id, providerID}`; half a pair is a 400 | `opencode_sends_a_pinned_model_on_session_create`, `opencode_refuses_half_a_model_selection` |
| Idempotency key was global and omitted the provider | reservation key = token + exact route (provider/agent/task) + caller key; fingerprint over that route and body | `idempotency_keys_do_not_cross_providers_or_clients` |
| Failed requests left the key pending | every adapter error path releases the reservation | `failed_operations_release_their_idempotency_key` |
| Audit logged the raw caller key | only `idempotent: true/false` is recorded | `audit_never_records_the_caller_idempotency_key` |
| Capabilities overstated tool calling, split GPU, context, GGUF | capabilities now come from the adapters; no capability is inferred from `load` | `provider_rows_satisfy_the_portal_parser`, capability assertions |
| Release built only the security crate; staging silently staged docs | release tests and builds `agentlink-hub`; staging requires `agentlink-hub.exe` and writes `payload.json` | staging run stages the hub and creates the manifest; a stage without the binary fails with a clear error |

### Verification (this stage)

- `cargo fmt --all -- --check` clean; `cargo clippy --workspace --all-targets` 0 warnings.
- `cargo test --workspace`: 53 gateway unit tests, 31 gateway integration tests,
  hub process and wiring tests pass.
- Real `agentlink-hub.exe` with a temporary profile: owner key created and
  verified by ACL, `GET /v1/local-ai/status` 200 with a pre-seeded
  `assignments.json` (routing returned), `/v1/health` 200, no token 401.
- `packaging/stage-payload.ps1` staged `agentlink-hub.exe` plus `payload.json`;
  the same script in a tree without `target/release/agentlink-hub.exe` fails
  with `release payload is missing: agentlink-hub.exe`.

## Stage 4 — paired-token hub wiring (2026-12-09)

The hub now opens the pairing tables in its existing `hub.db`, merges the
pairing routes onto the loopback v1 listener, and checks paired-device tokens
through the remote API's scoped authenticator. Owner-key auth remains available
for local administration. Each paired token currently receives the five
existing remote scopes because the pairing record does not persist per-device
scopes. Authentication reads expiry and revocation from SQLite for each
request, so revocation takes effect on the next request.

`DELETE /v1/devices/{id}` remains self-revocation. The tray now wires
`pair.start` (hub-only QR code, gated on `AGENTLINK_PAIRING_ORIGIN`),
`pair.cancel`, and `devices.revoke` (administrative revoke) against the same
state database, so a device can be revoked from the desktop and the revocation
persists across restarts. `pair.undo` and device rename remain placeholders.
The listener supplies the direct TCP peer to pairing rate limits; tunneled
requests still appear as loopback until a trusted client address is passed
through the remote ingress.

Verification in this stage covers paired-token authentication, scope mapping,
immediate rejection after revocation, oversized-token rejection, listener route
mounting, and the existing owner-key behavior. A listener-level test redeems a
phone code, calls the scoped Local AI API, lists the paired device, revokes its
own token, and confirms the next scoped request is rejected. An additional test
drives the tray `pair.start`/`devices.revoke` handlers to prove administrative
revocation denies only the selected device and survives a listener restart.
The full external device connection flow remains unverified.

- `cargo fmt --all -- --check` — pass.
- `cargo check -p agentlink-hub` — pass.
- `RUST_LOG=info cargo test -p agentlink-gateway -p agentlink-pairing -p agentlink-hub` — 137 passed, 0 failed, 1 ignored (live host).
- `cargo clippy -p agentlink-gateway -p agentlink-pairing -p agentlink-hub --all-targets -- -D warnings` — pass.

### Deployment is intentionally disabled

Nothing here is deployable until all of the following exist, so the branch must
not be pushed to a release branch:

1. Tray pairing-code issuance, cancellation, Undo, and admin device revocation
   are not wired to the local IPC handlers yet; only phone self-revocation is
   available on the HTTP API.
2. A tunnel with verified external TLS, and a device/cellular round-trip.
3. Production code signing for the installer.

## Not verified / open

- Remote access over cellular or external Wi-Fi. That needs a tunnel in front of
  the loopback listener and a paired phone; nothing in this branch opens a
  non-loopback port.
- Real model load/unload/pull against Ollama and LM Studio: the code paths are
  covered with fakes, but a live load was intentionally not run to avoid
  disturbing running inference on this host.
- Unsloth endpoint and native Python probe: Unsloth is not running here, so the
  adapter reports unavailable with `unsupported` for load/unload/pull.
- Formatting the workspace also normalized a few pre-existing lines in
  `agentlink-deps`, `agentlink-reach` and `agentlink-security` tests so that the
  required `cargo fmt --all -- --check` passes on this rustfmt version.

## Re-verification (this session, 2026-12-07)

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` | pass |
| `cargo clippy --workspace --all-targets` | pass, 0 warnings |
| `cargo test --workspace` | pass — all suites (17+9+16+1+10+9+54+14+31+3+3+9+10+7+9+9+26+4+12+70+1+3+9 …), no failures; `remote_gateway.rs` 26 passed, 1 ignored |
| Hardware probe (`nvidia-smi`) | 2× RTX 3090 (24 GB each, idle), 1× RTX 4070 (12 GB, ~2.6 GB in use), Ryzen 7 7800X3D (8c/16t), 63.1 GB RAM |
| Live providers | LM Studio `:1234` up (`qwen3.8-27b` loaded @ 8192 ctx); Ollama `:11434` up (`qwen3.8:27b`, `qwen4:35b-a3b-q4_K_M`); OpenCodex `:10100` up (multi-provider); llama.cpp `:8080` down; Unsloth `:8888` down |

### OpenCode model context (priority 2)

Root cause confirmed: LM Studio serves `qwen3.8-27b` at `loaded_context_length=8192`
(`max_context_length=262144`), while OpenCode's build prompt is ~10k tokens, so
`opencode run` fails with `exceeds the available context size (8192 tokens)`.

Fix (code): `tools/opencode-mcp-server/index.mjs` and `tools/github-task-queue/index.mjs`
now honor `OPENCODE_DEFAULT_MODEL` (default `lmstudio/qwen3.8-27b`) and pass `--model`.
Fix (runtime): reload the model at >= 16k context — `lms load qwen3.8-27b --context-length 32768 --gpu max -y`
(estimate 22.15 GiB, fits an idle 3090). `lms` at `%USERPROFILE%\.lmstudio\bin\lms.exe`.

### Blockers (unchanged)

- Secure MCP Tunnel: user must create the OpenAI tunnel and provide `tunnel_id` +
  runtime key before `tunnel-client init/doctor/run` and ChatGPT verification.
- No live cellular/external-network round trip; Android debug APK not installed on device.
