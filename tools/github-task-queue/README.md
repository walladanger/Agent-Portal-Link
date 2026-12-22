# GitHub Task Queue (secondary authenticated task channel)

Allows ChatGPT (Plus or any tier) to submit tasks through GitHub, since full
custom remote MCP write access may be restricted on Plus. OpenCode and OpenBot
poll the queue, execute authorized tasks, and report results back as issue
comments.

## Security model

- Only repos in `allowedRepos` are polled.
- Only submitters in `allowedSubmitters` may create tasks; others are rejected
  and the issue is labeled `agent-rejected`.
- Task IDs are unique; duplicate IDs are rejected (idempotency).
- Arbitrary issue/comment text is treated as **untrusted input** — it is passed
  to the agent as a task payload, never executed as a shell command. The agent
  runs under its own permission model.
- Cancellation is only honored when requested by an authorized submitter (via the
  `agent-cancelled` label).
- All events are appended to an audit log (JSONL).

## Setup

1. Copy `config.example.json` to `config.json` and edit allowlists.
2. Ensure `gh` CLI is authenticated (`gh auth status`).
3. Run: `node index.mjs` (polls every `pollIntervalMs`).

## ChatGPT submission flow

ChatGPT creates a GitHub issue in an allowed repo with:

- Label: `agent-task`
- Title containing `agent-task:<task-id>` (or body line `Task-ID: <id>`)
- Body: the task instructions (plain text, treated as untrusted).

Then poll the issue for the result comment. Cancel by adding the `agent-cancelled` label.
