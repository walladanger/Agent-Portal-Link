# Threat checklist

Source: Agent Link Companion design spec, Security table. Status is what this crate does on its own. "Ready to wire" means the hub must call the function. Rows that need a real Windows session are called out.

| Risk | Control in this crate | Status |
| --- | --- | --- |
| Stolen QR photo or screenshot | 160-bit pairing code, 5 minute TTL, single use. Reuse answers 401 `expired`. Phone confirm screen and the tray Undo toast belong to the phone app and the tray. | Ready to wire |
| Brute-forcing pairing | Five failed redeems per client inside one minute arm a 10 minute lockout. The sixth request is 429 and does not consume a valid code. Failure text is `unauthorized`, `expired`, or `locked`, never the code. | Implemented |
| Lost or stolen phone | 256-bit `alk_` device token, returned once. Stored form is SHA-256 with a pepper from Credential Manager. Live socket close is the hub's job when it deletes the hash. | Ready to wire |
| Traffic sniffing | LAN plain HTTP is rejected unless the setting is on. TLS for remote paths is Cloudflare or Tailscale, not a certificate in this crate. | Ready to wire |
| Hub exposed to the internet | Local and remote listeners accept a loopback peer only. Host must be loopback or a configured public name. `GET /v1/health` is the only unauthenticated route, and a bad Host is 403 even for health. | Implemented |
| Agent touching files outside projects | Lexical confinement for Windows and Unix paths, then `canonicalize` when the path exists so a symlink cannot leave the root. | Implemented |
| Silent approvals | Default mode is always-ask. Edits outside the project are never automatic. `PERMISSION_DECISIONS_ARE_AUDITED` is true. | Implemented |
| Privilege | An elevation value exists only after the exact command list is disclosed. The UAC prompt itself is WP-10. | Ready to wire |
| Secrets at rest | Pepper, Cloudflare Access service tokens, and agent API keys use `SecretStore`. Windows implementation is Credential Manager, which is DPAPI-backed, plus `CryptProtectData` for a raw blob. `config.toml` is rejected when a value looks like a secret. The Credential Manager round-trip was not run on Windows here. | Ready to wire |
| Secrets in logs | One redaction layer. Bearer tokens, pairing codes, `hcode`, API-key shapes, PEM private keys, and Authorization headers become `[redacted]`. ACP bodies are removed unless developer logging is on. | Implemented |
| Admin API abuse by other local users | Pipe name `\\.\pipe\agentlink-hub-<SID>` and SDDL `O:<sid>D:P(A;;GA;;;<sid>)`. Turning that SDDL into a live pipe ACL was not executed on Windows. | Ready to wire |
| Supply chain | `packaging/supply-chain/deny.toml`. The release workflow runs cargo-deny and, when `apps/tray/package.json` exists, npm audit. Tauri updater signatures wait on a key. | Ready to wire |

## Assumptions that change the spec's wording

- Rate-limit key on the remote listener is `CF-Connecting-IP` when that header is a real IP. Whether cloudflared forwards it, and what Tailscale Funnel presents to a loopback listener, was not verified. Without the header every remote client shares one bucket.
- `CF-Connecting-IP` is ignored on the local and LAN listeners because the client can set it.
- A missing `Origin` is allowed (native phone client). `Origin: null` is rejected. A present Origin must name an allowed host.
- Cloudflare Access service-token headers are compared in constant time. `CF-Access-Jwt-Assertion` is not verified; that needs the team JWKS.
- Reused and expired pairing codes both answer 401 `expired`.
- Lockout is a fixed 10 minutes from the fifth failure. It does not slide forward on later failures.
- A successful redeem clears the failure counter. It does not clear an active lockout.
- Device tokens are `alk_` plus base64url of 32 bytes so logs can see them. The hash is `SHA-256(pepper || domain || secret)` with separate domains for tokens and pairing codes.
- Symlink escapes are tested on Linux. Windows junctions and 8.3 names are not.
