#!/bin/sh
# Install a prebuilt frabhand release for this user. No Cargo or sudo required.
set -eu

fail() { printf 'frabhand: %s\n' "$*" >&2; exit 1; }

main() {
    case "$(uname -s)" in
        Linux) os=linux ;;
        Darwin) os=macos ;;
        *) fail 'Supported systems: Linux and macOS. Use install-frabhand.ps1 on Windows.' ;;
    esac
    case "$(uname -m)" in
        x86_64|amd64) arch=x86_64 ;;
        arm64|aarch64) arch=aarch64 ;;
        *) fail 'Supported processors: x86_64 and ARM64.' ;;
    esac
    if [ "$os" = macos ] && [ "$arch" != aarch64 ]; then
        fail 'Prebuilt macOS releases require Apple Silicon. Run from a native ARM64 shell, not Rosetta.'
    fi
    base=https://github.com/csjune/frabhand/releases
    if [ -n "${FRABHAND_VERSION:-}" ]; then
        case "$FRABHAND_VERSION" in *[!0-9.]*) fail 'Use FRABHAND_VERSION=X.Y.Z.' ;; esac
        printf '%s\n' "$FRABHAND_VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || fail 'Use FRABHAND_VERSION=X.Y.Z.'
        base="$base/download/frabhand-v$FRABHAND_VERSION"
    else
        base="$base/latest/download"
    fi
    asset="frabhand-$os-$arch.tar.gz"
    dir=${FRABHAND_INSTALL_DIR:-"$HOME/.local/bin"}
    command -v curl >/dev/null || fail 'Install curl first.'
    command -v tar >/dev/null || fail 'Install tar first.'
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/frabhand.XXXXXXXX")
    stage=
    trap 'rm -rf "$tmp"; if [ -n "$stage" ]; then rm -f "$stage"; fi' 0
    trap 'exit 1' HUP INT TERM
    for file in SHA256SUMS "$asset"; do
        curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 -o "$tmp/$file" "$base/$file" ||
            fail "Could not download $base/$file. Check the release and version."
    done
    expected=$(awk -v name="$asset" 'NF == 2 && $2 == name { print $1 }' "$tmp/SHA256SUMS")
    if command -v sha256sum >/dev/null; then
        hash=$(sha256sum < "$tmp/$asset")
    elif command -v shasum >/dev/null; then
        hash=$(shasum -a 256 < "$tmp/$asset")
    else
        fail 'Install sha256sum or shasum first.'
    fi
    [ -n "$expected" ] && [ "${hash%% *}" = "$expected" ] || fail "SHA256 verification failed for $asset."

    # Extract just the binary. Stage on the destination filesystem so the final rename is atomic.
    mkdir -p "$dir"
    [ ! -d "$dir/frabhand" ] || fail "$dir/frabhand is a directory."
    stage=$(mktemp "$dir/.frabhand.XXXXXXXX")
    tar -xOzf "$tmp/$asset" frabhand > "$stage"
    chmod 755 "$stage"
    "$stage" --version >/dev/null || fail 'Cannot run this build on your system. Try building from source.'
    mv -f "$stage" "$dir/frabhand"
    stage=
    printf 'Installed %s/frabhand\n' "$dir"
    case ":$PATH:" in
        *":$dir:"*) ;;
        *) printf 'Add %s to your PATH before running frabhand.\n' "$dir" ;;
    esac
}

main
