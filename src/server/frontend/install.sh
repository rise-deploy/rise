#!/bin/sh
# Installs the Rise CLI matching the Rise server that served this script.
# The server fills in the three values below.
#
#   curl -fsSL <rise>/cli/install.sh | sh
#
# RISE_INSTALL_DIR picks the directory (default: ~/.local/bin).
set -eu

RISE_URL=__RISE_URL__
VERSION=__VERSION__
# Targets the server has a binary for; others install from the GitHub release.
SERVED=__TARGETS__

INSTALL_DIR="${RISE_INSTALL_DIR:-$HOME/.local/bin}"

fail() {
    echo "rise install: $*" >&2
    exit 1
}

fetch() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO- "$1"
    else
        fail "needs curl or wget"
    fi
}

case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "unsupported architecture $(uname -m)" ;;
esac
case "$(uname -s)" in
    Linux) served="$arch-unknown-linux-musl" released="$arch-unknown-linux-gnu" ;;
    Darwin) served="$arch-apple-darwin" released="$arch-apple-darwin" ;;
    *) fail "unsupported OS $(uname -s): see $RISE_URL/docs/user-guide/getting-started/" ;;
esac

mkdir -p "$INSTALL_DIR"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

case " $SERVED " in
    *" $served "*)
        echo "Downloading rise $VERSION ($served) from $RISE_URL"
        fetch "$RISE_URL/cli/rise-$served.gz" | gunzip >"$work/rise"
        ;;
    *)
        release="https://github.com/rise-deploy/rise/releases/download/v$VERSION/rise-deploy-$released.tar.xz"
        echo "Downloading rise $VERSION ($released) from GitHub"
        fetch "$release" | tar -xJf - -C "$work"
        mv "$work/rise-deploy-$released/rise" "$work/rise" ||
            fail "the release has no rise binary for $released"
        ;;
esac

chmod +x "$work/rise"
mv "$work/rise" "$INSTALL_DIR/rise"
echo "Installed $("$INSTALL_DIR/rise" --version 2>/dev/null || echo rise) to $INSTALL_DIR/rise"
case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *) echo "Add $INSTALL_DIR to your PATH." ;;
esac
echo "Sign in with: rise login --url $RISE_URL"
