#!/bin/sh
# The workspace manifest must load from a clean checkout.
#
# This used to create an `apps/tray/src-tauri` placeholder because the root
# Cargo.toml listed it. The member is gone, so this now verifies the manifest
# and writes nothing; a failure means the workspace regressed.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
cargo metadata --format-version 1 --no-deps >/dev/null
if grep -q 'apps/tray' Cargo.toml; then
  echo "Cargo.toml still lists apps/tray as a member; that crate is not tracked" >&2
  exit 1
fi
echo "workspace manifest loads without a placeholder"
