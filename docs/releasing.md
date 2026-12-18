# Native releases

Use the [CLI release checklist](rust.md#publishing-a-cli-release). Manual runs of `rust-release.yml` package
archives and test installation without publishing. Publication requires a matching `frabhand-vX.Y.Z` tag, a
successful native CI run, and all four packages with validated checksums. There is no Python release workflow.
