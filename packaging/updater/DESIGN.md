# Auto-updater

Updates are a click, not a silent install. The spec's open question offers "always a click" or "automatic when idle". This package follows the recommended click.

Unsigned builds from `.github/workflows/release.yml` are manual downloads. They are not an updater source.

## Endpoint

One URL, and only that URL, for update metadata:

```text
https://github.com/walladanger/agent-link-companion/releases/latest/download/latest.json
```

The app does not send usage, crash, or analytics data. The settings screen can turn the weekly check off (`check updates`, default weekly, never silent-install).

## Manifest

`latest.json.template` is the Tauri v2 shape:

```json
{
  "version": "0.1.1",
  "notes": "What changed.",
  "pub_date": "2026-11-29T00:00:00Z",
  "platforms": {
    "windows-x86_64": {
      "signature": "<minisign signature>",
      "url": "https://github.com/walladanger/agent-link-companion/releases/download/v0.1.1/AgentLinkCompanion-0.1.1-setup.exe"
    }
  }
}
```

`packaging/updater/build-latest-json.ps1` fills a copy under `dist/`. For an unsigned build the signature is an empty string and `dist/UPDATER-DO-NOT-PUBLISH.txt` is written next to it. The workflow uploads that file as an artifact so the shape can be reviewed. It does not attach `latest.json` to a GitHub Release.

The tray must refuse a platform entry whose `signature` is empty or fails minisign against the public key baked into the app.

## Keys

The updater key is a minisign key from `tauri signer generate`. It is not the SignPath Authenticode certificate.

| Material | Where it lives |
| --- | --- |
| Private key | GitHub Actions secret `TAURI_SIGNING_PRIVATE_KEY`, never git |
| Key password | GitHub Actions secret `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`, if set |
| Public key | Tray updater plugin config, committed when the tray package exists |

This branch does not generate a key. The repository is private and the tray package is another work stream.

## What the tray does

Owned by the tray package, called out here so the contract is one place:

1. On the weekly check, `GET` `latest.json`. No other host.
2. If the version is newer, raise the "update available" toast. Do not download until the user asks.
3. Install only after the user clicks Install.
4. Verify the signature before replacing files.
5. Settings, the device database, logs and backups stay. They live outside the install directory (`%APPDATA%\AgentLink`, `%LOCALAPPDATA%\AgentLink`, and the D: log folder when that drive exists).

A v0.1.0 to v0.1.1 upgrade that keeps settings is the spec's acceptance test. It needs the tray and the hub on a Windows machine. It is not run here.

## When signing starts

After SignPath is in place (see `packaging/signing/SIGNPATH.md`) and the public minisign key is in the app:

1. The tag build signs the installer with SignPath.
2. The same job signs the updater artifact with the minisign key.
3. `latest.json` is uploaded to the GitHub Release.
4. The winget manifest PR is a separate step, after that signed release.
