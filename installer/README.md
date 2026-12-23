# Installer

Per-user Windows installer for Agent Link Companion. No administrator rights to install. Administrator is a later, separate step for the firewall rule, and only after the command is shown.

| File | Role |
| --- | --- |
| `nsis/agent-link-companion.nsi` | The installer the release workflow builds. |
| `nsis/hooks.nsh` | Hooks for Tauri's NSIS template, when the tray package exists. |
| `msi/Package.wxs` | Optional WiX authoring. Not compiled on this branch. |

Uninstall removes the program, the HKCU Run value, and tries to delete the `Agent Link Hub` scheduled task. Logs, backups, and config stay unless the uninstall page's checkbox is ticked. That checkbox is off by default. The checkbox does not delete `D:\DEBUGGING LOGS` itself, only the Agent Link folders under it.

Firewall-rule removal calls `netsh` and ignores failure. A per-user process often cannot delete that rule. WP-10's elevated helper is the path that can. This was not run on Windows.

`Publisher` in the registry is `Agent Link Companion contributors` because the binary is unsigned. After SignPath, the Authenticode publisher is `SignPath Foundation`.
