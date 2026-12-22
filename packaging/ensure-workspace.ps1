# The workspace manifest must load from a clean checkout.
#
# Historically this script created an `apps/tray/src-tauri` placeholder because
# the root Cargo.toml listed it as a member. The member is gone, so this now
# verifies the manifest instead of writing anything: a failing check means the
# workspace itself regressed and the release must not continue.

$ErrorActionPreference = "Stop"
$root = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $root
try {
  cargo metadata --format-version 1 --no-deps | Out-Null
  if ($LASTEXITCODE -ne 0) {
    throw "cargo metadata failed: the workspace manifest does not load from a clean checkout"
  }
  $members = (Get-Content (Join-Path $root "Cargo.toml") -Raw)
  if ($members -match "apps/tray") {
    throw "Cargo.toml still lists apps/tray as a member; that crate is not tracked"
  }
  Write-Information "workspace manifest loads without a placeholder" -InformationAction Continue
}
finally {
  Pop-Location
}
