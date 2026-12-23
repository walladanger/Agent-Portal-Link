# Copy the winget templates into dist/winget and fill version, URL, and SHA-256.
# Does not open a winget-pkgs pull request.

$ErrorActionPreference = "Stop"
$root = Resolve-Path (Join-Path $PSScriptRoot "..\..")
$dist = Join-Path $root "dist"
$outDir = Join-Path $dist "winget"
New-Item -ItemType Directory -Force -Path $outDir | Out-Null

$version = if ($env:APP_VERSION) { $env:APP_VERSION } else { "0.1.0" }
$installerName = "AgentLinkCompanion-$version-unsigned-setup.exe"
$installer = Join-Path $dist $installerName
if (-not (Test-Path $installer)) {
  $found = Get-ChildItem $dist -Filter *.exe -File -ErrorAction SilentlyContinue | Select-Object -First 1
  if (-not $found) {
    throw "no installer exe in $dist"
  }
  $installer = $found.FullName
  $installerName = $found.Name
}

$hash = (Get-FileHash -Algorithm SHA256 $installer).Hash.ToLowerInvariant()
$url = if ($env:INSTALLER_URL) {
  $env:INSTALLER_URL
} else {
  "https://github.com/walladanger/agent-link-companion/releases/download/v$version/$installerName"
}

Get-ChildItem $PSScriptRoot -Filter *.yaml | ForEach-Object {
  $text = Get-Content $_.FullName -Raw
  $text = $text.Replace("__VERSION__", $version).Replace("__URL__", $url).Replace("__SHA256__", $hash)
  Set-Content -Path (Join-Path $outDir $_.Name) -Value $text -Encoding utf8
}

$sum = Join-Path $dist "SHA256SUMS.txt"
"$hash  $installerName" | Set-Content -Path $sum -Encoding utf8
Write-Information "sha256 $hash" -InformationAction Continue
Write-Information "wrote $outDir" -InformationAction Continue
