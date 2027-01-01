#!/bin/sh
# Chaos Control command-line installer.
#
# Downloads the newest published release tarball for this machine, verifies
# its SHA-256 checksum, and installs the `chaos-control` binary.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/hxmbl/chaos-control/main/scripts/install.sh | sh
#   curl -fsSL .../install.sh | sh -s -- --version 0.1.0 --dir ~/bin
#
# Options:
#   --version <v>   Install a specific release (leading v optional).
#   --dir <path>    Install directory (default: ~/.local/bin, or /usr/local/bin as root).
#   --skip-checksum Do not verify SHA-256SUMS.txt (not recommended).
#   --dry-run       Print the resolved URLs and install directory, then exit.
#   -h, --help      Show this help.
#
# Environment:
#   VERSION, INSTALL_DIR  Same as the matching flags.
#   CC_DOWNLOAD_BASE      Override the release download base (mirrors/testing).
#   GH_TOKEN/GITHUB_TOKEN Optional token; only needed to fetch draft releases.
#
# The macOS .app/.dmg is a separate download on the release page:
#   https://github.com/hxmbl/chaos-control/releases

set -eu

REPO="hxmbl/chaos-control"
VERSION="${VERSION:-}"
INSTALL_DIR="${INSTALL_DIR:-}"
SKIP_CHECKSUM=0
DRY_RUN=0

usage() {
  sed -n '2,24p' "$0"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      [ $# -ge 2 ] || { echo "error: --version needs a value" >&2; exit 2; }
      VERSION="$2"; shift 2 ;;
    --version=*) VERSION="${1#--version=}"; shift ;;
    --dir)
      [ $# -ge 2 ] || { echo "error: --dir needs a value" >&2; exit 2; }
      INSTALL_DIR="$2"; shift 2 ;;
    --dir=*) INSTALL_DIR="${1#--dir=}"; shift ;;
    --skip-checksum) SKIP_CHECKSUM=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "error: unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

log() { printf '==> %s\n' "$1"; }
die() { printf 'error: %s\n' "$1" >&2; exit 1; }

# --- platform ---------------------------------------------------------------

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Darwin)
    case "$arch" in
      arm64|aarch64|x86_64) asset_platform="macos-universal" ;;
      *) die "unsupported macOS architecture: $arch" ;;
    esac
    ;;
  Linux)
    case "$arch" in
      x86_64|amd64) asset_platform="linux-x86_64" ;;
      aarch64|arm64) die "no Linux arm64 build is published yet; build from source (see README)" ;;
      *) die "unsupported Linux architecture: $arch" ;;
    esac
    ;;
  *)
    die "unsupported operating system: $os. Build from source: https://github.com/$REPO#build-from-source"
    ;;
esac

# Optional auth header (lets the same script fetch draft releases in CI).
auth_header=""
token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
if [ -n "$token" ]; then
  auth_header="Authorization: Bearer $token"
fi

api_get() {
  if [ -n "$auth_header" ]; then
    curl -fsSL -H "$auth_header" -H "Accept: application/vnd.github+json" "$1"
  else
    curl -fsSL -H "Accept: application/vnd.github+json" "$1"
  fi
}

download() {
  if [ -n "$auth_header" ]; then
    curl -fsSL --retry 2 -H "$auth_header" -o "$2" "$1"
  else
    curl -fsSL --retry 2 -o "$2" "$1"
  fi
}

# --- resolve release --------------------------------------------------------

if [ -z "$VERSION" ]; then
  log "Resolving the newest published release..."
  releases_json="$(api_get "https://api.github.com/repos/$REPO/releases?per_page=1")"
  tag="$(printf '%s' "$releases_json" \
    | grep -o '"tag_name"[[:space:]]*:[[:space:]]*"[^"]*"' \
    | head -1 | sed 's/.*"\([^"]*\)"[[:space:]]*$/\1/')"
  [ -n "$tag" ] || die "no published release found. Pass --version <tag>, or see https://github.com/$REPO/releases"
else
  case "$VERSION" in
    v*) tag="$VERSION" ;;
    *)  tag="v$VERSION" ;;
  esac
fi

version="${tag#v}"
# Release workflow turns SemVer build metadata '+' into '-' in file names.
file_version="$(printf '%s' "$version" | tr '+' '-')"
asset="chaos-control-${file_version}-${asset_platform}.tar.gz"
download_base="${CC_DOWNLOAD_BASE:-https://github.com/$REPO/releases/download}"
base_url="$download_base/$tag"
asset_url="$base_url/$asset"
sums_url="$base_url/SHA256SUMS.txt"

if [ -z "$INSTALL_DIR" ]; then
  if [ "$(id -u)" = "0" ]; then
    INSTALL_DIR="/usr/local/bin"
  else
    INSTALL_DIR="$HOME/.local/bin"
  fi
fi

printf 'Release:  %s\nAsset:    %s\nInstall:  %s\n' "$tag" "$asset" "$INSTALL_DIR"

if [ "$DRY_RUN" = 1 ]; then
  printf 'URL:       %s\nChecksums: %s\n' "$asset_url" "$sums_url"
  exit 0
fi

command -v curl >/dev/null 2>&1 || die "curl is required"
command -v tar  >/dev/null 2>&1 || die "tar is required"

workdir="$(mktemp -d "${TMPDIR:-/tmp}/chaos-control-install.XXXXXX")"
trap 'rm -rf "$workdir"' EXIT INT TERM

# --- download + verify ------------------------------------------------------

log "Downloading $asset"
download "$asset_url" "$workdir/$asset"

if [ "$SKIP_CHECKSUM" != 1 ]; then
  log "Verifying checksum"
  download "$sums_url" "$workdir/SHA256SUMS.txt"
  # SHA256SUMS.txt lines are "<hash>  <basename>".
  awk -v f="$asset" '$2 == f { print; exit }' "$workdir/SHA256SUMS.txt" > "$workdir/check"
  if [ ! -s "$workdir/check" ]; then
    die "no checksum entry for $asset in SHA256SUMS.txt (refusing to install; use --skip-checksum to override)"
  fi
  case "$os" in
    Darwin) ( cd "$workdir" && shasum -a 256 -c check >/dev/null ) || die "checksum mismatch" ;;
    Linux)  ( cd "$workdir" && sha256sum -c check >/dev/null ) || die "checksum mismatch" ;;
  esac
fi

# --- extract + install ------------------------------------------------------

log "Extracting"
tar -xzf "$workdir/$asset" -C "$workdir"

binary="$workdir/chaos-control-${file_version}-${asset_platform}/chaos-control"
if [ ! -f "$binary" ]; then
  binary="$(find "$workdir" -type f -name chaos-control | head -1)"
fi
[ -n "$binary" ] && [ -f "$binary" ] || die "chaos-control binary not found in $asset"

if ! mkdir -p "$INSTALL_DIR" 2>/dev/null || [ ! -w "$INSTALL_DIR" ]; then
  die "cannot write to $INSTALL_DIR. Re-run with --dir <writable path>, or use sudo."
fi

install -m 0755 "$binary" "$INSTALL_DIR/chaos-control"

# Tarball-extracted binaries normally carry no quarantine xattr; clear it
# best-effort for the case where the archive itself was quarantined.
if [ "$os" = "Darwin" ]; then
  xattr -d com.apple.quarantine "$INSTALL_DIR/chaos-control" 2>/dev/null || true
fi

case ":$PATH:" in
  *":$INSTALL_DIR:"*) on_path=1 ;;
  *) on_path=0 ;;
esac

cat <<EOF

Installed chaos-control ($tag) to $INSTALL_DIR/chaos-control
EOF

if [ "$on_path" != 1 ]; then
  cat <<EOF

$INSTALL_DIR is not on your PATH. Add it to your shell profile, e.g.:

  export PATH="$INSTALL_DIR:\$PATH"
EOF
fi

cat <<'EOF'

Next steps:
  cd ~/your-project          # a git repository
  chaos-control init         # checks prerequisites and opens the app

You need at least one coding-agent harness installed and signed in
(Claude Code, Codex, OpenCode, Mistral Vibe, Copilot CLI, Cursor,
Gemini CLI, Devin or fx). In the app: Agent Status -> Add a model,
then say hello and @mention an agent in #main.
EOF

if [ "$os" = "Linux" ]; then
  cat <<'EOF'

Linux note: the app needs GPUI runtime libraries (Vulkan, X11/Wayland,
xkbcommon, fontconfig). See the README "Build from source" section for
the apt package list.
EOF
fi
