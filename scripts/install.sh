#!/bin/sh
# Traceway AI SRE Agent installer (Linux and macOS).
#
#   curl -fsSL https://raw.githubusercontent.com/tracewayapp/traceway-ai-sre-agent/main/scripts/install.sh | sh
#
# Downloads the prebuilt binary of the latest GitHub release, checks its
# sha256 and puts it in ~/.local/bin. No root needed: the agent runs as you,
# with your own git, gh and coding tool logins.
#
# Where no prebuilt binary exists for this machine, it builds from source
# with cargo instead.
#
# Optional environment variables:
#   TRACEWAY_SRE_VERSION       Release tag to install, like v0.0.1 (default: latest)
#   TRACEWAY_SRE_INSTALL_DIR   Where the binary goes (default: ~/.local/bin)
#   TRACEWAY_SRE_FROM_SOURCE   Set to 1 to build with cargo and skip the download
#   TRACEWAY_SRE_RELEASES_URL  Base URL that holds <version>/<archive>, in place
#                              of GitHub Releases. Accepts file:// for offline
#                              installs and tests.

set -eu

REPO="tracewayapp/traceway-ai-sre-agent"
BIN="traceway-sre-agent"
VERSION="${TRACEWAY_SRE_VERSION:-latest}"
INSTALL_DIR="${TRACEWAY_SRE_INSTALL_DIR:-${HOME}/.local/bin}"
FROM_SOURCE="${TRACEWAY_SRE_FROM_SOURCE:-}"

err() { printf 'traceway-sre-install: error: %s\n' "$*" >&2; exit 1; }
log() { printf 'traceway-sre-install: %s\n' "$*"; }
have() { command -v "$1" >/dev/null 2>&1; }

case "$(uname -s)" in
  Linux)  OS="linux" ;;
  Darwin) OS="darwin" ;;
  *) err "unsupported OS: $(uname -s) (Linux and macOS only)" ;;
esac
case "$(uname -m)" in
  x86_64|amd64)  ARCH="x86_64" ;;
  arm64|aarch64) ARCH="aarch64" ;;
  *) err "unsupported CPU: $(uname -m)" ;;
esac
if [ "$OS" = "linux" ]; then
  # Static musl builds, so one binary runs on every distribution.
  TARGET="${ARCH}-unknown-linux-musl"
else
  TARGET="${ARCH}-apple-darwin"
fi

ARCHIVE="${BIN}-${TARGET}.tar.gz"
if [ -n "${TRACEWAY_SRE_RELEASES_URL:-}" ]; then
  BASE="${TRACEWAY_SRE_RELEASES_URL%/}/${VERSION}"
elif [ "$VERSION" = "latest" ]; then
  BASE="https://github.com/${REPO}/releases/latest/download"
else
  BASE="https://github.com/${REPO}/releases/download/${VERSION}"
fi

TMP="$(mktemp -d)"
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT INT TERM

sha256() {
  if have sha256sum; then
    sha256sum "$1" | awk '{print $1}'
  elif have shasum; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    err "no sha256sum or shasum on this machine, so the download cannot be verified"
  fi
}

# Leaves the binary at $TMP/$BIN. Returns 1 when there is nothing to download
# for this machine. A download that does exist and fails its checksum is fatal.
download() {
  have curl || err "curl is required"
  have tar || err "tar is required"
  log "downloading ${BASE}/${ARCHIVE}"
  if ! curl -fsSL -o "${TMP}/${ARCHIVE}" "${BASE}/${ARCHIVE}"; then
    return 1
  fi
  curl -fsSL -o "${TMP}/checksums.txt" "${BASE}/checksums.txt" \
    || err "the release has no checksums.txt, refusing to install an unverified binary"
  expected="$(awk -v f="$ARCHIVE" '$2==f || $2=="*"f {print $1}' "${TMP}/checksums.txt")"
  [ -n "$expected" ] || err "checksums.txt has no entry for ${ARCHIVE}"
  actual="$(sha256 "${TMP}/${ARCHIVE}")"
  [ "$expected" = "$actual" ] \
    || err "checksum mismatch for ${ARCHIVE} (expected ${expected}, got ${actual})"
  log "sha256 verified"
  tar -xzf "${TMP}/${ARCHIVE}" -C "$TMP"
  # Archive layout: traceway-sre-agent-<target>/traceway-sre-agent
  [ -f "${TMP}/${BIN}-${TARGET}/${BIN}" ] || err "the archive holds no ${BIN} binary"
  mv "${TMP}/${BIN}-${TARGET}/${BIN}" "${TMP}/${BIN}"
}

# Leaves the binary at $TMP/$BIN, built from the same tag or from main.
build_from_source() {
  have cargo || err "cargo is not installed, so the agent cannot be built from source either.
Install Rust from https://rustup.rs and run this again, or pick a release from
https://github.com/${REPO}/releases with TRACEWAY_SRE_VERSION=vX.Y.Z."
  have cc || have gcc || have clang || err "building from source needs a C compiler (cc, gcc or clang)"
  log "building from source with cargo, this takes a few minutes"
  if [ "$VERSION" = "latest" ]; then
    cargo install --locked --git "https://github.com/${REPO}" --root "${TMP}/cargo" "$BIN"
  else
    cargo install --locked --git "https://github.com/${REPO}" --tag "$VERSION" --root "${TMP}/cargo" "$BIN"
  fi
  mv "${TMP}/cargo/bin/${BIN}" "${TMP}/${BIN}"
}

log "installing ${BIN} (${VERSION}) for ${TARGET}"
if [ -n "$FROM_SOURCE" ] && [ "$FROM_SOURCE" != "0" ]; then
  build_from_source
elif ! download; then
  log "no prebuilt binary for ${TARGET} at ${BASE}"
  build_from_source
fi

mkdir -p "$INSTALL_DIR"
# Replace by rename, so a running agent keeps its old file until it restarts.
cp "${TMP}/${BIN}" "${INSTALL_DIR}/.${BIN}.new"
chmod 0755 "${INSTALL_DIR}/.${BIN}.new"
mv -f "${INSTALL_DIR}/.${BIN}.new" "${INSTALL_DIR}/${BIN}"

INSTALLED="$("${INSTALL_DIR}/${BIN}" --version 2>/dev/null || true)"
[ -n "$INSTALLED" ] || err "${INSTALL_DIR}/${BIN} was installed but does not run on this machine"
log "installed ${INSTALLED} to ${INSTALL_DIR}/${BIN}"

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *) log "note: ${INSTALL_DIR} is not on your PATH. Add it: export PATH=\"${INSTALL_DIR}:\$PATH\"" ;;
esac

# The agent drives other tools. Say which ones are still missing.
missing=""
for tool in git gh traceway; do
  have "$tool" || missing="${missing} ${tool}"
done
if ! have claude && ! have codex; then
  missing="${missing} claude-or-codex"
fi
if [ -n "$missing" ]; then
  log "still needed on this machine:${missing}"
  log "see https://github.com/${REPO}#requirements"
fi

cat <<EOF

Next steps for a new install:
  1. mkdir -p ~/.config/traceway-sre-agent
     curl -fsSL https://raw.githubusercontent.com/${REPO}/main/config.example.yaml \\
       -o ~/.config/traceway-sre-agent/config.yaml
     Then edit that file.
  2. ${BIN} config          shows which config file is used
  3. ${BIN} --check         tests this machine's setup
  4. ${BIN} service install

"${BIN} help" lists every command.

After an update by hand, run "${BIN} service install" again so the running
service restarts on the new binary. From then on the service updates itself,
unless runtime.auto_update is false in the config.
EOF
