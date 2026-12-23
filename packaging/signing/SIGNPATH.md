# SignPath Foundation signing

Status: **pending a public repository**. Do not submit the application yet.

The GitHub repository `walladanger/agent-link-companion` is private. SignPath Foundation's free program signs open-source software only. This file is the route the project will follow once the repo is public. No application has been sent, and nothing here is a commitment from SignPath.

## Why this route

The spec's no-pay rule excludes Azure Artifact Signing (about $9.99 per month), OV certificates, and EV certificates. SignPath Foundation is the free option the spec names. The certificate's publisher is **SignPath Foundation**, not the project's own name. SmartScreen reputation still takes time after the first signed release.

## What has to be true before applying

Checked against SignPath's published conditions (<https://signpath.org/terms.html>). Items marked unverified were not re-confirmed against the live page from this build.

1. The repository is public.
2. The license is OSI-approved. This workspace uses MIT. The spec still has an open question (MIT or Apache-2.0). MIT is the assumption used here.
3. The signed artifacts contain no proprietary parts. Dependencies stay MIT or Apache-2.0 compatible (`packaging/supply-chain/deny.toml`).
4. The project has already published a release. SignPath asks for a prior release so the project is real. Phase 1 can ship an unsigned installer first; the first *signed* release comes after SignPath accepts the project.
5. A signing policy is published. That document is `CODE_SIGNING_POLICY.md` in this directory.
6. The SignPath account holders use MFA. This is a human step for Warwick. It was not verified.
7. SignPath's current intake form, identity check, and GitHub App install. The exact form fields were not re-read for this change.

## What we will submit, later

- Public repo URL.
- OSI license file in the repo root (Foundation's WP-00 owns `LICENSE`).
- Link to `CODE_SIGNING_POLICY.md` (move or copy it to the repo root if SignPath wants a stable URL; this copy is the text).
- A prior GitHub Release with the unsigned NSIS installer from `.github/workflows/release.yml`.
- Confirmation that the project is the Windows companion for Agent Link and that artifacts are built by the public GitHub Actions workflow.

The release workflow must not be changed to upload a private-repo artifact to SignPath. Their signing flow is for the public project.

## After acceptance

1. Install SignPath's GitHub integration on the public repo.
2. Sign the NSIS installer (and the MSI, if that build is kept).
3. Put the Tauri updater minisign signature next to the installer and publish `latest.json` (see `packaging/updater/DESIGN.md`). Authenticode signing and the updater signature are different keys.
4. Open the winget manifest PR only after that signed release. The winget `Publisher` field then has to be `SignPath Foundation` so it matches the Authenticode certificate. The template in `packaging/winget/` still says `Agent Link Companion contributors` because today's builds are unsigned.

## What this branch does instead

`.github/workflows/release.yml` builds an **unsigned** per-user NSIS installer on `windows-latest`. It uploads the installer as a workflow artifact. It does not submit anything to SignPath, and it does not publish `latest.json` as an updater endpoint.
