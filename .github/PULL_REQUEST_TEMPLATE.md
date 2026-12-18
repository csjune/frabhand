## Linked issue

<!-- Fixes #<number>, or note briefly why this small fix does not need a prior issue. -->

## What changed (Before / After)

<!-- Describe in a few short sentences of your own words:
- Before: what happens today?
- After: what changes for the user? -->

## Visual proof (TUI / export changes)

<!-- Attach a before/after screenshot, terminal snippet, or short recording. Write "N/A" for backend-only changes. -->

## How you verified it

<!-- Tests you added or ran, plus any manual verification you performed. -->

## AI disclosure & checklist

- [ ] AI disclosure: <!-- write "No AI used" or "AI-assisted (personally tested and verified)" -->
- [ ] `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings` and relevant tests pass
- [ ] Left release notes to the maintainers
- [ ] No change to what the model sees (prompt, tool descriptions, status line, notes), or benchmark evidence attached
- [ ] `FreeHand/src/freehand/runtime/` still uses only the standard library and imports on Python 3.9
