# frabhand

**English** · [한국어](README.ko.md)

frabhand is a terminal-focused Rust fork of [CrabHand], based on [Freehand].

## Feature comparison

| Feature | [Freehand] | [CrabHand] | frabhand |
| --- | :---: | :---: | :---: |
| Language | Python | Rust | Rust |
| Windows shell | Git Bash | Git Bash | [PowerShell 7](docs/rust.md#windows-shell) |
| Web UI | ✅ | ✅ | ❌ |
| Korean terminal UI | ❌ | ❌ | ✅ |
| [Model questions](docs/rust.md#model-questions) | ✅ | ✅ | ✅ |
| Token prices in `/model` | ✅ | ❌ | ✅ |
| MCP OAuth | ✅ | ✅ | ✅ |
| `/add-dir` | ✅ | ❌ | ✅ |
| `/next` | ❌ | ✅ | ✅ |
| `/auto-reset` | ❌ | ✅ | ✅ |
| `/fast` | ❌ | ❌ | ✅ |
| [Idle reload after a binary upgrade](docs/rust.md#idle-reload) | ❌ | ❌ | ✅ |
| `--profile` | ❌ | ❌ | ✅ |
| File snapshot recovery | ✅ | ✅ | ❌ |

When idle, frabhand resumes the same session with the newer local binary, even if a suggestion is visible.
Drafts and active shell commands delay reload. Detached background jobs do not.

[Build and run](docs/rust.md#build-and-run) · [CLI guide](docs/rust.md) ·
[Editor settings](docs/rust.md#editor-settings)

[Freehand]: https://github.com/microsoft/FreeHand/tree/d99e89f386375084ed0730e6e27992e6f3c260c5
[CrabHand]: https://github.com/Sesame-Oil/CrabHand/tree/107a80da4edcccab4ffa05015038276a1cec9ac3/rust
