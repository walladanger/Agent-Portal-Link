# Packaging

Unsigned Windows distribution for Agent Link Companion. Signing waits on a public repository. See `signing/SIGNPATH.md`.

| Path | What it is |
| --- | --- |
| `signing/` | SignPath route and the code signing policy. Application not submitted. |
| `updater/` | Tauri updater design. Unsigned `latest.json` is not an update source. |
| `tauri/` | Bundle override for the tray app. That app is not edited from here. |
| `winget/` | Manifest template. No winget-pkgs pull request. |
| `supply-chain/deny.toml` | `cargo deny` licenses and advisories. |
| `stage-payload.ps1` | Files the NSIS installer packs. |
| `ensure-workspace.ps1` | Verifies the workspace manifest loads; writes nothing. |

The installer sources are in `installer/`. The workflow is `.github/workflows/windows-installer.yml`. It runs on `windows-latest`, only by hand or on a `vX.Y.Z` tag, and uploads an unsigned per-user NSIS installer plus a portable `agentlink-hub.exe`. It does not run `cargo deny`. It does not publish a GitHub Release and it does not attach `latest.json` as the updater endpoint.

Build locally on Windows, from the repo root:

```powershell
./packaging/ensure-workspace.ps1
cargo test -p agentlink-security
$env:APP_VERSION = "0.1.0"
./packaging/stage-payload.ps1
makensis -DVERSION=0.1.0 -DPAYLOAD=dist\payload -DOUTFILE=dist\AgentLinkCompanion-0.1.0-unsigned-setup.exe installer\nsis\agent-link-companion.nsi
./packaging/winget/fill-manifest.ps1
./packaging/updater/build-latest-json.ps1
```

On Linux, `packaging/ensure-workspace.sh` performs the same manifest check, and `makensis` can compile the NSIS script. The resulting installer is still a Windows program.
