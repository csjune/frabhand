# CI

Pushes to `main`, pull requests and manual dispatches run `rust-ci.yml`.
The build reads the pinned submodule. Linux checks formatting, Clippy and release contracts.
Linux and macOS run the Rust tests with local fixtures. Windows checks compilation of all targets.
Manual builds can upload platform-specific binaries. See [release instructions](releasing.md).

CI cancels superseded checks for the same branch or pull request, not release checks. CI and packaging
use separate Rust dependency caches per platform, written only from `main`. Release runs reuse the CI
workflow without its optional binary upload; the five package jobs build the release archives instead.
