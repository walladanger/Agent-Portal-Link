import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync, existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { buildOpencodeRunArgs, resolveOpencodeCommand, runOpencode, runPowerShell } from "./index.mjs";

const SERVER_PATH = fileURLToPath(new URL("./index.mjs", import.meta.url));

test("opencode_run passes shell metacharacters as a single literal argv without shell execution", async () => {
  const dir = mkdtempSync(join(tmpdir(), "opencode-mcp-test-"));
  try {
    const marker = join(dir, "pwned.txt");
    const fakeCli = join(dir, "fake-opencode.mjs");
    writeFileSync(
      fakeCli,
      "process.stdout.write(JSON.stringify(process.argv.slice(2)));\n",
      "utf8",
    );

    const payloadWin = `hi & echo pwned > "${marker}"`;
    const cliArgsWin = buildOpencodeRunArgs({
      message: payloadWin,
      model: "lmstudio/qwen3.8-27b",
      agent: "build_1",
      format: "json",
    });
    const rWin = await runOpencode(cliArgsWin, 10000, fakeCli, dir);
    assert.equal(rWin.code, 0);
    assert.equal(existsSync(marker), false, "shell redirection must never execute");
    const argvWin = JSON.parse(rWin.stdout);
    assert.deepEqual(argvWin, [
      "run",
      "--auto",
      "--model",
      "lmstudio/qwen3.8-27b",
      "--agent",
      "build_1",
      "--format",
      "json",
      payloadWin,
    ]);

    const payloadPosix = `hi ; echo pwned > "${marker}"`;
    const cliArgsPosix = buildOpencodeRunArgs({ message: payloadPosix, model: "ollama/llama3:8b" });
    const rPosix = await runOpencode(cliArgsPosix, 10000, fakeCli, dir);
    assert.equal(rPosix.code, 0);
    assert.equal(existsSync(marker), false);
    assert.equal(JSON.parse(rPosix.stdout).at(-1), payloadPosix);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("opencode_run over stdio JSON-RPC passes & echo pwned literally via npm .cmd shim without shell", () => {
  const dir = mkdtempSync(join(tmpdir(), "opencode-mcp-shim-"));
  try {
    const fakeCli = join(dir, "cli.mjs");
    writeFileSync(fakeCli, "process.stdout.write(JSON.stringify(process.argv.slice(2)));\n", "utf8");
    const shim = join(dir, "opencode.cmd");
    writeFileSync(shim, '@ECHO off\r\n"%~dp0\\node.exe" "%~dp0\\cli.mjs" %*\r\n', "utf8");

    const resolved = resolveOpencodeCommand(shim);
    assert.equal(resolved.command, process.execPath);
    assert.deepEqual(resolved.prefixArgs, [fakeCli]);

    const payload = "hello & echo pwned ; echo pwned";
    const req = JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "tools/call",
      params: { name: "opencode_run", arguments: { message: payload, model: "lmstudio/qwen3.8-27b" } },
    });
    const proc = spawnSync(process.execPath, [SERVER_PATH], {
      input: `${req}\n`,
      encoding: "utf8",
      env: { ...process.env, OPENCODE_BIN: shim, OPENCODE_CWD: dir },
      timeout: 15000,
    });
    assert.equal(proc.status, 0, proc.stderr);
    const resp = JSON.parse(proc.stdout.trim());
    assert.equal(resp.result.isError, undefined);
    const argv = JSON.parse(resp.result.content[0].text);
    assert.equal(argv.at(-1), payload);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

function expectInvalidModel(badModel) {
  assert.throws(() => buildOpencodeRunArgs({ message: "hi", model: badModel }), /invalid model/);
}

function expectInvalidAgent(badAgent) {
  assert.throws(() => buildOpencodeRunArgs({ message: "hi", agent: badAgent }), /invalid agent/);
}

test("opencode_run rejects invalid model, agent, format, and unresolvable .cmd shims", () => {
  for (const badModel of ["lmstudio/qwen & whoami", "m;id", "--exec=bad", "a b", "m\nnext", ""]) {
    if (badModel === "") continue;
    expectInvalidModel(badModel);
  }
  for (const badAgent of ["build & whoami", "bot;id", "--flag", "bad agent", "a/b"]) {
    expectInvalidAgent(badAgent);
  }
  assert.throws(() => buildOpencodeRunArgs({ message: "hi", format: "xml" }), /invalid format/);
  assert.throws(() => buildOpencodeRunArgs({ message: "hi\0nul" }), /message required/);

  const dir = mkdtempSync(join(tmpdir(), "opencode-mcp-badshim-"));
  try {
    const badShim = join(dir, "opaque.cmd");
    writeFileSync(badShim, "@echo opaque\r\n", "utf8");
    assert.throws(() => resolveOpencodeCommand(badShim), /without invoking a shell/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

function rpc(request, env = {}) {
  const proc = spawnSync(process.execPath, [SERVER_PATH], {
    input: `${JSON.stringify(request)}\n`,
    encoding: "utf8",
    env: { ...process.env, ...env },
    timeout: 15_000,
  });
  assert.equal(proc.status, 0, proc.stderr);
  return JSON.parse(proc.stdout.trim());
}

test("runPowerShell caps stdout at maxOutputBytes even for a single large chunk", async () => {
  const script = "Write-Output 'a'.PadLeft(5000, 'a')";
  const out = await runPowerShell(script, 100);
  assert.equal(Buffer.byteLength(out, "utf8"), 100);
  assert.match(out, /^a+$/);
});

test("Windows tools advertise least-privilege annotations", () => {
  const listed = rpc({ jsonrpc: "2.0", id: 1, method: "tools/list" });
  const byName = new Map(listed.result.tools.map((tool) => [tool.name, tool]));
  for (const name of ["window_list", "clipboard_read", "ui_find"]) {
    assert.equal(byName.get(name)?.annotations.readOnlyHint, true, `${name} must be read-only`);
    assert.equal(byName.get(name)?.annotations.destructiveHint, false, `${name} must not be destructive`);
  }
  for (const name of ["clipboard_write", "ui_invoke"]) {
    assert.equal(byName.get(name)?.annotations.readOnlyHint, false, `${name} must not be read-only`);
    assert.equal(byName.get(name)?.annotations.destructiveHint, true, `${name} must be destructive`);
  }
  assert.deepEqual(byName.get("ui_invoke")?.inputSchema.properties.action.enum, ["invoke", "toggle"]);
  assert.ok(byName.get("ui_find")?.inputSchema.properties.control_type.enum.includes("Button"));
});

test("Windows clipboard and UI operations fail closed and redact sensitive audit arguments", () => {
  const dir = mkdtempSync(join(tmpdir(), "opencode-mcp-audit-"));
  try {
    const audit = join(dir, "audit.jsonl");
    const secret = "super-secret-clipboard-value";
    const deniedWrite = rpc({
      jsonrpc: "2.0", id: 1, method: "tools/call",
      params: { name: "clipboard_write", arguments: { text: secret } },
    }, { AGENTLINK_MCP_AUDIT_LOG: audit });
    assert.equal(deniedWrite.result.isError, true);
    assert.match(deniedWrite.result.content[0].text, /disabled by policy/);
    const auditText = readFileSync(audit, "utf8");
    assert.doesNotMatch(auditText, new RegExp(secret));
    assert.match(auditText, /\[28 chars omitted\]/);

    for (const [name, arguments_] of [
      ["window_list", {}],
      ["window_focus", { pid: 1 }],
      ["clipboard_read", {}],
      ["ui_find", { pid: 1, control_type: "Button" }],
      ["ui_invoke", { pid: 1, control_type: "Button", action: "invoke" }],
    ]) {
      const response = rpc({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name, arguments: arguments_ } }, { AGENTLINK_MCP_AUDIT_LOG: audit });
      assert.equal(response.result.isError, true, `${name} must fail closed`);
      assert.match(response.result.content[0].text, /disabled by policy/);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
