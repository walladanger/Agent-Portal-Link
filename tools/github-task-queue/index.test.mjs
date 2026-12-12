import test from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";
import { loadConfig, redactSecrets, runOpencode } from "./index.mjs";

const EXAMPLE_CONFIG = fileURLToPath(new URL("./config.example.json", import.meta.url));

test("loadConfig expands %USERPROFILE% with Windows backslashes after JSON.parse", () => {
  const cfg = loadConfig(EXAMPLE_CONFIG, "C:\\Users\\Warwick");
  assert.equal(cfg.taskStore, "C:\\Users\\Warwick/.agentlink/tasks.json");
  assert.equal(cfg.auditLog, "C:\\Users\\Warwick/.agentlink/audit.jsonl");
  assert.deepEqual(cfg.allowedRepos, ["walladanger/agent-link-companion"]);
});

test("runOpencode uses ESM spawnSync with shell:false and passes metacharacters literally", () => {
  const dir = mkdtempSync(join(tmpdir(), "gtq-test-"));
  try {
    const marker = join(dir, "pwned.txt");
    const fakeCli = join(dir, "fake-opencode.mjs");
    writeFileSync(
      fakeCli,
      "process.stdout.write(JSON.stringify(process.argv.slice(2)));\n",
      "utf8",
    );
    const payload = `status & echo pwned > "${marker}" ; echo pwned`;
    const out = runOpencode(payload, { bin: fakeCli, model: "lmstudio/qwen3.8-27b", timeout: 10000 });
    assert.equal(existsSync(marker), false, "shell metacharacters must not execute");
    const argv = JSON.parse(out);
    assert.deepEqual(argv, ["run", "--auto", "--model", "lmstudio/qwen3.8-27b", payload]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("redactSecrets strips Bearer, alk_, ghp_, github_pat_, and sk- tokens before posting comments", () => {
  const dir = mkdtempSync(join(tmpdir(), "gtq-redact-"));
  try {
    const fakeCli = join(dir, "leaky-opencode.mjs");
    const secrets = [
      "Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig",
      "alk_testownerkey1234567890abcdef",
      "ghp_1234567890abcdefghijklmnopqrstuvwx",
      "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqr",
      "sk-proj-1234567890abcdefghijklmnop",
    ];
    writeFileSync(
      fakeCli,
      `process.stdout.write(${JSON.stringify(secrets.join(" | "))});\nprocess.stderr.write("err: " + ${JSON.stringify(secrets[2])});\n`,
      "utf8",
    );
    const out = runOpencode("inspect", { bin: fakeCli, model: "lmstudio/qwen3.8-27b", timeout: 10000 });
    for (const secret of secrets) {
      assert.equal(out.includes(secret), false, `secret leaked: ${secret}`);
    }
    assert.ok(out.includes("Bearer [REDACTED]"));
    assert.ok(out.includes("[REDACTED]"));

    const direct = redactSecrets(`auth: ${secrets.join(" ")}`);
    for (const secret of secrets) {
      assert.equal(direct.includes(secret), false);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
