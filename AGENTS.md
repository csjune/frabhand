# Rules for coding agents in this repository

Freehand itself loads this file into the first message of a session started here. Other agents that read `AGENTS.md`
do the same.

## Commands

```bash
git submodule update --init --recursive            # pinned Microsoft Freehand and CrabHand sources
rustup update stable
cargo fmt --all -- --check
cargo test --locked --test cli <name>
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
python3 -m unittest discover -s tests -p 'test_*.py'
uv run --no-project --with pyflakes pyflakes FreeHand/src tests .github/scripts
```

While iterating, run targeted tests; leave cross-OS checks to CI.

When updating the Freehand submodule, verify stdlib-only Python 3.9 imports:

```bash
uv run --no-project --python 3.9 python -I -c "
import sys; sys.path.insert(0, 'FreeHand/src/freehand/runtime')
import agent, providers, auth, shellenv, wsclient, calltrace"
```

## Layout

- `src/` and `tests/`: native frabhand crate and offline integration tests.
- `FreeHand/`: pinned Microsoft submodule. Do not edit or push it. All `src/freehand/` paths below
  are relative to this submodule, not the frabhand root.
- `CrabHand/`: pinned `Sesame-Oil/CrabHand` reference submodule. Do not edit or push it.
- `src/freehand/runtime/`: the agent loop and providers. Standard library only, and it must import on Python 3.9,
  because it is copied into benchmark containers. Do not add a dependency or 3.10+ syntax here
  (`from __future__ import annotations` is what makes the type hints work).
- `src/freehand/`: the command line and the interactive interface (prompt_toolkit, rich), Python 3.10+.
- `src/freehand/control.py`, `server.py`, `web/`: the browser interface (`freehand web`). Standard library and plain
  JavaScript, no build step and no dependency.
- `src/freehand/mcp.py`: the MCP client behind `freehand mcp`. Servers are reached from bash; they are never turned
  into tools of the model.
- `src/freehand/prompt.md`: the system prompt.
- `FreeHand/tests/`: original offline tests. `fakes.py` and `fake_providers.py` script the model APIs;
  `repl_driver.py` drives the interactive interface in a pseudo-terminal.

## Rules

- What the model sees (`prompt.md`, the tool descriptions in `tool_specs`, the status line, harness notes, the
  first message's context block in `session.context_block`) is not changed as part of another task. Ask first.
- Do not add a feature that decides something for the model: no plan mode, todo tool, sub-agent tool, automatic
  compaction or approval prompt.
- A change in behaviour comes with a test. Never call a real model API from a test.
- The Rust version must match in `Cargo.toml` and `Cargo.lock`. The Python package version is
  independent and comes from the pinned submodule.
- Leave release notes to maintainers. The upstream `FreeHand/CHANGELOG.md` is read-only.
- Lines are at most 120 characters. Comments say why, not what.
- Never write credentials, tokens or the contents of either client’s `auth.json` to logs, transcripts or fixtures.
- Do not commit temporary debugging or reproduction artifacts (such as local `reproductions/` scripts or screenshots).
- After implementing a feature and verifying that its tests pass, commit your changes for that feature.
- Commit only your own changes; leave unrelated or pre-existing changes untouched unless explicitly asked to
  include them.
- Do not push or tag unless asked.
