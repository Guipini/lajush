#!/bin/sh

set -eu

MODE="${1:-${LAJUSH_MODE:-install}}"
PREFIX="${LAJUSH_PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
LIB_DIR="$PREFIX/lib/lajush"
PROGRAM="$BIN_DIR/lajush"
ASSET=""
EXPECTED_ELF=""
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

# @param $1 - download URL.
# @param $2 - destination path.
download() {
    case "$1" in
        https://*)
            download_started=$(date +%s)
            download_stagnant=0
            download_attempt=0
            while [ "$download_attempt" -lt 100 ]; do
                download_attempt=$((download_attempt + 1))
                download_remaining=$((1800 - ($(date +%s) - download_started)))
                [ "$download_remaining" -le 0 ] && return 1
                download_before=0
                [ -f "$2" ] && download_before=$(wc -c < "$2")
                if curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 --connect-timeout 30 --speed-limit 102400 --speed-time 10 --max-time "$download_remaining" --continue-at - -o "$2" "$1"; then
                    return 0
                fi
                download_after=0
                [ -f "$2" ] && download_after=$(wc -c < "$2")
                if [ "$download_after" -gt "$download_before" ]; then
                    download_stagnant=0
                else
                    download_stagnant=$((download_stagnant + 1))
                    [ "$download_stagnant" -ge 6 ] && return 1
                fi
                sleep 1
            done
            return 1
            ;;
        file://*)  curl -fsSL --proto '=file' --proto-redir '=file' -o "$2" "$1" ;;
        *) die "refusing non-HTTPS download URL: $1" ;;
    esac
}

# @param $1 - program path.
elf_machine() { od -An -tu1 -j 18 -N 2 "$1" 2>/dev/null | tr -d ' \n'; }

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die "no sha256sum or shasum found; cannot verify the download"
    fi
}

# @param $1 - downloaded program, verified fail-closed within 120 seconds.
verify_attestation() {
    command -v gh >/dev/null 2>&1 || \
        die "GitHub CLI (gh) is required to verify build provenance; install gh and sign in (gh auth login), then retry; nothing installed"
    gh attestation verify "$1" -R UntaDotMy/lajush \
        --signer-workflow UntaDotMy/lajush/.github/workflows/release.yml \
        --predicate-type https://slsa.dev/provenance/v1 &
    gh_pid=$!
    gh_waited=0
    while kill -0 "$gh_pid" 2>/dev/null; do
        if [ "$gh_waited" -ge 120 ]; then
            pkill -TERM -P "$gh_pid" 2>/dev/null || true
            kill "$gh_pid" 2>/dev/null || true
            wait "$gh_pid" 2>/dev/null || true
            die "build provenance attestation verification for $ASSET did not finish within 120 seconds; nothing installed"
        fi
        sleep 1
        gh_waited=$((gh_waited + 1))
    done
    wait "$gh_pid" || \
        die "build provenance attestation verification failed for $ASSET; nothing installed"
}

install_from_release() {
    command -v curl >/dev/null 2>&1 || die "curl is required"
    if [ -n "${LAJUSH_RELEASE_BASE_URL:-}" ]; then
        base="${LAJUSH_RELEASE_BASE_URL%/}"
    elif [ -n "${LAJUSH_VERSION:-}" ]; then
        case "$LAJUSH_VERSION" in
            *[!A-Za-z0-9.-]*)
                die "LAJUSH_VERSION must look like v0.0.10, got: $LAJUSH_VERSION" ;;
        esac
        printf '%s' "$LAJUSH_VERSION" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+(-(alpha|beta)\.[0-9]+)?$' || \
            die "LAJUSH_VERSION must look like v0.0.10, got: $LAJUSH_VERSION"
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
    [ "$(elf_machine "$tmp_dir/$ASSET")" = "$EXPECTED_ELF" ] || \
        die "downloaded program is not native $arch; nothing installed"

    verify_attestation "$tmp_dir/$ASSET"
    say "Build provenance attestation verified."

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
    die "macOS is not supported: lajush has no macOS release asset (Windows x64/arm64 and Linux x86_64/aarch64 only). Nothing installed."
fi
[ "$os" = "Linux" ] || die "unsupported operating system: $os (Linux x86_64/aarch64 only; on Windows use install.ps1)"
case "$arch" in
    x86_64|amd64) ASSET="lajush-linux-x86_64"; EXPECTED_ELF="620" ;;
    aarch64|arm64) ASSET="lajush-linux-aarch64"; EXPECTED_ELF="1830" ;;
    *) die "unsupported architecture: $arch (Linux x86_64/aarch64 only); nothing installed" ;;
esac

if [ "$MODE" = "update" ] && [ -x "$PROGRAM" ] && [ "${LAJUSH_FORCE_DOWNLOAD:-}" != "1" ]; then
    if [ "$(elf_machine "$PROGRAM")" = "$EXPECTED_ELF" ]; then
        say "Updating with the installed program (lajush update)..."
        if "$PROGRAM" update; then
            say "Update done. Restart your agent clients if they were running."
            exit 0
        fi
        say "lajush update did not complete; falling back to a verified download."
    else
        say "Installed program is not native $arch; downloading the native release instead."
    fi
fi

install_from_release
