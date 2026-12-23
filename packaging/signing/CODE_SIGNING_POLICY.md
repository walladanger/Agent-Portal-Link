# Code signing policy

Project: Agent Link Companion  
Repository: <https://github.com/walladanger/agent-link-companion>  
License: MIT (workspace assumption; the spec's license question is still open)  
Status: unsigned builds only, until the repository is public and SignPath Foundation accepts the project.

## What may be signed

- `AgentLinkCompanion-<version>-setup.exe`, the per-user NSIS installer.
- The optional MSI, once `installer/msi/Package.wxs` has been built on a real Windows runner. That build is not verified yet.
- Tauri updater artifacts (`.sig` and `latest.json`) produced from the same git tag as the installer.

Source archives and debug symbols may be attached to a GitHub Release. They are not Authenticode-signed.

## Who signs

Intended signer: **SignPath Foundation**, after the application in `SIGNPATH.md`. The publisher name on the certificate will be `SignPath Foundation`.

Until that application is accepted, releases are unsigned. Unsigned installers are manual downloads only. They are not fed to the auto-updater.

Paid options (Azure Artifact Signing, OV, EV) are out of scope.

## How a release is built

1. A maintainer pushes a tag `vX.Y.Z` or runs the Release workflow by hand.
2. GitHub Actions on `windows-latest` runs `cargo test -p agentlink-security`, `cargo deny` when the advisory database is reachable, and the NSIS build in `installer/nsis/`.
3. The workflow uploads the unsigned installer, `SHA256SUMS.txt`, and a winget manifest with the computed hash.
4. No step in that workflow holds a SignPath token or a Tauri updater private key, unless a maintainer later adds `TAURI_SIGNING_PRIVATE_KEY` as a GitHub Actions secret. The workflow as written does not require that secret.

## Updater signatures

The Tauri updater key is separate from Authenticode.

- Generate it with `tauri signer generate` on a maintainer machine. The private key does not go in git.
- Store the private key as the GitHub Actions secret `TAURI_SIGNING_PRIVATE_KEY`, and the password as `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` if one was set.
- Commit only the public key, into the tray app's updater plugin config, when the tray package exists.
- `latest.json` is published only when every Windows platform entry has a non-empty minisign signature. An empty signature is a refusal, not an install.

Updates are never silent. The tray shows that an update is available. The user clicks Install. That matches the spec's recommended answer to the open question about automatic install.

## What a signed build must not contain

- Proprietary libraries or paid services.
- Embedded API keys, account ids, or Warwick's tunnel hostnames.
- Telemetry endpoints. The only network fetch the security crate allows for this purpose is `latest.json` on GitHub Releases, and the user can turn update checks off.

## Revocation

If a signing key leaks, stop the Release workflow, revoke the key with SignPath or retire the minisign key, publish a new public key in a release note, and ship a new installer. Old unsigned artifacts stay available only as manual downloads and are not updater targets.
