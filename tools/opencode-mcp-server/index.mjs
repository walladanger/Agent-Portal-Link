import { execFileSync, spawn } from "node:child_process";
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { delimiter, dirname, extname, isAbsolute, join, resolve } from "node:path";
import { homedir } from "node:os";
import { pathToFileURL } from "node:url";
import { redact } from "./redact.mjs";

const OPENCODE_BIN = process.env.OPENCODE_BIN || "opencode";
const OPENCODE_CWD = process.env.OPENCODE_CWD || process.cwd();
// Default model for `opencode_run`. Local models must be loaded at >= 12k context
// (LM Studio defaults to 8192, which fails OpenCode's ~10k-token build prompt).
const OPENCODE_DEFAULT_MODEL = process.env.OPENCODE_DEFAULT_MODEL || "lmstudio/qwen3.8-27b";

const SAFE_MODEL_RE = /^[A-Za-z0-9][A-Za-z0-9._:/@-]{0,199}$/;
const SAFE_AGENT_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/;
const ALLOWED_FORMATS = new Set(["default", "json"]);
const JS_EXTS = new Set([".js", ".mjs", ".cjs"]);
const SHIM_EXTS = new Set([".cmd", ".bat"]);
const UI_CONTROL_TYPES = new Set([
  "Button", "CheckBox", "ComboBox", "Custom", "DataGrid", "DataItem", "Document",
  "Edit", "Group", "Header", "HeaderItem", "Hyperlink", "Image", "List", "ListItem",
  "Menu", "MenuBar", "MenuItem", "Pane", "ProgressBar", "RadioButton", "ScrollBar",
  "Separator", "Slider", "Spinner", "SplitButton", "StatusBar", "Tab", "TabItem",
  "Table", "Text", "Thumb", "TitleBar", "ToolBar", "ToolTip", "Tree", "TreeItem",
  "Window",
]);
const WINDOWS_POLICY = {
  allowWindowList: process.env.AGENTLINK_MCP_ALLOW_WINDOW_LIST === "1",
  allowWindowMutation: process.env.AGENTLINK_MCP_ALLOW_WINDOW_MUTATION === "1",
  allowClipboard: process.env.AGENTLINK_MCP_ALLOW_CLIPBOARD === "1",
  allowUiAutomation: process.env.AGENTLINK_MCP_ALLOW_UI_AUTOMATION === "1",
  maxClipboardBytes: clampInt(process.env.AGENTLINK_MCP_MAX_CLIPBOARD_BYTES, 65_536, 1, 1_048_576),
};
const WINDOWS_AUDIT_LOG = process.env.AGENTLINK_MCP_AUDIT_LOG || join(homedir(), ".agentlink", "opencode-mcp-audit.jsonl");

const TASK_STORE = process.env.GTQ_TASK_STORE || join(homedir(), ".agentlink", "tasks.json");
function readTaskStore() {
  try { return JSON.parse(readFileSync(TASK_STORE, "utf8")); } catch { return { tasks: {} }; }
}
function writeTaskStore(t) { writeFileSync(TASK_STORE, JSON.stringify(t, null, 2)); }

const string = { type: "string" };
const definitions = [
  ["opencode_models", "List available OpenCode models.", {}, [], true, false],
  ["opencode_session_list", "List OpenCode sessions.", {}, [], true, false],
  [
    "opencode_run",
    "Run an OpenCode task with a message and return the output. May take up to 120s.",
    { message: string, model: string, agent: string, format: { type: "string", enum: ["default", "json"] } },
    ["message"],
    false,
    true,
  ],
  ["task_status", "Get status of a task by ID from the shared task store.", { task_id: string }, ["task_id"], true, false],
  ["task_result", "Get the result/output of a completed task.", { task_id: string }, ["task_id"], true, false],
  ["task_cancel", "Request cancellation of a queued/running task.", { task_id: string }, ["task_id"], false, true],
  ["connection_health", "Check OpenCode + task store health.", {}, [], true, false],
  [
    "window_list",
    "List bounded top-level Windows metadata when window inspection is explicitly enabled.",
    { limit: { type: "integer", minimum: 1, maximum: 200 } }, [], true, false,
  ],
  [
    "window_focus",
    "Focus one unambiguous top-level Windows window when window mutation is explicitly enabled.",
    { pid: { type: "integer", minimum: 1 }, title_contains: { type: "string", maxLength: 256 } }, [], false, false,
  ],
  ["clipboard_read", "Read bounded plain text from the Windows clipboard when explicitly enabled.", {}, [], true, false],
  [
    "clipboard_write",
    "Replace the Windows clipboard with bounded plain text when explicitly enabled.",
    { text: { type: "string", maxLength: 1_048_576 } }, ["text"], false, true,
  ],
  [
    "ui_find",
    "Find bounded allow-listed UI Automation metadata in one unambiguous Windows window when explicitly enabled.",
    {
      pid: { type: "integer", minimum: 1 }, title_contains: { type: "string", maxLength: 256 },
      name: { type: "string", maxLength: 256 }, automation_id: { type: "string", maxLength: 256 },
      control_type: { type: "string", enum: [...UI_CONTROL_TYPES] }, limit: { type: "integer", minimum: 1, maximum: 100 },
    }, [], true, false,
  ],
  [
    "ui_invoke",
    "Invoke or toggle one allow-listed UI Automation element when explicitly enabled.",
    {
      pid: { type: "integer", minimum: 1 }, title_contains: { type: "string", maxLength: 256 },
      name: { type: "string", maxLength: 256 }, automation_id: { type: "string", maxLength: 256 },
      control_type: { type: "string", enum: [...UI_CONTROL_TYPES] }, action: { type: "string", enum: ["invoke", "toggle"] },
    }, ["action"], false, true,
  ],
];

const tools = definitions.map(([name, description, properties, required, readOnly, destructive]) => ({
  name,
  description,
  inputSchema: { type: "object", properties, required, additionalProperties: false },
  annotations: { readOnlyHint: readOnly, destructiveHint: destructive, idempotentHint: false, openWorldHint: true },
}));
const WINDOWS_TOOL_NAMES = new Set([
  "window_list", "window_focus", "clipboard_read", "clipboard_write", "ui_find", "ui_invoke",
]);

const output = (value) => process.stdout.write(`${JSON.stringify(value)}\n`);

function clampInt(value, fallback, min, max) {
  const parsed = Number.parseInt(value ?? "", 10);
  return Number.isInteger(parsed) && parsed >= min ? Math.min(parsed, max) : fallback;
}

function quotePowerShell(value) {
  return `'${String(value).replaceAll("'", "''")}'`;
}

function requireWindowsPolicy(enabled, label) {
  if (process.platform !== "win32") throw new Error("Windows desktop tools are only available on Windows.");
  if (!enabled) throw new Error(`${label} is disabled by policy.`);
}

export function runPowerShell(script, maxOutputBytes = 262_144) {
  return new Promise((resolvePromise, reject) => {
    const child = spawn("powershell.exe", ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script], {
      shell: false,
      windowsHide: true,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = Buffer.alloc(0);
    let stderr = Buffer.alloc(0);
    const capAppend = (current, chunk) => {
      if (current.length >= maxOutputBytes) return current;
      const joined = Buffer.concat([current, chunk]);
      return joined.length > maxOutputBytes ? joined.subarray(0, maxOutputBytes) : joined;
    };
    let settled = false;
    const finish = (fn, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      fn(value);
    };
    const timer = setTimeout(() => {
      child.kill();
      finish(reject, new Error("Windows desktop command timed out."));
    }, 30_000);
    child.stdout.on("data", (chunk) => { stdout = capAppend(stdout, chunk); });
    child.stderr.on("data", (chunk) => { stderr = capAppend(stderr, chunk); });
    child.once("error", (error) => finish(reject, error));
    child.once("close", (code) => {
      if (code !== 0) finish(reject, new Error(stderr.toString("utf8").trim() || `PowerShell exited ${code}.`));
      else finish(resolvePromise, stdout.toString("utf8").trim());
    });
  });
}

function safeAuditArgs(args) {
  const safe = {};
  for (const [key, value] of Object.entries(args || {})) {
    if (key === "pid" || key === "limit" || key === "action" || key === "control_type") safe[key] = value;
    else if (typeof value === "string") safe[key] = `[${value.length} chars omitted]`;
    else safe[key] = "[omitted]";
  }
  return safe;
}

let auditLogAclAttempted = false;
function restrictAuditLogAcl() {
  // `mode: 0o600` below is a POSIX-only hint; on Windows the file inherits the
  // directory ACL. Reset inheritance and grant only the current user so the
  // audit log is not readable by other local accounts.
  if (process.platform !== "win32" || auditLogAclAttempted) return;
  auditLogAclAttempted = true;
  const user = process.env.USERNAME;
  if (!user) return;
  try {
    execFileSync("icacls", [WINDOWS_AUDIT_LOG, "/inheritance:r", "/grant:r", `${user}:(R,W)`], {
      windowsHide: true,
      stdio: "ignore",
    });
  } catch {
    // Best effort: auditing must not make a policy-approved control action fail.
  }
}

function auditWindowsTool(tool, status, args) {
  try {
    mkdirSync(dirname(WINDOWS_AUDIT_LOG), { recursive: true });
    appendFileSync(
      WINDOWS_AUDIT_LOG,
      `${JSON.stringify({ time: new Date().toISOString(), tool, status, args: safeAuditArgs(args) })}\n`,
      { encoding: "utf8", mode: 0o600 },
    );
    restrictAuditLogAcl();
  } catch {
    // Auditing must not make a local, policy-approved control action fail.
  }
}

function boundedText(value, label, max = 256) {
  if (typeof value !== "string" || !value.trim() || value.length > max || value.includes("\0")) {
    throw new Error(`${label} must be a non-empty string up to ${max} characters.`);
  }
  return value;
}

function selectorArgs(args = {}, requireElement = false) {
  const hasPid = args.pid !== undefined;
  const hasTitle = args.title_contains !== undefined;
  if (!hasPid && !hasTitle) throw new Error("Provide pid or title_contains.");
  if (hasPid && (!Number.isSafeInteger(args.pid) || args.pid < 1)) throw new Error("pid must be a positive integer.");
  if (hasTitle) boundedText(args.title_contains, "title_contains");
  if (requireElement) {
    if (args.name !== undefined) boundedText(args.name, "name");
    if (args.automation_id !== undefined) boundedText(args.automation_id, "automation_id");
    if (args.control_type !== undefined && !UI_CONTROL_TYPES.has(args.control_type)) throw new Error("Unsupported control_type.");
    if (args.name === undefined && args.automation_id === undefined && args.control_type === undefined) {
      throw new Error("Provide name, automation_id, or control_type.");
    }
  }
  return { hasPid, hasTitle };
}

async function resolveWindow(args) {
  const { hasPid, hasTitle } = selectorArgs(args);
  const filters = [];
  if (hasPid) filters.push(`$_.Id -eq ${args.pid}`);
  if (hasTitle) {
    filters.push(`$_.MainWindowTitle.IndexOf(${quotePowerShell(args.title_contains)}, [StringComparison]::OrdinalIgnoreCase) -ge 0`);
  }
  const script = [
    `$listed = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 -and ${filters.join(" -and ")} }); if ($listed.Count -gt 2) { $listed = @($listed[0..1]) }; $matches = @($listed | ForEach-Object { [pscustomobject]@{ pid = $_.Id; handle = $_.MainWindowHandle.ToInt64(); title = $_.MainWindowTitle; processName = $_.ProcessName } })`,
    "$matches | ConvertTo-Json -Depth 3 -Compress",
  ].join("; ");
  const output = await runPowerShell(script);
  let matches;
  try { matches = output ? JSON.parse(output) : []; } catch { throw new Error("Windows returned invalid window metadata."); }
  if (!Array.isArray(matches)) matches = [matches];
  if (matches.length === 0) throw new Error("No matching top-level window was found.");
  if (matches.length > 1) throw new Error("Window selector is ambiguous; provide an exact pid.");
  return matches[0];
}

function uiCondition(args) {
  const conditions = [];
  if (args.name !== undefined) {
    conditions.push(`[System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::NameProperty, ${quotePowerShell(args.name)})`);
  }
  if (args.automation_id !== undefined) {
    conditions.push(`[System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::AutomationIdProperty, ${quotePowerShell(args.automation_id)})`);
  }
  if (args.control_type !== undefined) {
    conditions.push(`[System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::${args.control_type})`);
  }
  return conditions.length === 1 ? conditions[0] : `[System.Windows.Automation.AndCondition]::new(${conditions.join(", ")})`;
}

async function windowsTool(name, args) {
  if (name === "window_list") {
    requireWindowsPolicy(WINDOWS_POLICY.allowWindowList, "Window listing");
    const limit = args.limit === undefined ? 100 : args.limit;
    if (!Number.isSafeInteger(limit) || limit < 1 || limit > 200) throw new Error("limit must be an integer from 1 to 200.");
    const result = await runPowerShell(
      `$listed = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 }); if ($listed.Count -gt ${limit}) { $listed = @($listed[0..(${limit} - 1)]) }; $listed | ForEach-Object { [pscustomobject]@{ pid = $_.Id; handle = $_.MainWindowHandle.ToInt64(); title = $_.MainWindowTitle; processName = $_.ProcessName } } | ConvertTo-Json -Depth 3 -Compress`,
    );
    return result || "[]";
  }
  if (name === "window_focus") {
    requireWindowsPolicy(WINDOWS_POLICY.allowWindowMutation, "Window mutation");
    const target = await resolveWindow(args);
    const script = [
      `Add-Type -TypeDefinition ${quotePowerShell("using System; using System.Runtime.InteropServices; public static class AgentLinkUser32 { [DllImport(\"user32.dll\")] public static extern bool SetForegroundWindow(IntPtr hWnd); }")}`,
      `$ok = [AgentLinkUser32]::SetForegroundWindow([IntPtr]${target.handle})`,
      `if (!$ok) { throw 'Windows rejected the focus request.' }`,
      `[pscustomobject]@{ pid = ${target.pid}; title = ${quotePowerShell(target.title)}; focused = $true } | ConvertTo-Json -Compress`,
    ].join("; ");
    return runPowerShell(script);
  }
  if (name === "clipboard_read") {
    requireWindowsPolicy(WINDOWS_POLICY.allowClipboard, "Clipboard access");
    const result = await runPowerShell([
      "Add-Type -AssemblyName System.Windows.Forms",
      "$text = [System.Windows.Forms.Clipboard]::GetText()",
      `if ([Text.Encoding]::UTF8.GetByteCount($text) -gt ${WINDOWS_POLICY.maxClipboardBytes}) { throw 'Clipboard text exceeds the configured byte limit.' }`,
      "$text",
    ].join("; "), WINDOWS_POLICY.maxClipboardBytes);
    return result;
  }
  if (name === "clipboard_write") {
    requireWindowsPolicy(WINDOWS_POLICY.allowClipboard, "Clipboard access");
    if (typeof args.text !== "string" || args.text.includes("\0")) throw new Error("text must be a string without NUL bytes.");
    const text = args.text;
    if (Buffer.byteLength(text, "utf8") > WINDOWS_POLICY.maxClipboardBytes) throw new Error("Clipboard text exceeds the configured byte limit.");
    const encoded = Buffer.from(text, "utf8").toString("base64");
    return runPowerShell([
      "Add-Type -AssemblyName System.Windows.Forms",
      `$text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String(${quotePowerShell(encoded)}))`,
      "if ($text.Length -eq 0) { [System.Windows.Forms.Clipboard]::Clear() } else { [System.Windows.Forms.Clipboard]::SetText($text) }",
      `[pscustomobject]@{ bytes = ${Buffer.byteLength(text, "utf8")}; written = $true } | ConvertTo-Json -Compress`,
    ].join("; "));
  }
  if (name === "ui_find" || name === "ui_invoke") {
    requireWindowsPolicy(WINDOWS_POLICY.allowUiAutomation, "UI Automation control");
    selectorArgs(args, true);
    const target = await resolveWindow(args);
    const condition = uiCondition(args);
    if (name === "ui_find") {
      const limit = args.limit === undefined ? 25 : args.limit;
      if (!Number.isSafeInteger(limit) || limit < 1 || limit > 100) throw new Error("limit must be an integer from 1 to 100.");
      return runPowerShell([
        "Add-Type -AssemblyName UIAutomationClient; Add-Type -AssemblyName UIAutomationTypes",
        `$window = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]${target.handle})`,
        "if ($null -eq $window) { throw 'Could not access the selected window through UI Automation.' }",
        `$condition = ${condition}`,
        `$found = @($window.FindAll([System.Windows.Automation.TreeScope]::Descendants, $condition)); if ($found.Count -gt ${limit}) { $found = @($found[0..(${limit} - 1)]) }; $items = @($found | ForEach-Object { [pscustomobject]@{ name = $_.Current.Name; automationId = $_.Current.AutomationId; controlType = $_.Current.ControlType.ProgrammaticName; enabled = $_.Current.IsEnabled; offscreen = $_.Current.IsOffscreen } })`,
        "$items | ConvertTo-Json -Depth 4 -Compress",
      ].join("; "));
    }
    if (args.action !== "invoke" && args.action !== "toggle") throw new Error("action must be invoke or toggle.");
    const actionScript = args.action === "invoke"
      ? "$pattern = $element.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern); $pattern.Invoke()"
      : "$pattern = $element.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern); $pattern.Toggle()";
    return runPowerShell([
      "Add-Type -AssemblyName UIAutomationClient; Add-Type -AssemblyName UIAutomationTypes",
      `$window = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]${target.handle})`,
      "if ($null -eq $window) { throw 'Could not access the selected window through UI Automation.' }",
      `$condition = ${condition}`,
      "$element = $window.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $condition)",
      "if ($null -eq $element) { throw 'No matching UI Automation element was found.' }",
      actionScript,
      `[pscustomobject]@{ action = ${quotePowerShell(args.action)}; name = $element.Current.Name; automationId = $element.Current.AutomationId; controlType = $element.Current.ControlType.ProgrammaticName } | ConvertTo-Json -Compress`,
    ].join("; "));
  }
  throw new Error("Unknown Windows tool");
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
  // Match npm-style shims pointing to "%~dp0\..." or "%dp0%\..." (.js/.mjs/.cjs/.exe)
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
  // Also check for a sibling native .exe with the same stem.
  const siblingExe = `${shimPath.slice(0, -extname(shimPath).length)}.exe`;
  if (existsSync(siblingExe)) return { command: siblingExe, prefixArgs: [] };
  throw new Error(
    `Cannot resolve ${shimPath} to a native executable or JS entrypoint without invoking a shell; set OPENCODE_BIN to the actual binary or .js/.mjs entrypoint`,
  );
}

/**
 * Resolve an OpenCode executable/entrypoint so we always spawn with `shell: false`.
 */
export function resolveOpencodeCommand(bin = OPENCODE_BIN, env = process.env) {
  const resolved = findOnPath(bin, env) || bin;
  const ext = extname(resolved).toLowerCase();
  if (JS_EXTS.has(ext)) {
    return { command: process.execPath, prefixArgs: [resolved] };
  }
  if (SHIM_EXTS.has(ext)) {
    if (!existsSync(resolved)) {
      throw new Error(`OpenCode shim not found: ${bin}; set OPENCODE_BIN to the actual executable or JS entrypoint`);
    }
    return resolveWindowsShim(resolved);
  }
  return { command: resolved, prefixArgs: [] };
}

/**
 * Validate caller arguments for `opencode_run` and build a literal argv list.
 */
export function buildOpencodeRunArgs(args, defaultModel = OPENCODE_DEFAULT_MODEL) {
  if (typeof args?.message !== "string" || !args.message.trim() || args.message.includes("\0")) {
    throw new Error("message required");
  }
  const model = args.model !== undefined ? args.model : defaultModel;
  if (model !== undefined && model !== "") {
    if (typeof model !== "string" || !SAFE_MODEL_RE.test(model)) {
      throw new Error("invalid model");
    }
  }
  if (args.agent !== undefined) {
    if (typeof args.agent !== "string" || !SAFE_AGENT_RE.test(args.agent)) {
      throw new Error("invalid agent");
    }
  }
  if (args.format !== undefined) {
    if (typeof args.format !== "string" || !ALLOWED_FORMATS.has(args.format)) {
      throw new Error("invalid format");
    }
  }
  const cliArgs = ["run", "--auto"];
  if (model) cliArgs.push("--model", model);
  if (args.agent) cliArgs.push("--agent", args.agent);
  if (args.format) cliArgs.push("--format", args.format);
  cliArgs.push(args.message);
  return cliArgs;
}

export function runOpencode(args, timeoutMs = 120000, bin = OPENCODE_BIN, cwd = OPENCODE_CWD) {
  const { command, prefixArgs } = resolveOpencodeCommand(bin);
  return new Promise((resolvePromise, reject) => {
    const child = spawn(command, [...prefixArgs, ...args], {
      cwd,
      shell: false,
      windowsHide: true,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    const timer = setTimeout(() => { child.kill(); reject(new Error("opencode timed out")); }, timeoutMs);
    child.stdout.on("data", (d) => { stdout += d; });
    child.stderr.on("data", (d) => { stderr += d; });
    child.on("close", (code) => {
      clearTimeout(timer);
      resolvePromise({ code, stdout: redact(stdout), stderr: redact(stderr) });
    });
    child.on("error", (e) => { clearTimeout(timer); reject(e); });
  });
}

async function handle(message) {
  if (message?.jsonrpc !== "2.0" || typeof message.method !== "string")
    return output({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "Invalid request" } });
  if (!Object.hasOwn(message, "id")) return;
  const reply = (result) => output({ jsonrpc: "2.0", id: message.id, result });
  switch (message.method) {
    case "initialize":
      return reply({
        protocolVersion: ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"].includes(message.params?.protocolVersion)
          ? message.params.protocolVersion : "2025-06-18",
        capabilities: { tools: {} },
        serverInfo: { name: "opencode-mcp-server", version: "0.1.0" },
      });
    case "ping": return reply({});
    case "tools/list": return reply({ tools });
    case "tools/call": {
      const toolName = message.params?.name;
      const args = message.params?.arguments ?? {};
      try {
        const tool = tools.find((t) => t.name === toolName);
        if (!tool) throw new Error("Unknown tool");
        let result;
        if (WINDOWS_TOOL_NAMES.has(tool.name)) {
          result = await windowsTool(tool.name, args);
          auditWindowsTool(tool.name, "ok", args);
        } else if (tool.name === "opencode_models") {
          const r = await runOpencode(["models"]);
          result = r.stdout || r.stderr;
        } else if (tool.name === "opencode_session_list") {
          const r = await runOpencode(["session", "list"]);
          result = r.stdout || r.stderr;
        } else if (tool.name === "opencode_run") {
          const cliArgs = buildOpencodeRunArgs(args);
          const r = await runOpencode(cliArgs, 180000);
          result = `${r.stdout}${r.stderr ? `\n--- stderr ---\n${r.stderr}` : ""}`.trim();
        } else if (tool.name === "task_status" || tool.name === "task_result") {
          if (typeof args.task_id !== "string" || !args.task_id.trim()) throw new Error("task_id required");
          const store = readTaskStore();
          const t = store.tasks?.[args.task_id];
          if (!t) throw new Error("unknown task");
          result = tool.name === "task_status"
            ? `status=${t.status} repo=${t.repo} issue=${t.issue} created=${t.createdAt}${t.completedAt ? ` completed=${t.completedAt}` : ""}`
            : (t.result || t.error || "(no result yet)");
        } else if (tool.name === "task_cancel") {
          if (typeof args.task_id !== "string" || !args.task_id.trim()) throw new Error("task_id required");
          const store = readTaskStore();
          const t = store.tasks?.[args.task_id];
          if (!t) throw new Error("unknown task");
          if (t.status === "completed" || t.status === "failed") throw new Error("cannot cancel finished task");
          t.status = "cancelled";
          t.cancelledAt = new Date().toISOString();
          writeTaskStore(store);
          result = `task ${args.task_id} cancelled`;
        } else if (tool.name === "connection_health") {
          const store = readTaskStore();
          const n = Object.keys(store.tasks || {}).length;
          result = `ok; taskStore=${TASK_STORE}; tasks=${n}; opencode=available`;
        }
        return reply({ content: [{ type: "text", text: redact(result || "(no output)") }] });
      } catch (error) {
        if (WINDOWS_TOOL_NAMES.has(toolName)) auditWindowsTool(toolName, "error", args);
        return reply({ isError: true, content: [{ type: "text", text: redact(error.message) }] });
      }
    }
    default: return output({ jsonrpc: "2.0", id: message.id, error: { code: -32601, message: "Method not found" } });
  }
}

function startStdioLoop() {
  let pending = "";
  let chain = Promise.resolve();
  process.stdin.setEncoding("utf8");
  process.stdin.on("data", (chunk) => {
    pending += chunk;
    for (;;) {
      const end = pending.indexOf("\n");
      if (end < 0) break;
      const line = pending.slice(0, end);
      pending = pending.slice(end + 1);
      if (Buffer.byteLength(line) > 1024 * 1024) { process.exitCode = 1; process.stdin.destroy(); return; }
      chain = chain.then(async () => {
        try { await handle(JSON.parse(line)); }
        catch { output({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } }); }
      });
    }
  });
}

const isMain = process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href;
if (isMain) startStdioLoop();
