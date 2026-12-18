#!/bin/sh
# Test each native archive through the installer, with only local fixture downloads.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
installer="$root/scripts/install-frabhand.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' 0
asset=$(basename "$1")
cp "$1" "$work/$asset"
(cd "$work" && shasum -a 256 "$asset" > SHA256SUMS)
cat > "$work/curl" <<'MOCK'
#!/bin/sh
set -eu
while [ "$1" != '-o' ]; do shift; done
[ "$3" = "$MOCK_BASE/${3##*/}" ] || exit 1
cp "$MOCK_DIR/${3##*/}" "$2"
MOCK
chmod +x "$work/curl"
export MOCK_DIR=$work PATH="$work:$PATH" FRABHAND_INSTALL_DIR="$work/my bin"
export FRABHAND_VERSION=0.1.0 MOCK_BASE=https://github.com/csjune/frabhand/releases/download/frabhand-v0.1.0
sh "$installer"
cp "$FRABHAND_INSTALL_DIR/frabhand" "$work/original"
unset FRABHAND_VERSION
export MOCK_BASE=https://github.com/csjune/frabhand/releases/latest/download
printf 'corrupted' >> "$work/$asset"
if sh "$installer" 2> "$work/error"; then exit 1; fi
grep -q 'SHA256 verification failed' "$work/error"
cmp "$work/original" "$FRABHAND_INSTALL_DIR/frabhand"
cp "$1" "$work/$asset"
sh "$installer"
"$FRABHAND_INSTALL_DIR/frabhand" --version
