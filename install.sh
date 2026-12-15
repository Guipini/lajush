#!/bin/sh
# lajush one-line installer for Linux (x86_64).
#
#   curl -fsSL https://raw.githubusercontent.com/UntaDotMy/lajush/dev/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/UntaDotMy/lajush/dev/install.sh | sh -s -- update
#   curl -fsSL https://raw.githubusercontent.com/UntaDotMy/lajush/dev/install.sh | sh -s -- uninstall
#
# The downloaded program is verified against the release's SHA256SUMS before
# anything is installed; a missing or mismatching checksum aborts the install
# and leaves any existing install untouched (fail-closed).
#
# Environment:
#   LAJUSH_PREFIX               install prefix (default: ~/.local)
#   LAJUSH_VERSION              release tag to install, e.g. v0.0.10
#                               (default: the latest stable release)
#   LAJUSH_NO_CLIENT_INSTALL=1  install the program only; do not run
#                               `lajush install` (agent-client setup)
#   LAJUSH_NO_PATH=1            do not add <prefix>/bin to shell startup files
#   LAJUSH_FORCE_DOWNLOAD=1     update by downloading, not via `lajush update`
#   LAJUSH_RELEASE_BASE_URL     download base URL override (mirror/testing);
#                               must be https:// or file://
#
# macOS is not supported: there is no macOS release asset. This script
# refuses to install on macOS instead of guessing.
set -eu

MODE="${1:-${LAJUSH_MODE:-install}}"
PREFIX="${LAJUSH_PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
LIB_DIR="$PREFIX/lib/lajush"
PROGRAM="$BIN_DIR/lajush"
ASSET="lajush-linux-x86_64"
MARKER_BEGIN="# >>> lajush >>>"
MARKER_END="# <<< lajush <<<"

say() { printf '%s\n' "$*"; }
die() { printf 'lajush installer: %s\n' "$*" >&2; exit 1; }

remove_path_markers() {
    for rc in "$HOME/.bashrc" "$HOME/.zshrc" "$HOME/.profile"; do
        [ -f "$rc" ] || continue
        grep -qF "$MARKER_BEGIN" "$rc" 2>/dev/null || continue
        tmp="$rc.lajush-tmp.$$"
        awk -v b="$MARKER_BEGIN" -v e="$MARKER_END" '
            $0 == b { skip = 1; next }
            $0 == e { skip = 0; next }
            !skip { print }
        ' "$rc" > "$tmp" && mv "$tmp" "$rc"
    done
}

add_path_marker() {
    [ "${LAJUSH_NO_PATH:-}" = "1" ] && return 0
    case ":$PATH:" in
        *":$BIN_DIR:"*) return 0 ;;
    esac
    found=0
    for rc in "$HOME/.bashrc" "$HOME/.zshrc" "$HOME/.profile"; do
        [ -f "$rc" ] || continue
        found=1
        grep -qF "$MARKER_BEGIN" "$rc" 2>/dev/null && continue
        {
            printf '%s\n' "$MARKER_BEGIN"
            printf 'export PATH="%s:$PATH"\n' "$BIN_DIR"
            printf '%s\n' "$MARKER_END"
        } >> "$rc"
    done
    if [ "$found" = "0" ]; then
        {
            printf '%s\n' "$MARKER_BEGIN"
            printf 'export PATH="%s:$PATH"\n' "$BIN_DIR"
            printf '%s\n' "$MARKER_END"
        } >> "$HOME/.profile"
    fi
    say "Added $BIN_DIR to PATH in your shell startup file(s); open a new terminal to use it."
}

# A bash/sh copy beside the launcher belongs to lajush only when it is
# byte-identical to the launcher or to a versioned binary. Anything else is
# the user's own file and is left alone.
is_lajush_copy() {
    candidate="$1"
    [ -f "$candidate" ] || return 1
    if [ -L "$candidate" ]; then
        target=$(readlink "$candidate" 2>/dev/null || true)
        case "$target" in
            "$PROGRAM"|*/lib/lajush/*/lajush|lajush) return 0 ;;
            *) return 1 ;;
        esac
    fi
    if [ -f "$PROGRAM" ] && cmp -s "$candidate" "$PROGRAM"; then
        return 0
    fi
    for versioned in "$LIB_DIR"/*/lajush; do
        [ -f "$versioned" ] || continue
        cmp -s "$candidate" "$versioned" && return 0
    done
    return 1
}

uninstall() {
    if [ -x "$PROGRAM" ] && [ "${LAJUSH_NO_CLIENT_INSTALL:-}" != "1" ]; then
        "$PROGRAM" uninstall || \
            say "warning: 'lajush uninstall' (agent-client entries) did not finish cleanly; removing files anyway."
    fi
    for copy in "$BIN_DIR/bash" "$BIN_DIR/sh"; do
        if is_lajush_copy "$copy"; then
            rm -f "$copy"
        elif [ -e "$copy" ]; then
            say "Left $copy in place: it is not a lajush copy."
        fi
    done
    rm -f "$PROGRAM" "$BIN_DIR/.lajush.tmp."* 2>/dev/null || true
    rm -rf "$LIB_DIR"
    rmdir "$PREFIX/lib" 2>/dev/null || true
    rmdir "$BIN_DIR" 2>/dev/null || true
    remove_path_markers
    output_dir="${TMPDIR:-/tmp}/lajush-output"
    [ "$(basename "$output_dir")" = "lajush-output" ] && rm -rf "$output_dir"
    remaining=""
    for path in "$PROGRAM" "$LIB_DIR"; do
        [ -e "$path" ] && remaining="$remaining $path"
    done
    if [ -n "$remaining" ]; then
        die "uninstall incomplete, still present:$remaining"
    fi
    say "lajush uninstalled. No lajush program, version directory, PATH entry or temporary output remains."
    say "Restart your agent clients so they drop the lajush MCP server."
}

download() {
    # download <url> <destination>
    case "$1" in
        https://*) curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1" ;;
        file://*)  curl -fsSL -o "$2" "$1" ;;
        *) die "refusing non-HTTPS download URL: $1" ;;
    esac
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die "no sha256sum or shasum found; cannot verify the download"
    fi
}

install_from_release() {
    command -v curl >/dev/null 2>&1 || die "curl is required"
    if [ -n "${LAJUSH_RELEASE_BASE_URL:-}" ]; then
        base="${LAJUSH_RELEASE_BASE_URL%/}"
    elif [ -n "${LAJUSH_VERSION:-}" ]; then
        case "$LAJUSH_VERSION" in
            v[0-9]*.[0-9]*.[0-9]*) ;;
            *) die "LAJUSH_VERSION must look like v0.0.10, got: $LAJUSH_VERSION" ;;
        esac
        base="https://github.com/UntaDotMy/lajush/releases/download/$LAJUSH_VERSION"
    else
        base="https://github.com/UntaDotMy/lajush/releases/latest/download"
    fi

    tmp_dir=$(mktemp -d)
    trap 'rm -rf "$tmp_dir"' EXIT INT TERM

    say "Downloading $ASSET and SHA256SUMS from $base"
    download "$base/SHA256SUMS" "$tmp_dir/SHA256SUMS" || \
        die "could not download SHA256SUMS; nothing installed"
    download "$base/$ASSET" "$tmp_dir/$ASSET" || \
        die "could not download $ASSET; nothing installed"

    expected=$(awk -v asset="$ASSET" '
        $2 == asset || $2 == "*" asset { print $1; count++ }
        END { if (count != 1) exit 1 }
    ' "$tmp_dir/SHA256SUMS") || \
        die "SHA256SUMS does not list $ASSET exactly once; nothing installed"
    case "$expected" in
        *[!0-9a-fA-F]*|"") die "SHA256SUMS entry for $ASSET is not a SHA-256 hash; nothing installed" ;;
    esac
    [ "${#expected}" = "64" ] || die "SHA256SUMS entry for $ASSET is not 64 hex digits; nothing installed"

    actual=$(sha256_of "$tmp_dir/$ASSET")
    if [ "$(printf '%s' "$actual" | tr 'A-F' 'a-f')" != "$(printf '%s' "$expected" | tr 'A-F' 'a-f')" ]; then
        die "SHA-256 mismatch for $ASSET (expected $expected, got $actual); nothing installed"
    fi
    say "SHA-256 verified."

    chmod +x "$tmp_dir/$ASSET"
    version_line=$("$tmp_dir/$ASSET" --version 2>/dev/null) || \
        die "downloaded program does not run (--version failed); nothing installed"
    case "$version_line" in
        lajush\ *) ;;
        *) die "downloaded program is not lajush (--version said: $version_line); nothing installed" ;;
    esac

    mkdir -p "$BIN_DIR"
    staged="$BIN_DIR/.lajush.tmp.$$"
    cp "$tmp_dir/$ASSET" "$staged"
    chmod +x "$staged"
    mv -f "$staged" "$PROGRAM"
    say "Installed $version_line to $PROGRAM"

    add_path_marker

    if [ "${LAJUSH_NO_CLIENT_INSTALL:-}" != "1" ]; then
        say "Setting up agent clients (lajush install)..."
        "$PROGRAM" install
        say "Restart your agent clients to pick up lajush."
    fi
}

case "$MODE" in
    install|update|uninstall) ;;
    *) die "unknown mode '$MODE' (use install, update or uninstall)" ;;
esac

if [ "$MODE" = "uninstall" ]; then
    uninstall
    exit 0
fi

os=$(uname -s)
arch=$(uname -m)
if [ "$os" = "Darwin" ]; then
    die "macOS is not supported: lajush has no macOS release asset (Windows x64 and Linux x86_64 only). Nothing installed."
fi
[ "$os" = "Linux" ] || die "unsupported operating system: $os (Linux x86_64 only; on Windows use install.ps1)"
case "$arch" in
    x86_64|amd64) ;;
    *) die "unsupported architecture: $arch (Linux x86_64 only)" ;;
esac

if [ "$MODE" = "update" ] && [ -x "$PROGRAM" ] && [ "${LAJUSH_FORCE_DOWNLOAD:-}" != "1" ]; then
    say "Updating with the installed program (lajush update)..."
    if "$PROGRAM" update; then
        say "Update done. Restart your agent clients if they were running."
        exit 0
    fi
    say "lajush update did not complete; falling back to a verified download."
fi

install_from_release
