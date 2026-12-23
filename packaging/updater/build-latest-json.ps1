# Fill dist/latest.json from latest.json.template.
# Unsigned builds keep an empty signature and a sibling warning file.
# Do not upload latest.json to a GitHub Release from the unsigned workflow.

$ErrorActionPreference = "Stop"
$root = Resolve-Path (Join-Path $PSScriptRoot "..\..")
$dist = Join-Path $root "dist"
New-Item -ItemType Directory -Force -Path $dist | Out-Null

$version = if ($env:APP_VERSION) { $env:APP_VERSION } else { "0.1.0" }
$url = if ($env:INSTALLER_URL) {
  $env:INSTALLER_URL
} else {
  "https://github.com/walladanger/agent-link-companion/releases/download/v$version/AgentLinkCompanion-$version-unsigned-setup.exe"
}
$signature = if ($env:UPDATER_SIGNATURE) { $env:UPDATER_SIGNATURE } else { "" }
$pubDate = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")

$template = Get-Content (Join-Path $PSScriptRoot "latest.json.template") -Raw
$filled = $template.Replace("__VERSION__", $version).Replace("__PUB_DATE__", $pubDate).Replace("__URL__", $url)
if ($signature) {
  $filled = $filled.Replace('"signature": ""', ('"signature": "' + $signature + '"'))
}
$out = Join-Path $dist "latest.json"
Set-Content -Path $out -Value $filled -Encoding utf8

if (-not $signature) {
  $warning = Join-Path $dist "UPDATER-DO-NOT-PUBLISH.txt"
  @"
This latest.json has an empty signature.
The tray must refuse it.
Do not attach it to a GitHub Release and do not point the updater endpoint at it.
Unsigned installers are manual downloads only.
"@ | Set-Content -Path $warning -Encoding utf8
}
Write-Information "wrote $out" -InformationAction Continue
