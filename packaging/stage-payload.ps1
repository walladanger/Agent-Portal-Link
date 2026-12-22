# Stage dist/payload for the NSIS installer.
#
# An installer with documentation only is not releasable, so the intended hub
# executable is required: the stage fails when it was not built. The payload
# manifest lists exactly what was staged.

$ErrorActionPreference = "Stop"
$root = Resolve-Path (Join-Path $PSScriptRoot "..")
$payload = Join-Path $root "dist\payload"
if (Test-Path $payload) {
  Remove-Item -Recurse -Force $payload
}
New-Item -ItemType Directory -Force -Path $payload | Out-Null

$version = if ($env:APP_VERSION) { $env:APP_VERSION } else { "0.1.0" }
$release = Join-Path $root "target\release"

# agentlink-hub is the executable this branch ships. The tray binary joins this
# list when the tray package lands.
$required = @("agentlink-hub.exe")
$optional = @("Agent Link Companion.exe", "agentlink-tray.exe")

$missing = @($required | Where-Object { -not (Test-Path (Join-Path $release $_)) })
if ($missing.Count -gt 0) {
  throw ("release payload is missing: {0}. Build it first: cargo build --release -p agentlink-hub" -f ($missing -join ", "))
}

$staged = @()
foreach ($name in ($required + $optional)) {
  $source = Join-Path $release $name
  if (Test-Path $source) {
    Copy-Item $source (Join-Path $payload $name)
    $staged += $name
  }
}

@"
Agent Link Companion $version
Unsigned build. Installs for the current user.
SmartScreen will show Windows protected your PC until the installer is signed.
Updater: do not publish latest.json from this build.
"@ | Set-Content (Join-Path $payload "README.txt") -Encoding utf8

@{
  version = $version
  unsigned = $true
  executables = $staged
  stagedAt = (Get-Date).ToUniversalTime().ToString("o")
} | ConvertTo-Json | Set-Content (Join-Path $payload "payload.json") -Encoding utf8

Copy-Item (Join-Path $root "packaging\signing\CODE_SIGNING_POLICY.md") $payload
Copy-Item (Join-Path $root "packaging\signing\SIGNPATH.md") $payload
Copy-Item (Join-Path $root "crates\agentlink-security\THREAT_CHECKLIST.md") $payload

Copy-Item (Join-Path $root "packaging\supply-chain\CDLA-Permissive-2.0.txt") $payload

Write-Information ("staged {0} with executables: {1}" -f $payload, ($staged -join ", ")) -InformationAction Continue
