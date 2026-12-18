# Development and CI

Start with the [source build](rust.md#build-and-run). Run these checks from the repository root, with the
pinned submodules initialized. Tests use local fixtures and loopback servers, not live model accounts.

## Verification

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --no-fail-fast
python3 -m unittest discover -s tests -p 'test_*.py'
```

[Rust CI](../.github/workflows/rust-ci.yml) runs on pushes to `main`, pull requests and manual dispatches.
Linux, macOS and Windows run the Rust tests. Linux checks formatting and release contracts; Linux and Windows
run Clippy. Windows also installs and tests the release binary with PowerShell 7. A manual run can upload
native binaries without publishing a [release](releasing.md).

New runs cancel superseded checks on the same branch or pull request. CI and packaging use separate caches
per platform, written only from `main`. CI tests keep debug assertions but omit debug symbols.

## Terminal comparison

Install `tmux` and `uv`. The probes compare frabhand with the pinned FreeHand in disposable homes.
They use a mock model server and accept an optional binary path, such as `target/release/frabhand`.

```sh
cargo build --locked
uv run --project FreeHand python tests/terminal_parity/compare.py
uv run --project FreeHand python tests/terminal_parity/screens.py
```

[compare.py](../tests/terminal_parity/compare.py) exercises conversations, tools, interruption and resume.
[screens.py](../tests/terminal_parity/screens.py) compares layout and cursor position at 48, 80 and 120 columns
in both themes. It allows branding, variable text and shortcut hints to differ. Use `--strict` for raw differences.

## Local terminal performance check (Linux)

[measure.py](../tests/terminal_parity/measure.py) also needs Linux `/proc`. Supply one binary for absolute
measurements or two to alternate their run order. Use optimized builds for comparisons.

```sh
cargo build --locked --release --bin frabhand
uv run --project FreeHand python tests/terminal_parity/measure.py --runs 5 \
  /path/to/previous-frabhand target/release/frabhand
```

The probe streams text in a 96×36 pane, resizes it eight times and reopens 4,000 synthetic exchanges.
It reports CPU time, output bytes, resume latency, memory use and binary size. Short operations can take
less than one scheduler tick. Compare runs on the same host rather than treating these as pass thresholds.
