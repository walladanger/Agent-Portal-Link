# Secure MCP Tunnel — OpenCode connection runbook

## Overview

ChatGPT connects to OpenCode through an OpenAI Secure MCP Tunnel. No inbound ports are opened; `tunnel-client` dials out over HTTPS to `api.openai.com:443` and forwards MCP JSON-RPC to a local stdio MCP server.

Components:

- MCP server: `tools/opencode-mcp-server/index.mjs` (Node.js stdio, JSON-RPC). Wraps `opencode` CLI (`opencode models`, `opencode session list`, `opencode run`).
- OpenBot MCP server: `D:\GitHub-Triage\openbot-wt-bridge\tools\openbot-support-bridge\server\index.mjs` (already shipped, stdio).
- Tunnel daemon: `tools/tunnel-client/tunnel-client.exe` v0.0.15 (downloaded).
- OpenAI-hosted tunnel endpoint + tunnel_id (created by the user in Platform tunnel settings).

## Prerequisites (user action required)

1. An OpenAI Platform organization with Tunnels Read + Manage (to create the tunnel) and a ChatGPT workspace with Tunnels Read + Use.
2. A runtime API key (`CONTROL_PLANE_API_KEY`) from <https://platform.openai.com/settings/organization/api-keys>
3. An admin API key (`OPENAI_ADMIN_KEY`) if creating the tunnel via CLI; otherwise create it in the web UI at <https://platform.openai.com/settings/organization/tunnels>
4. Associate the tunnel with both the Platform organization and the ChatGPT workspace (so it appears in ChatGPT Plugins).

## Step 1 — Create the tunnel (user)

Option A (web UI): <https://platform.openai.com/settings/organization/tunnels> → Create tunnel → note the `tunnel_id` (format `tunnel_...`).

Option B (CLI, with admin key):

```powershell
$env:OPENAI_ADMIN_KEY = "sk-admin-..."
.\tools\tunnel-client\tunnel-client.exe admin tunnels create --name opencode --organization <org_id> --workspace <workspace_id>
```

## Step 2 — Initialize the profile (one-time)

```powershell
$env:CONTROL_PLANE_API_KEY = "sk-..."
$env:CONTROL_PLANE_TUNNEL_ID = "tunnel_..."

.\tools\tunnel-client\tunnel-client.exe init `
  --sample sample_mcp_stdio_local `
  --profile opencode-mcp `
  --tunnel-id $env:CONTROL_PLANE_TUNNEL_ID `
  --mcp-command "node D:\GitHub-Triage\agent-link-companion-wt-gateway\tools\opencode-mcp-server\index.mjs"
```

## Step 3 — Validate

```powershell
.\tools\tunnel-client\tunnel-client.exe doctor --profile opencode-mcp --explain
```

Must report healthy + ready + polling.

## Step 4 — Run the daemon

```powershell
.\tools\tunnel-client\tunnel-client.exe run --profile opencode-mcp
```

Keep it running. Operator surfaces: `http://127.0.0.1:<port>/healthz`, `/readyz`, `/ui`.

## Step 5 — Connect from ChatGPT

1. Go to <https://chatgpt.com/plugins>
2. Click + → "Add custom MCP server"
3. Connection: Tunnel
4. Select the tunnel (or paste tunnel_id)
5. Configure authentication (none by default for stdio; the tunnel itself is authenticated)
6. Review the risk warning → "I understand and want to continue" → Create as a plugin
7. Test with a harmless prompt, e.g. "Use opencode_models to list available models."

## Authentication requirements

- The tunnel daemon authenticates to OpenAI with `CONTROL_PLANE_API_KEY` (runtime key, Tunnels Read + Use).
- The MCP server itself runs locally and is not exposed; no inbound port.
- ChatGPT-side access follows workspace permissions; full write-capable MCP requires ChatGPT Business/Enterprise/Edu web. Pro accounts are read/fetch only.

## OpenCode runtime note

`opencode run` requires a model with sufficient context. On this host the default
model `lmstudio/qwen3.8-27b` is loaded by LM Studio at `loaded_context_length=8192`,
but OpenCode's build prompt is ~10k tokens, so `run` fails with
`exceeds the available context size (8192 tokens)`.

Fix (local, free) — reload the model at >= 16k context on an idle 3090:

```powershell
lms load qwen3.8-27b --context-length 32768 --gpu max -y
```

`lms` is at `C:\Users\Warwick\.lmstudio\bin\lms.exe`. Check impact first with
`lms load qwen3.8-27b --context-length 32768 --gpu max --estimate-only`.

Or use a cloud model with large context via `--model` / `OPENCODE_DEFAULT_MODEL`
(e.g. `deepseek/deepseek-v4-pro`). The MCP server and GitHub task queue both honor
`OPENCODE_DEFAULT_MODEL`.

## OpenBot (separate tunnel, same pattern)

Reuse the same tunnel-client binary with a second profile pointing at the OpenBot stdio MCP server:

```powershell
.\tools\tunnel-client\tunnel-client.exe init --sample sample_mcp_stdio_local --profile openbot-mcp --tunnel-id <tunnel_id_2> --mcp-command "node D:\GitHub-Triage\openbot-wt-bridge\tools\openbot-support-bridge\server\index.mjs"
```

Create a separate tunnel for OpenBot (or associate both MCP servers to one tunnel via one combined MCP server).

## Limits

- 600 req/min per tunnel, 10 MiB serialized envelope, 120s request deadline, 1000 pending queue.
- tunnel-client must stay running; if it disconnects, requests fail until reconnect.

## Credential-free endpoint

There is no public URL. ChatGPT reaches OpenCode only through the OpenAI-hosted tunnel endpoint selected in the Plugins UI. The local MCP server address stays private.
