# Local AI gateway contract — draft v1

Status: proposed, not implemented. Owner: ChatGPT (contract and review). Related: Agent Link #8, Agent Portal #27, OpenBot #12. Existing hub protocol "1", pairing, ACP streams and remote ingress remain unchanged. This document defines an additive, separately versioned interface; reconcile against recovered worker code before implementing or renaming any route.

## Transport and discovery

Use the existing authenticated hub transport; do not expose provider ports. Proposed namespace /v1/local-ai. GET /v1/local-ai/capabilities returns contractVersion: 1 and the supported operations. An absent route means unsupported, not an offline host. Existing /v1/health remains unchanged. All new routes require authenticated, non-revoked device identity and explicit local-ai:read or local-ai:write scope; existing pairing alone does not grant write. MCP tools may wrap the same service, but must enforce equivalent scope and approval checks. Android uses the hub API, not an OpenAI tunnel. Unknown contract versions disable mutation.

## Read endpoints (proposed)

- GET /v1/local-ai/snapshot: contractVersion, observedAt (UTC RFC3339), providers[], gpus[], host, activeOperations[]. Return bounded, redacted data; no secrets or raw command lines.
- GET /v1/local-ai/providers/{providerId}/models: cursor-paginated inventory. Distinguish installed, available, loaded and unknown; opaque model IDs and source IDs are host-issued. No caller-supplied URLs or filesystem paths.
- GET /v1/local-ai/operations/{operationId}: status of an operation owned by the caller or explicitly shared.
- Existing agent/session APIs are authoritative for agents and coding tasks; use their IDs, do not fork their lifecycle.

Provider IDs: ollama, lm-studio, unsloth, llama-cpp; additional configured instances have distinct opaque instance IDs. Unsloth native/Studio inference is first-class; model source is a separate property. Provider record: instanceId, kind, displayName, state (ready|offline|unavailable|unknown|degraded), version (nullable), observedAt, supportedActions[], modelCount (nullable). Do not equate endpoint availability with readiness. Model record: modelId, instanceId, displayName, source (nullable), format (nullable), quantization (nullable), sizeBytes (nullable), maxContextTokens (nullable), loaded (true|false|null), gpuIds[], effectiveContextTokens (nullable). Fields unknown to the runtime are null; unsupported actions never appear as enabled UI controls.

GPU record: gpuId (stable host-issued identifier), displayName, totalVramBytes, usedVramBytes (nullable), utilizationPercent (nullable, 0–100), temperatureC (nullable), powerW (nullable), observedAt. Host: cpuUtilizationPercent, totalRamBytes, usedRamBytes, observedAt; unavailable measurements are null. Never infer GPU identity from changing ordinal. Aggregate selected compute GPUs only; display GPU is separate. All byte counts are nonnegative safe JSON integers. A stale or offline snapshot must be marked visibly; never substitute zero for unknown readings.

## Mutations and lifecycle

POST /v1/local-ai/operations accepts an idempotency key, instanceId, enumerated action (start, stop, download, load, unload), and only action-specific typed arguments. Model operations require a host-issued modelId; load may request contextTokens and gpuIds when advertised. No arbitrary commands, URLs or paths. Reject unsupported capabilities, incompatible context/GPU choices and insufficient resource estimates before side effects. Resource estimates are advisory unless confirmed; do not promise context capacity. Disruptive operations, large downloads and changes affecting active workloads require an explicit local approval bound to canonical request, device and expiry; no implicit grants. Reject unknown fields in mutation input. Return 202 with operationId and state; same key and canonical payload returns same operation; reuse with different payload returns 409. Persist claim and result before reporting success. POST /v1/local-ai/operations/{operationId}/cancel is scoped, idempotent and best-effort; acknowledge request, never report cancelled before provider confirms. States: queued, awaitingApproval, running, cancelling, succeeded, failed, cancelled, unknown. Terminal results cannot be overwritten by stale events. Unknown outcome requires reconciliation, not automatic replay. Never queue mutations offline on phone. Reconnect via read-only status retrieval.

Error envelope: {error:{code,message,retryable,requestId}}; safe messages only. HTTP 401 unauthenticated, 403 denied, 404 missing, 409 conflict, 422 invalid/unsupported, 429 rate limited, 503 unavailable. Bound request size, output, deadlines and concurrency. Redact tokens, private endpoints and sensitive paths; audit principal, operation, outcome and request ID. Reuse existing security and supervisor; do not weaken pairing or local permission controls.

## Acceptance gates

- Contract fixtures cover all four providers, unknown readings, stale data, partial failures and unsupported actions.
- Verify wrong scope/revoked device, invalid IDs, idempotency conflict, approval binding, provider failure, cancellation race and reconnect without duplicate mutation.
- Android uses actual capability flags and timestamps; fixtures clearly marked preview; no fake live readings.
- Test on Windows with available runtimes, then paired Android over cellular; record unavailable runtime operations separately.
- Do not claim deployment or merge readiness based on this document alone.
