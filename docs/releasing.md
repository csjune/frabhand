# Native releases

## CLI versioning

Keep `Cargo.toml` and `Cargo.lock` on the same `X.Y.Z`. Bump the version manually for each release:
patch for compatible fixes, minor for compatible features and major for breaking changes after 1.0.
Before 1.0 the interface can change. The upstream Python package has a separate release cycle.

`cargo build --release` optimizes a **development build**. `frabhand --version`, `doctor`, the terminal banner
and JSON session events report e.g. `0.1.0-dev+abcdef0.1700000000` (short revision and Git committer time in
Unix seconds), or `0.1.0-dev` without Git metadata. The revision reflects HEAD, not local edits. Only packaging
sets `FRABHAND_RELEASE_VERSION` to the exact Cargo version. See [idle reload](rust.md#idle-reload) for ordering.

## Preview without publishing

1. Check the version with `cargo metadata --locked --no-deps --format-version 1`.
2. In **Actions → frabhand release → Run workflow**, select the intended ref. A preview on `main` can reuse
   successful [push checks](ci.md#verification) for the exact commit. Otherwise the workflow runs CI again.
3. Inspect the `frabhand-release` artifact: all four [platform archives](rust.md#prebuilt-binaries) and
   `SHA256SUMS`. The workflow tests installation and validates the packages. A manual run never publishes.

## Publishing a CLI release

Only after release approval, push an annotated `frabhand-vX.Y.Z` tag on the tested commit. The version must
match Cargo. The [release workflow](../.github/workflows/rust-release.yml) runs fresh checks and rebuilds all
four archives from the tag. Once the checks and checksum validation pass, it publishes a public GitHub Release
marked **Latest**. A branch push or an unrelated tag does not publish a release.
