const secrets = new Set();
export function registerSecret(value) {
  if (typeof value === "string" && value.trim()) secrets.add(value.trim());
}
export function redact(value) {
  let out = String(value ?? "");
  for (const s of secrets) out = out.split(s).join("[REDACTED]");
  // redact common token patterns
  out = out.replace(/Bearer\s+[A-Za-z0-9._~+/=-]{8,}/g, "Bearer [REDACTED]");
  out = out.replace(/Basic\s+[A-Za-z0-9+/=]{8,}/g, "Basic [REDACTED]");
  out = out.replace(/\b(?:alk|gh[pousr])_[A-Za-z0-9_-]{8,}\b/g, "[REDACTED]");
  out = out.replace(/\bgithub_pat_[A-Za-z0-9_]{20,}\b/g, "[REDACTED]");
  out = out.replace(/\bsk-(?:proj-|live-|test-)?[A-Za-z0-9_-]{16,}\b/g, "[REDACTED]");
  out = out.replace(/\bxox[baprs]-[A-Za-z0-9-]{10,}\b/g, "[REDACTED]");
  return out;
}