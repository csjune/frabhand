#!/bin/sh
# Compare the committed pin, not an experimental checkout in the submodule.
set -eu
cd "$(dirname "$0")/.."
upstream=FreeHand
if [ ! -e "$upstream/.git" ]; then
    echo 'Initialize the submodule with git submodule update --init first.' >&2
    exit 1
fi
pin=$(git rev-parse --verify "HEAD:$upstream")
case "$#:${1:-}" in
    0:) ref=origin/main ;;
    1:--fetch)
        git -C "$upstream" fetch --no-tags origin main
        ref=FETCH_HEAD ;;
    2:--ref) ref=$2 ;;
    *) echo 'usage: scripts/upstream-status.sh [--fetch | --ref REVISION]' >&2; exit 2 ;;
esac
tip=$(git -C "$upstream" rev-parse --verify --end-of-options "$ref^{commit}")
printf 'frabhand pin: %s\nComparison:   %s\n' "$pin" "$tip"
if [ "$tip" = "$pin" ]; then echo 'No upstream changes.'; exit 0; fi
cd "$upstream"
echo 'Commits not in the pin (most recent 20):'
git log -20 --oneline --no-decorate "$pin..$tip" --
echo 'Assets and bridge used by frabhand:'
git diff --stat "$pin" "$tip" -- src/freehand/prompt.md src/freehand/model-metadata.json \
    src/freehand/copilot_bridge.py
echo 'Runtime and provider changes for manual review:'
git diff --stat "$pin" "$tip" -- src/freehand/runtime/
