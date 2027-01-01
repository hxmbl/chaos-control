# Releasing Chaos Control

How builds get from `main` to a downloadable release and the public download
page. For the product-level install story see STRM-1006 (done) and STRM-1121
(the publish/download-page remainder).

## What exists

- `.github/workflows/release.yml` — **draft-only** release builds. Manually
  dispatched with a SemVer `version` input. Builds:
  - macOS universal (`aarch64` + `x86_64`) `.app` bundled into a `.dmg`, plus
    a universal CLI `.tar.gz`;
  - Linux x86_64 CLI `.tar.gz`;
  - `SHA256SUMS.txt` for every artifact.

  It creates or updates a **draft** GitHub release and deliberately never
  publishes it and never creates a git tag. Publishing is a human action.
- `.github/workflows/pages.yml` — deploys `site/` (the download page) to
  GitHub Pages at <https://hxmbl.github.io/chaos-control/>. The page reads the
  newest published release from the GitHub API; drafts are invisible to it.
- `scripts/install.sh` — `curl | sh` CLI installer: resolves the newest
  published release (or `--version`), downloads the right tarball, verifies
  the checksum, and installs to `~/.local/bin` (or `/usr/local/bin` as root).

## Version numbers: keep two places in sync

The release workflow's `version` input names the artifacts and the macOS
`Info.plist`, but the binary's own version comes from
`[workspace.package] version` in `Cargo.toml` (currently `0.0.1`). Before
publishing, bump `Cargo.toml` to the same version (and any crate that pins it)
so the app's reported version, the DMG name and the tag agree. The workflow
validates the input as SemVer 2.0; `+build` metadata is turned into `-` in
file names.

## Cut a release (runbook)

1. **Green `main`.** Confirm the latest CI run on the commit you want
   (`ci.yml`: Format, Clippy, Test, Linux/macOS builds, secrets, minesweep).
2. **Bump the version** in `Cargo.toml` (workspace package) and merge that PR.
3. **Dispatch the draft build:**
   ```sh
   gh workflow run release.yml -f version=0.1.0
   gh run list --workflow=release.yml --limit 1
   ```
   (or Actions → "Release (draft only)" → Run workflow). The run takes a while:
   two macOS release targets plus Linux.
4. **Watch for bit-rot.** The release workflow is not exercised by ordinary
   PR CI. If it fails, fix forward on a branch and re-dispatch; a failed run
   creates no release.
5. **Smoke-test the draft artifacts.** Download the DMG and CLI tarball from
   the draft release:
   - macOS: open the DMG, drag the app to Applications, right-click → Open
     (ad-hoc signed, not notarized); confirm the app launches and the version
     matches. Unpack the CLI tarball and run `chaos-control init --check` in a
     scratch git repo.
   - Linux: unpack, install the GPUI runtime libraries (README "Build from
     source"), run `chaos-control init --check`.
   - Verify checksums: `shasum -a 256 -c SHA256SUMS.txt` (or `sha256sum -c`).
   - Optionally exercise the installer against the draft with a token (drafts
     need auth):
     ```sh
     GH_TOKEN="$(gh auth token)" scripts/install.sh --version 0.1.0 --dry-run
     GH_TOKEN="$(gh auth token)" scripts/install.sh --version 0.1.0
     ```
6. **Write the release notes.** The workflow seeds a body with download and
   first-run instructions; edit it in the draft. Call out breaking changes and
   the unsigned-build caveat.
7. **Publish (human only).** Click **Publish release**. GitHub creates the
   `v<version>` tag on the draft's target commit. Publishing is the gate that
   makes the release visible to anonymous users, the download page and
   `scripts/install.sh` (which resolve the newest *published* release).
8. **Verify the public path:**
   - <https://hxmbl.github.io/chaos-control/> lists the new assets;
   - `curl -fsSL …/scripts/install.sh | sh` installs the published version;
   - the README quick-start commands still match.

## Signing and notarization (not yet done)

Builds are ad-hoc signed (`codesign --sign -`) and **not** notarized, so
first launch requires right-click → Open or clearing the quarantine bit. To
ship a frictionless macOS build you need a Developer ID Application
certificate and an Apple Developer account; store the certificate, password
and notary credentials as repository secrets and extend the macOS job to sign
with `Developer ID Application: …` and run `xcrun notarytool submit --wait`
plus `stapler`. Until then, keep the unsigned instructions in the release
body and on the download page.

## Rollback

- A bad **draft** can simply be deleted; it created no tag.
- A bad **published** release: edit it to a pre-release/draft or delete the
  release, then delete the tag (`git push :refs/tags/v<version>`) if the tag
  itself must go. The download page and installer resolve the newest
  published release, so publishing a fixed patch version restores the path.

## Notes

- The Pages site is a plain static page in `site/`; it has no build step.
- GitHub's `/releases/latest` excludes pre-releases. The page and installer
  instead take the first entry of `/releases?per_page=1`, which includes
  published pre-releases (drafts are never returned to anonymous callers).
