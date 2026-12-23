// GitHub Task Queue — secondary authenticated task channel for ChatGPT.
// Polls allowed repos for issues labeled `agent-task`, validates submitters,
// dedupes by task ID, dispatches to OpenCode/OpenBot, reports results back.
import { execFileSync, spawnSync } from "node:child_process";
import { readFileSync, writeFileSync, appendFileSync, mkdirSync, existsSync } from "node:fs";
import { delimiter, dirname, extname, isAbsolute, join, resolve } from "node:path";
import { homedir } from "node:os";
import { pathToFileURL } from "node:url";

const SAFE_MODEL_RE = /^[A-Za-z0-9][A-Za-z0-9._:/@-]{0,199}$/;
const JS_EXTS = new Set([".js", ".mjs", ".cjs"]);
const SHIM_EXTS = new Set([".cmd", ".bat"]);

function expandUserProfile(value, home) {
  return typeof value === "string" ? value.replace(/%USERPROFILE%/g, () => home) : value;
}

/**
 * Parse JSON config first, then expand `%USERPROFILE%` on path fields so
 * Windows backslash paths never corrupt JSON syntax.
 */
export function loadConfig(configPath, home = homedir()) {
  const cfg = JSON.parse(readFileSync(configPath, "utf8"));
  if (typeof cfg.taskStore === "string") cfg.taskStore = expandUserProfile(cfg.taskStore, home);
  if (typeof cfg.auditLog === "string") cfg.auditLog = expandUserProfile(cfg.auditLog, home);
  return cfg;
}

/**
 * Redact common secrets and credentials before storing or posting to GitHub.
 */
export function redactSecrets(value) {
  let out = String(value ?? "");
  out = out.replace(/Bearer\s+[A-Za-z0-9._~+/=-]{8,}/g, "Bearer [REDACTED]");
  out = out.replace(/Basic\s+[A-Za-z0-9+/=]{8,}/g, "Basic [REDACTED]");
  out = out.replace(/\balk_[A-Za-z0-9_-]{8,}\b/g, "[REDACTED]");
  out = out.replace(/\bgh[pousr]_[A-Za-z0-9]{20,}\b/g, "[REDACTED]");
  out = out.replace(/\bgithub_pat_[A-Za-z0-9_]{20,}\b/g, "[REDACTED]");
  out = out.replace(/\bsk-(?:proj-|live-|test-)?[A-Za-z0-9_-]{16,}\b/g, "[REDACTED]");
  out = out.replace(/\bxox[baprs]-[A-Za-z0-9-]{10,}\b/g, "[REDACTED]");
  out = out.replace(/\bAIza[0-9A-Za-z_-]{20,}\b/g, "[REDACTED]");
  out = out.replace(/\bAKIA[0-9A-Z]{16}\b/g, "[REDACTED]");
  return out;
}

function findOnPath(name, env = process.env) {
  if (isAbsolute(name) || name.includes("/") || name.includes("\\")) {
    return existsSync(name) ? resolve(name) : null;
  }
  const pathEnv = env.PATH || env.Path || "";
  const dirs = pathEnv.split(delimiter).filter(Boolean);
  const hasExt = Boolean(extname(name));
  const exts = process.platform === "win32"
    ? (hasExt ? [""] : [".exe", ".com", ".cmd", ".bat", ".mjs", ".js", ".cjs"])
    : [""];
  for (const dir of dirs) {
    for (const ext of exts) {
      const candidate = join(dir, `${name}${ext}`);
      if (existsSync(candidate)) return candidate;
    }
  }
  return null;
}

function resolveWindowsShim(shimPath) {
  const shimDir = dirname(shimPath);
  const content = readFileSync(shimPath, "utf8");
  const re = /"%(?:~dp0|dp0%)[\\/]?([^"\r\n]+?\.(?:mjs|cjs|js|exe))"/gi;
  let nativeExe = null;
  for (;;) {
    const match = re.exec(content);
    if (match === null) break;
    const candidate = resolve(shimDir, match[1].replace(/[\\/]+/g, join("a", "b").slice(1, -1)));
    if (!existsSync(candidate)) continue;
    const ext = extname(candidate).toLowerCase();
    if (JS_EXTS.has(ext)) return { command: process.execPath, prefixArgs: [candidate] };
    if (!/(?:^|[\\/])node\.exe$/i.test(candidate)) nativeExe ??= candidate;
  }
  if (nativeExe) return { command: nativeExe, prefixArgs: [] };
  const siblingExe = `${shimPath.slice(0, -extname(shimPath).length)}.exe`;
  if (existsSync(siblingExe)) return { command: siblingExe, prefixArgs: [] };
  throw new Error(
    `Cannot resolve ${shimPath} to a native executable or JS entrypoint without a shell; set OPENCODE_BIN to the actual binary or entrypoint`,
  );
}

export function resolveOpencodeCommand(bin = process.env.OPENCODE_BIN || "opencode", env = process.env) {
  const resolved = findOnPath(bin, env) || bin;
  const ext = extname(resolved).toLowerCase();
  if (JS_EXTS.has(ext)) {
    return { command: process.execPath, prefixArgs: [resolved] };
  }
  if (SHIM_EXTS.has(ext)) {
    if (!existsSync(resolved)) {
      throw new Error(`OpenCode shim not found: ${bin}; set OPENCODE_BIN to the actual executable or entrypoint`);
    }
    return resolveWindowsShim(resolved);
  }
  return { command: resolved, prefixArgs: [] };
}

export function runOpencode(
  message,
  {
    bin = process.env.OPENCODE_BIN || "opencode",
    model = process.env.OPENCODE_DEFAULT_MODEL || "lmstudio/qwen3.8-27b",
    timeout = 180000,
  } = {},
) {
  if (typeof message !== "string" || !message.trim() || message.includes("\0")) {
    throw new Error("task message required");
  }
  if (typeof model !== "string" || !SAFE_MODEL_RE.test(model)) {
    throw new Error("invalid OPENCODE_DEFAULT_MODEL");
  }
  const { command, prefixArgs } = resolveOpencodeCommand(bin);
  const r = spawnSync(command, [...prefixArgs, "run", "--auto", "--model", model, message], {
    encoding: "utf8",
    timeout,
    shell: false,
    windowsHide: true,
  });
  if (r.error) throw r.error;
  const combined = `${r.stdout || ""}${r.stderr ? `\n--- stderr ---\n${r.stderr}` : ""}`;
  return redactSecrets(combined);
}

function parseTaskId(issue) {
  // Task ID from title: "agent-task:<id>" or body line "Task-ID: <id>"
  const m1 = (issue.title || "").match(/agent-task:([A-Za-z0-9_-]{4,64})/);
  if (m1) return m1[1];
  const m2 = (issue.body || "").match(/Task-ID:\s*([A-Za-z0-9_-]{4,64})/i);
  if (m2) return m2[1];
  return `issue-${issue.number}`;
}

function hasLabel(issue, label) { return (issue.labels || []).some((l) => l.name === label); }

function main() {
  const CONFIG_PATH = process.env.GTQ_CONFIG || join(process.cwd(), "config.json");
  const cfg = loadConfig(CONFIG_PATH);
  const TASK_STORE = cfg.taskStore;
  const AUDIT_LOG = cfg.auditLog;
  mkdirSync(dirname(TASK_STORE), { recursive: true });
  mkdirSync(dirname(AUDIT_LOG), { recursive: true });
  if (!existsSync(TASK_STORE)) writeFileSync(TASK_STORE, JSON.stringify({ tasks: {} }, null, 2));

  function loadTasks() { return JSON.parse(readFileSync(TASK_STORE, "utf8")); }
  function saveTasks(t) { writeFileSync(TASK_STORE, JSON.stringify(t, null, 2)); }
  function audit(entry) {
    appendFileSync(AUDIT_LOG, `${JSON.stringify({ ts: new Date().toISOString(), ...entry })}\n`);
  }

  function gh(args) {
    return execFileSync("gh", args, { encoding: "utf8", windowsHide: true, timeout: 30000 });
  }

  function listCandidateIssues(repo) {
    const out = gh(["issue", "list", "--repo", repo, "--label", cfg.taskLabel, "--state", "open", "--json",
      "number,title,body,author,labels,createdAt", "--limit", "50"]);
    return JSON.parse(out);
  }

  function postComment(repo, number, body) {
    gh(["issue", "comment", String(number), "--repo", repo, "--body", redactSecrets(body)]);
  }

  function addLabel(repo, number, label) {
    gh(["issue", "edit", String(number), "--repo", repo, "--add-label", label]);
  }

  function closeIssue(repo, number) {
    gh(["issue", "close", String(number), "--repo", repo]);
  }

  async function processIssue(repo, issue) {
    const author = issue.author?.login;
    const taskId = parseTaskId(issue);
    const tasks = loadTasks();

    // authorized submitter check
    if (!cfg.allowedSubmitters.includes(author)) {
      audit({ event: "rejected", reason: "unauthorized_submitter", repo, issue: issue.number, author, taskId });
      postComment(repo, issue.number, `Task rejected: submitter \`${author}\` is not authorized.`);
      addLabel(repo, issue.number, "agent-rejected");
      return;
    }

    // duplicate prevention
    if (tasks.tasks[taskId] && tasks.tasks[taskId].status !== "cancelled") {
      audit({ event: "duplicate", repo, issue: issue.number, taskId });
      postComment(repo, issue.number, `Duplicate task ID \`${taskId}\` — already ${tasks.tasks[taskId].status}.`);
      return;
    }

    // cancellation check
    if (hasLabel(issue, cfg.cancelLabel)) {
      if (tasks.tasks[taskId]) { tasks.tasks[taskId].status = "cancelled"; saveTasks(tasks); }
      audit({ event: "cancelled", repo, issue: issue.number, taskId });
      postComment(repo, issue.number, `Task \`${taskId}\` cancelled.`);
      closeIssue(repo, issue.number);
      return;
    }

    // create task record
    tasks.tasks[taskId] = { taskId, repo, issue: issue.number, author, status: "queued", createdAt: new Date().toISOString(), result: null };
    saveTasks(tasks);
    audit({ event: "queued", repo, issue: issue.number, author, taskId });

    // dispatch
    tasks.tasks[taskId].status = "running";
    saveTasks(tasks);
    addLabel(repo, issue.number, "agent-running");
    audit({ event: "running", repo, issue: issue.number, taskId });

    let result;
    try {
      result = redactSecrets(runOpencode(issue.body || issue.title));
      tasks.tasks[taskId].status = "completed";
      tasks.tasks[taskId].result = result.slice(0, 20000);
      tasks.tasks[taskId].completedAt = new Date().toISOString();
      saveTasks(tasks);
      audit({ event: "completed", repo, issue: issue.number, taskId });
      postComment(repo, issue.number, `Task \`${taskId}\` completed.\n\n\`\`\`\n${result.slice(0, 4000)}\n\`\`\``);
      addLabel(repo, issue.number, cfg.doneLabel);
      closeIssue(repo, issue.number);
    } catch (e) {
      const safeError = redactSecrets(String(e));
      tasks.tasks[taskId].status = "failed";
      tasks.tasks[taskId].error = safeError.slice(0, 2000);
      saveTasks(tasks);
      audit({ event: "failed", repo, issue: issue.number, taskId, error: safeError.slice(0, 200) });
      postComment(repo, issue.number, `Task \`${taskId}\` failed: ${safeError.slice(0, 500)}`);
      addLabel(repo, issue.number, "agent-failed");
    }
  }

  async function tick() {
    for (const repo of cfg.allowedRepos) {
      try {
        const issues = listCandidateIssues(repo);
        for (const issue of issues) {
          if (hasLabel(issue, cfg.doneLabel) || hasLabel(issue, "agent-failed") || hasLabel(issue, "agent-rejected")) continue;
          await processIssue(repo, issue);
        }
      } catch (e) {
        audit({ event: "poll_error", repo, error: redactSecrets(String(e)).slice(0, 300) });
      }
    }
  }

  console.log("GitHub Task Queue started. Polling every", cfg.pollIntervalMs, "ms");
  audit({ event: "started", allowedRepos: cfg.allowedRepos, allowedSubmitters: cfg.allowedSubmitters });
  setInterval(tick, cfg.pollIntervalMs);
  tick();
}

const isMain = process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href;
if (isMain) main();