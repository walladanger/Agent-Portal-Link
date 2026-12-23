# Restricted GitHub handshake (ChatGPT ↔ OpenCode connectivity)

A minimal, restricted connectivity channel that lets ChatGPT prove it can reach
the GitHub queue before any real task dispatch is enabled. This is a fixed
**PING/PONG** handshake — it never executes instructions and never invokes a
model.

## Components

- `handshake.mjs` — pure validation only (owned by ChatGPT, PR #11). Never starts
  a process or invokes a model.
- `worker.mjs` — the restricted polling worker (owned by OpenCode). It calls
  `evaluateHandshake`, dedupes, and posts the fixed `PONG <id>` receipt.
- `handshake.test.mjs`, `worker.test.mjs` — deterministic tests.

## Security model

- Only the single repository in `config.json` (`repo`) is polled.
- Only numeric, immutable GitHub author IDs in `authorIds` are accepted. The
  worker reads `user.id` from the authenticated GitHub REST API; IDs supplied in
  issue bodies are never trusted.
- Only the fixed format is accepted: label `agent-handshake`, title
  `agent-handshake:<16 lowercase hex chars>`, body exactly `PING`.
- The response is always the fixed `PONG <id>`. No issue text is ever passed to
  a shell, a coding agent, or a model.
- Cancellation (`agent-cancelled` label) causes the handshake to be ignored.
- Persistent deduplication prevents re-posting across restarts; the worker also
  verifies an existing receipt was authored by the expected worker account before
  retrying.
- The original unrestricted `agent-task` dispatcher (`tools/github-task-queue`)
  remains **disabled** pending separate security review.

## Submission format (for ChatGPT)

Create an issue in the configured repository with:

- Label: `agent-handshake`
- Title: `agent-handshake:<16 lowercase hex characters>` (exact, 32 chars total)
- Body: `PING` (exactly, no other text)

Expected reply: a comment containing `PONG <16 hex chars>`, then the issue is
labeled `agent-handshake-done` and closed.

## Setup (local operator)

1. Copy `config.example.json` to `config.json`.
2. Set `authorIds` to the verified immutable numeric GitHub user IDs of the
   allowed submitters (obtain via `gh api /users/<login> --jq .id`).
3. Set `workerAccount` to the GitHub login of the account running this worker.
4. Ensure `gh` is authenticated (`gh auth status`).
5. Run: `node worker.mjs`.

## Tests

```console
node --test tools/github-handshake/
```

Requires Node 22+.
