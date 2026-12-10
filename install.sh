#!/usr/bin/env sh
# whytop installer
#
#   curl -fsSL https://raw.githubusercontent.com/Rutytoi220/whytop/main/install.sh | sh
#
# Environment overrides:
#   WHYTOP_REPO         GitHub repo slug (default: Rutytoi220/whytop)
#   WHYTOP_INSTALL_DIR  install directory (default: ~/.local/bin)
#
# Tries the latest static GitHub Release first, then falls back to a source
# build with cargo + git. Linux only (whytop reads /proc).

set -eu

DEFAULT_REPO="Rutytoi220/whytop"
WORKDIR=""
INSTALLED=0

cleanup() {
    if [ -n "$WORKDIR" ] && [ -d "$WORKDIR" ]; then
        rm -rf "$WORKDIR"
    fi
}
trap cleanup 0 1 2 3 15

if [ -z "${HOME:-}" ]; then
    echo "error: HOME is not set; cannot choose an install directory" >&2
    exit 1
fi

INSTALL_DIR="${WHYTOP_INSTALL_DIR:-$HOME/.local/bin}"
case "$INSTALL_DIR" in
    "~") INSTALL_DIR="$HOME" ;;
    "~/"*) INSTALL_DIR="$HOME/${INSTALL_DIR#\~/}" ;;
esac

# ---------------------------------------------------------------------------
# Resolve repository (explicit override, local git remote, or default)
# ---------------------------------------------------------------------------
repo=""
if [ -z "${WHYTOP_REPO:-}" ] && [ -f "$0" ]; then
    script_dir=$(CDPATH= cd "$(dirname "$0")" 2>/dev/null && pwd || true)
    if [ -n "$script_dir" ] && [ -d "$script_dir/.git" ] \
        && command -v git >/dev/null 2>&1; then
        remote=$(git -C "$script_dir" remote get-url origin 2>/dev/null || true)
        case "$remote" in
            git@github.com:*) repo=${remote#git@github.com:} ;;
            ssh://git@github.com/*) repo=${remote#ssh://git@github.com/} ;;
            https://github.com/*) repo=${remote#https://github.com/} ;;
            http://github.com/*) repo=${remote#http://github.com/} ;;
        esac
        repo=${repo%.git}
    fi
fi
REPO="${WHYTOP_REPO:-${repo:-$DEFAULT_REPO}}"
REPO="${REPO%.git}"

if [ -z "$REPO" ]; then
    echo "error: could not determine the GitHub repository; set WHYTOP_REPO=owner/repo" >&2
    exit 1
fi

# ---------------------------------------------------------------------------
# Platform detection
# ---------------------------------------------------------------------------
OS=$(uname -s)
if [ "$OS" != "Linux" ]; then
    echo "error: whytop only supports Linux (detected $OS)." >&2
    echo "       It reads /proc directly, so macOS/BSD/Windows are not supported." >&2
    exit 1
fi

ARCH=$(uname -m)
TARGET=""
case "$ARCH" in
    x86_64|amd64)
        TARGET="x86_64-unknown-linux-musl"
        ;;
    aarch64|arm64)
        TARGET="aarch64-unknown-linux-musl"
        ;;
    *)
        echo "note: no prebuilt whytop artifact for '$ARCH'; will try a source build." >&2
        ;;
esac

TMPBASE="${TMPDIR:-/tmp}"
TMPBASE="${TMPBASE%/}"
[ -n "$TMPBASE" ] || TMPBASE=/tmp
WORKDIR=$(mktemp -d "$TMPBASE/whytop.XXXXXX")

# ---------------------------------------------------------------------------
# Download helper (curl preferred, wget fallback)
# ---------------------------------------------------------------------------
download() {
    url=$1
    dest=$2
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 2 --connect-timeout 15 -o "$dest" "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$dest" "$url"
    else
        return 127
    fi
}

has_downloader() {
    command -v curl >/dev/null 2>&1 || command -v wget >/dev/null 2>&1
}

# ---------------------------------------------------------------------------
# Fast path: prebuilt static GitHub Release binary
# ---------------------------------------------------------------------------
if [ -n "$TARGET" ] && command -v tar >/dev/null 2>&1 && has_downloader; then
    ASSET="whytop-$TARGET.tar.gz"
    URL="https://github.com/$REPO/releases/latest/download/$ASSET"
    ARCHIVE="$WORKDIR/$ASSET"
    echo "Trying prebuilt release: $URL"

    if download "$URL" "$ARCHIVE" && [ -s "$ARCHIVE" ]; then
        SUM_URL="$URL.sha256"
        SUM_FILE="$ARCHIVE.sha256"
        if download "$SUM_URL" "$SUM_FILE" 2>/dev/null && [ -s "$SUM_FILE" ]; then
            if command -v sha256sum >/dev/null 2>&1; then
                EXPECTED=$(cut -d' ' -f1 "$SUM_FILE")
                ACTUAL=$(sha256sum "$ARCHIVE" | cut -d' ' -f1)
                if [ "$EXPECTED" != "$ACTUAL" ]; then
                    echo "error: SHA-256 verification failed for $ASSET" >&2
                    echo "       expected: $EXPECTED" >&2
                    echo "       actual:   $ACTUAL" >&2
                    exit 1
                fi
                echo "SHA-256 verified."
            else
                echo "warning: sha256sum not found; skipping checksum verification" >&2
            fi
        else
            echo "warning: no published .sha256 asset; skipping checksum verification" >&2
        fi

        mkdir -p "$WORKDIR/extract"
        if tar -xzf "$ARCHIVE" -C "$WORKDIR/extract"; then
            BIN=$(find "$WORKDIR/extract" -type f -name whytop 2>/dev/null | head -n 1)
            if [ -n "$BIN" ] && [ -f "$BIN" ]; then
                mkdir -p "$INSTALL_DIR"
                cp "$BIN" "$INSTALL_DIR/whytop"
                chmod 755 "$INSTALL_DIR/whytop"
                INSTALLED=1
            fi
        fi
    else
        echo "No prebuilt release asset found; falling back to a source build."
    fi
fi

# ---------------------------------------------------------------------------
# Fallback: build from source
# ---------------------------------------------------------------------------
if [ "$INSTALLED" -eq 0 ]; then
    if ! command -v cargo >/dev/null 2>&1; then
        echo "error: no prebuilt whytop binary is available for this platform," >&2
        echo "       and cargo was not found on PATH." >&2
        echo "" >&2
        echo "Install Rust from https://rustup.rs and re-run this installer, or" >&2
        echo "wait for a release at https://github.com/$REPO/releases." >&2
        exit 1
    fi
    if ! command -v git >/dev/null 2>&1; then
        echo "error: cargo is available but git is not, so the source fallback" >&2
        echo "       cannot clone https://github.com/$REPO.git." >&2
        echo "Install git or wait for a prebuilt release." >&2
        exit 1
    fi

    echo "Building whytop from source: https://github.com/$REPO.git"
    if ! GIT_TERMINAL_PROMPT=0 git clone --depth 1 \
        "https://github.com/$REPO.git" "$WORKDIR/src"; then
        echo "error: failed to clone https://github.com/$REPO.git" >&2
        exit 1
    fi
    if ! (cd "$WORKDIR/src" && cargo build --release); then
        echo "error: cargo build --release failed" >&2
        exit 1
    fi

    SRC_BIN="$WORKDIR/src/target/release/whytop"
    if [ ! -f "$SRC_BIN" ]; then
        echo "error: build finished but $SRC_BIN was not produced" >&2
        exit 1
    fi
    mkdir -p "$INSTALL_DIR"
    cp "$SRC_BIN" "$INSTALL_DIR/whytop"
    chmod 755 "$INSTALL_DIR/whytop"
    INSTALLED=1
fi

# ---------------------------------------------------------------------------
# Verify + PATH hint
# ---------------------------------------------------------------------------
INSTALLED_BIN="$INSTALL_DIR/whytop"
echo ""
echo "Installed whytop to $INSTALLED_BIN"

if ! "$INSTALLED_BIN" --version; then
    echo "error: installed binary failed to run --version" >&2
    exit 1
fi

case ":${PATH:-}:" in
    *":$INSTALL_DIR:"*) ;;
    *)
        echo ""
        echo "$INSTALL_DIR is not in your PATH. Add it with:"
        printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
        echo "Then run: whytop --version"
        ;;
esac
