# CI

Pushes to `main`, pull requests and manual dispatches run `rust-ci.yml`.
The build reads the pinned submodule. Linux checks formatting, Clippy and release contracts.
Linux and macOS run the Rust tests with local fixtures. Windows checks compilation of all targets.
Manual builds can upload platform-specific binaries. See [release instructions](releasing.md).

CI cancels superseded checks for the same branch or pull request. CI and packaging use separate Rust
dependency caches per platform, written only from `main`. Tests keep debug assertions but omit debug symbols.

Manual release previews on `main` reuse successful push checks for the exact same commit. If the lookup
fails or the checks are not yet green, the preview runs CI again. Tag pushes always run fresh checks.
All four packages are built and tested in either case.
