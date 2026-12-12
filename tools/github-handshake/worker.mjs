// Restricted GitHub handshake worker (OpenCode-owned).
//
// Polls ONE allowed repository for `agent-handshake` labeled issues, validates
// the fixed PING/PONG handshake using the pure `evaluateHandshake` module, and
// posts a fixed `PONG <id>` receipt through the GitHub CLI. Issue text is
// treated as untrusted input and is never echoed or executed.
//
// The original unrestricted `agent-task` dispatcher (tools/github-task-queue)
// MUST remain disabled until a separate security review authorizes it. This
// worker uses a distinct `agent-handshake` label and never dispatches to a
// shell or coding agent.
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, dirname, resolve } from "node:path";
import { homedir } from "node:os";
import { execFileSync } from "node:child_process";
import { pathToFileURL } from "node:url";
import { evaluateHandshake } from "./handshake.mjs";

// Pure decision function (unit-tested): persistent dedupe + restart + cancellation.
//   store.receipts  - durable map keyed by `${repo}#${issue}#${id}`
//   key             - the dedupe key for this issue
//   alreadyPosted   - true when a receipt authored by the worker account exists
//   verdict         - evaluateHandshake result, or null (invalid/cancelled)
export function planAction(store, key, alreadyPosted, verdict) {
  if (verdict === null) return { action: "ignore" };
  if (store.receipts[key] || alreadyPosted) return { action: "finalize" };
  return { action: "post", receipt: verdict.receipt };
}

/**
 * Parse JSON config first, then expand `%USERPROFILE%` on path fields so
 * Windows backslash paths never corrupt JSON syntax.
 */
export function loadConfig(configPath, home = homedir()) {
  const cfg = JSON.parse(readFileSync(configPath, "utf8"));
  if (typeof cfg.store === "string") cfg.store = cfg.store.replace(/%USERPROFILE%/g, () => home);
  if (typeof cfg.auditLog === "string") cfg.auditLog = cfg.auditLog.replace(/%USERPROFILE%/g, () => home);
  return cfg;
}

function main() {
  const CONFIG_PATH = process.env.HANDSHAKE_CONFIG || join(process.cwd(), "config.json");
  const cfg = loadConfig(CONFIG_PATH);
  const policy = { repo: cfg.repo, authorIds: cfg.authorIds };
  const STORE = cfg.store;
  const AUDIT = cfg.auditLog;
  mkdirSync(dirname(STORE), { recursive: true });
  mkdirSync(dirname(AUDIT), { recursive: true });
  if (!existsSync(STORE)) writeFileSync(STORE, JSON.stringify({ receipts: {} }, null, 2));

  function load() { return JSON.parse(readFileSync(STORE, "utf8")); }
  function save(s) { writeFileSync(STORE, JSON.stringify(s, null, 2)); }
  function audit(entry) { appendFileSync(AUDIT, JSON.stringify({ ts: new Date().toISOString(), ...entry }) + "\n"); }
  function gh(args) { return execFileSync("gh", args, { encoding: "utf8", windowsHide: true, timeout: 30000 }); }

  // Fetch fresh issue metadata with the immutable numeric author id and
  // uppercase state. IDs embedded in issue bodies are never trusted.
  function fetchIssue(number) {
    const issue = JSON.parse(gh(["api", `repos/${cfg.repo}/issues/${number}`]));
    return {
      number: issue.number,
      title: issue.title,
      body: issue.body,
      state: issue.state.toUpperCase(),
      author: { id: issue.user.id, login: issue.user.login },
      labels: (issue.labels || []).map((l) => ({ name: l.name })),
    };
  }

  // Restart safety: true when a comment authored by the expected worker account
  // already carries our exact receipt (prevents re-posting after a crash).
  function receiptAlreadyPosted(number, receipt) {
    const pages = JSON.parse(gh([
      "api", `repos/${cfg.repo}/issues/${number}/comments?per_page=100`, "--paginate", "--slurp",
    ]));
    return pages.some((comments) =>
      comments.some((comment) => comment.body === receipt && comment.user?.login === cfg.workerAccount)
    );
  }

  function postReceipt(number, receipt) {
    gh(["issue", "comment", String(number), "--repo", cfg.repo, "--body", receipt]);
  }
  function addLabel(number, label) {
    gh(["issue", "edit", String(number), "--repo", cfg.repo, "--add-label", label]);
  }
  function closeIssue(number) {
    gh(["issue", "close", String(number), "--repo", cfg.repo]);
  }

  function processNumber(number) {
    const issue = fetchIssue(number);
    const verdict = evaluateHandshake(policy, cfg.repo, issue);
    const store = load();
    const key = verdict === null
      ? `${cfg.repo}#${number}`
      : `${cfg.repo}#${number}#${verdict.id}`;
    const plan = planAction(
      store,
      key,
      verdict !== null && !store.receipts[key] && receiptAlreadyPosted(number, verdict.receipt),
      verdict,
    );

    if (plan.action === "ignore") {
      // Invalid handshake, unauthorized author, or cancelled. Never echo content.
      audit({ event: "ignored", number, author: issue.author?.login });
      return;
    }

    if (plan.action === "post") {
      postReceipt(number, plan.receipt);
    }
    if (!store.receipts[key]) {
      store.receipts[key] = { id: verdict.id, number, receipt: verdict.receipt, postedAt: new Date().toISOString() };
      save(store);
    }

    // Retry these steps independently of receipt delivery.
    if (!issue.labels.some((label) => label.name === cfg.doneLabel)) {
      addLabel(number, cfg.doneLabel);
    }
    closeIssue(number);
    audit({ event: "receipt", number, id: verdict.id });
  }

  function listCandidates() {
    const list = JSON.parse(gh(["issue", "list", "--repo", cfg.repo, "--label", cfg.handshakeLabel,
      "--state", "open", "--json", "number", "--limit", "50"]));
    return list.map((i) => i.number);
  }

  function tick() {
    for (const number of listCandidates()) {
      try {
        processNumber(number);
      } catch (e) {
        audit({ event: "error", number, error: String(e).slice(0, 200) });
      }
    }
  }

  console.log(`Restricted handshake worker started. repo=${cfg.repo} poll=${cfg.pollIntervalMs}ms`);
  audit({ event: "started", repo: cfg.repo, authorIds: cfg.authorIds });
  setInterval(tick, cfg.pollIntervalMs);
  tick();
}

const isMain = process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href;
if (isMain) main();
