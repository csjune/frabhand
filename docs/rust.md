# frabhand Rust guide

frabhand is an independent Rust reimplementation of the [Microsoft Freehand](https://github.com/microsoft/FreeHand)
agent harness. The `frabhand` executable runs natively, with separate Python SDK adapters for some optional
providers. Bash commands run with the current user's permissions. Use a container for untrusted work and enable
`--trust-project` only in a directory whose instructions you intend to share with the model.
At the interactive `[Y/n]` trust prompt, Enter accepts the project and `n` declines. The choice is saved.
Non-interactive runs do not implicitly trust new projects.

## Prebuilt binaries

Download a `frabhand-vX.Y.Z` release from
[GitHub Releases](https://github.com/csjune/frabhand/releases).
Use the source build below if there is no matching release. Shell tools need Bash (Git Bash on Windows).

| System | Archive |
|---|---|
| Linux x86-64 | `frabhand-linux-x86_64.tar.gz` |
| Linux ARM64 | `frabhand-linux-aarch64.tar.gz` |
| macOS Apple Silicon | `frabhand-macos-aarch64.tar.gz` |
| Windows x64 | `frabhand-windows-x86_64.zip` |

For manual installation, compare the archive's SHA-256 with its entry in `SHA256SUMS` from the same release.
Use `sha256sum FILE` on Linux, `shasum -a 256 FILE` on macOS or `Get-FileHash FILE -Algorithm SHA256` on Windows.
Extract `frabhand` or `frabhand.exe` to a directory on your `PATH`. Checksums detect corrupt downloads; they are
not independent signatures. These builds are not notarized or signed with a publisher certificate. Linux builds
use glibc on Ubuntu 24.04, not musl. Older distributions may need the source build.

The [Linux and macOS installer](../scripts/install-frabhand.sh) installs to `$HOME/.local/bin`.
The [Windows installer](../scripts/install-frabhand.ps1) installs to `%LOCALAPPDATA%\Programs\frabhand`.
Neither requires admin privileges.
Add the directory to your shell profile or Windows user `Path` for future terminals. Run `frabhand --version`
to check the installation. Close frabhand and rerun the installer to update. To choose another directory or
install a specific release instead of GitHub's latest, set these variables before invoking the installer:

```sh
export FRABHAND_INSTALL_DIR="$HOME/bin" FRABHAND_VERSION=0.1.0
```

```powershell
$env:FRABHAND_INSTALL_DIR = "$HOME\bin"
$env:FRABHAND_VERSION = '0.1.0'
```

## Build and run

Use a Git checkout with the Microsoft Freehand submodule initialized, not an automatically generated source
archive. Cargo reads the prompt and model metadata from `FreeHand/src/freehand`.
These resources are compiled in; the installed binary does not need the checkout to run.

On Linux or macOS, install Rust 1.100.1 or newer, a C compiler for TLS and Bash for model tool calls. From the
repository root, build and install for your user (no `sudo` needed):

```sh
git submodule update --init --recursive
cargo build --release --locked
mkdir -p "$HOME/.local/bin"
install -m 755 target/release/frabhand "$HOME/.local/bin/frabhand"
```

If `cargo` is not on your `PATH` after installing it with rustup, run `export PATH="$HOME/.cargo/bin:$PATH"` first.
If `frabhand` is not found after installation, add `export PATH="$HOME/.local/bin:$PATH"` to your shell's startup
file (such as `~/.bashrc` for interactive Bash) and open a new terminal.

From any working directory, run `frabhand`. To update it, rebuild and run the `install` command again. The
`freehand` command, if installed separately, still runs the Python version.

Alternatively, `cargo install --locked --path .` installs from the initialized checkout into Cargo's bin directory.
The manual Rust CI run produces native binaries as artifacts.

The Python package and optional Copilot bridge use unmodified Microsoft sources from the submodule. The upstream
Harbor adapter runs Python, not `frabhand`; the previous fork-only `rust_binary` option is not available.

```sh
frabhand
frabhand --trust-project
frabhand --tui
frabhand --trust-project -p 'Review this project and summarize the tests' --json
frabhand -c -p 'Continue from the previous task'
frabhand --resume SESSION_ID -p 'Follow up'
printf '%s\n' 'Explain this output' | frabhand -p -
frabhand sessions export SESSION_ID -o transcript.html
frabhand --resume-pending              # retry a stalled turn without appending a new user message
frabhand acp                           # configure your editor to launch this over stdio
frabhand --trust-project skills
frabhand mcp list
```

As in Python Freehand, `-c` (or `--resume` without an ID) selects the latest session in the current directory
when used with `-p`. If there is no earlier session to continue, it starts a new one unless `--fork` is set.
An empty task or an unknown explicit session ID exits with code 2. `sessions export` defaults to Markdown;
use `--html` or an `.html`/`.htm` output path for HTML (case-insensitive).

When resuming, repeating the saved `--model` keeps the session's effort and model options. Use `--fork`
to continue in a copy. With `-p --json`, startup failures after argument parsing produce one `result` with
`status: error`, `summary` and an `error_code` such as `empty_task`, `session_not_found`, `session_not_unique`,
`session_busy` or `credentials`. No session path or usage is reported before the `session` event. Ctrl+C during
a running request produces `status: interrupted` and exit code 130.

The full-screen terminal follows the Python Freehand layout: your
messages are shaded, replies render Markdown, activity appears above the composer, and the footer shows the model,
effort, estimated context use and cost. Type `?` for shortcuts or `/` for the command menu. Enter sends the draft
(or queues it during a turn). Shift+Enter starts a new line when the terminal forwards modified Enter keys.
If your terminal or multiplexer treats it as Enter, use Alt+Enter or Ctrl+J instead. Up on an empty input withdraws
a pending message not yet passed to the provider. Ctrl+G opens `$VISUAL` or `$EDITOR`; Ctrl+R searches history,
Ctrl+F searches the conversation, Alt+P picks a model, and Alt+Up/Down jump between your messages. Ctrl+V attaches
a clipboard image on macOS and on Linux with `wl-paste` or `xclip`. `!` runs a shell command and shares its output;
`!!` runs locally. Press Esc twice within two seconds to stop a model turn, or Ctrl+C to interrupt immediately.
A single Esc still stops a `!` or `!!` command. Ctrl+O expands command output. `/login` shows the sign-in options;
`/logout` removes saved credentials without changing environment variables.

An interactive positional message follows the same command rules as the prompt. In particular, `frabhand '/status'`
does not ask the model. This does **not** apply to `-p`, which takes a model prompt. Avoid sensitive command-line
arguments: the invoking shell can still keep them in its own history. During a turn, text and custom commands are
resolved when submitted. Pending text will not pick up newly created images. An image-bearing draft stays in the
composer until you press Enter again after the turn finishes. Check attachment warnings: in interactive mode a bad
image is skipped and the text and up to eight valid images still go through.

Ctrl+Z or Ctrl+_ undoes a draft edit; Ctrl+Y redoes it.
History is local to the current draft and bounded to 128 changes and 4 MiB of removed content per stack.
Deleting an image discards older undo history rather than letting a later undo reattach it.
Alt+B/F or Ctrl+Left/Right move by word; Ctrl+W and Alt+D delete backward and forward by word.
Ctrl+U/K delete to the beginning/end of the current line when idle. Up/Down follow wrapped rows.
Vim normal mode supports h/j/k/l, b/w, 0/$, x/X/D, i/I/a/A/o/O, u and Ctrl+R. It is not a complete Vim emulator.
Over SSH, copy requests use terminal OSC 52 instead of writing to a remote desktop clipboard.

Wheel scrolling is enabled by default. Drag to copy text, or double-click to copy a word or path. PgUp/PgDn
move by a page; End returns to the newest line. New output does not pull you away from older lines. Use
`/mouse off` for the terminal's own text selection, `/mouse on` to restore capture, or `/mouse` to toggle.
`/vim on`, `/vim off`, `/thinking titles|full|off` and `/theme auto|dark|light` work during turns too.
Sent messages appear in right-aligned rounded boxes with left-aligned text and the terminal's default background.
Search and drag-to-copy exclude the border and padding. Ctrl+F searches messages and replies; Tab toggles
inclusion of intermediate work and displayed command output. Expand commands with Ctrl+O before searching
for details. Typing temporarily hides a proposed follow-up; clearing the draft reveals it again. Tab or Right
accepts a visible proposal; Esc dismisses it.
On Unix, entering `/theme auto` queries the terminal background once for the other UI colors.
On normal exit or switching sessions, the terminal (including `--line`) moves a new, unnamed, untouched session
into Trash. It does not clean up reopened sessions, named or pinned sessions, or sessions with conversation,
draft or recovery data. Use `frabhand sessions trash` and `frabhand sessions restore ID` to recover one.
`-c` and the resume pickers skip untouched sessions.
The picker puts pinned sessions first and matches multiple words in any order, including
folder paths in all-folders mode. `/status` displays the last reported input size, or an estimate marked ≈.
In `/resume`, the current session is shown separately above the choices. It cannot be selected, renamed or
trashed there. Ctrl+A toggles all folders, Ctrl+R renames and Ctrl+D asks before moving a session to Trash.
Selecting a session in another folder moves the interactive process to that session's working directory.
If the folder is unavailable the current session stays open. The parent shell stays in its original directory.
Ctrl+T switches between `/resume` and `/trash`. In Trash, Enter restores a session; Ctrl+D then `y` deletes
that session permanently. `gc --days 0` is not trash-only: preview with `gc --days 0 --dry-run` first.
`/copy code 2` copies code from the second-to-last reply.

The active frabhand profile stores these preferences in `config.json`. `frabhand language ko` or `en` sets the
TUI labels for that profile. `context_bar` accepts `wide` (default, up to 24 columns), `line` or `block`.
`notify` accepts `bell` (default), `off` or `system`. Turns lasting 30 seconds or more ring the terminal bell
unless disabled; `system` requests native notifications on macOS.

In `config.json`, `model_options` maps model IDs to overrides for `context_window`,
`max_output_tokens`, `reasoning_effort`, `request_extra` and `service_tier`. Switching to a model without an
entry restores the connection defaults. For example, to override only the context limit for one model:

```json
{"model_options": {"example-model": {"context_window": 64000}}}
```

### Fast mode (ChatGPT)

Fast is off by default, even on supported ChatGPT models. An explicitly configured `service_tier` is respected.
**Fast may increase usage.** Use `/fast off` to disable it, `/fast on` to enable it, or `/fast` to toggle it.
`/fast status` checks the setting without sending a model request. `frabhand --fast` explicitly requests Fast.

Fast is independent of `/effort`, including `persistent`. Changes made during a reply take effect next turn.
The override is saved with the session, not as a profile default. Switching models or connections clears it.
It does not apply to API keys, titles, or follow-up suggestions. Turning it off restores the configured
non-priority tier, if any.

### Persistent reasoning

On the official OpenAI Responses endpoint with an API key and `gpt-6.3-astra`, `/effort persistent` or
`--effort persistent` opts into a hosted clock with a 24-hour deadline. **This can use substantially more tokens.**
Turn and cost limits still apply. Continuations reuse the original cutoff, including after a summary. Missing,
changed or expired deadlines stop the task rather than retrying with another effort. Use `/effort high` to exit.
No hosted clock is used for custom gateways, other providers or the existing ChatGPT plan mode.

### Export and history

HTML exports show user messages on the right, number image slots even when an attachment is unavailable,
and link explicit HTTP(S) URLs without fetching remote previews. Markdown and raw JSON stay separate.

Use `/export notes.md` (or `.markdown`) for a Markdown transcript, or `/export` to save the current
conversation as an HTML file named after the session. Use `--line` for the line prompt and `/help` to list commands.

`/context` edits what the model sees, not the record of what you sent or received. The edit history is saved
when the editor returns, even if you exit a fork without sending another message. Review the file before sharing:
Markdown and HTML retain earlier messages and shared `!` output, and HTML embeds the saved images. `!!` output is
not part of the conversation. `sessions export --json` is a separate, raw provider-format export, **not** a
shareable transcript. Edits made before separate history recording was available cannot always be reconstructed.
A malformed edit is preserved as `transcript.invalid-*.json` when a matching good copy is available for recovery.

### Personal status line

In your own `$FRABHAND_HOME/config.json`, set `status_line` to a shell command or an object:

```json
{
  "status_line": {"command": "git branch --show-current", "timeout_s": 5, "refresh_s": 30}
}
```

The full-screen terminal runs this command in the session directory on startup, after turns and when you switch
sessions, models or effort. Use a command you trust. Only its first stdout line appears above the footer, with
ANSI colors and clipping to the terminal width. A timeout, error or empty first line clears the row. Commands run
in the background; positive `refresh_s` values enable idle refresh (minimum 1 second). Omit it or use zero for
updates on events only. `timeout_s` defaults to 5 seconds and is limited to 0.1–120 seconds.

The command receives JSON on stdin: `session`, `cwd`, `model`, `provider`, `effort`, `last_context_tokens`,
`context_window`, `input_tokens`, `output_tokens`, `cost_usd`, `elapsed_s` and `status`. Its output stays out of
model requests and conversation history. The boolean `status_line` setting still controls the model-facing note.
Use `footer_command` for the personal command if you also set that boolean.

### Inline skills and instruction files

Use multiple skills in one prompt, for example `Check /audit and then /deploy staging`. In the full-screen
terminal, type `/` after whitespace and use Tab or Enter to complete a skill without sending the prompt.
Only skills expand inline, once per name; other slash commands still belong at the start. Paths and backtick or
fenced code examples are not skill invocations. Personal skills work without project trust.
The default profile reads `~/.agents/skills/` before its own `skills/` directory. A managed skill overrides a
shared one of the same name. Isolated homes and named profiles do not inherit shared personal skills. Trusted
project skills take precedence. A front matter header that does not close within 64 KiB is manual-only.

In trusted projects, each directory from the Git root through the working directory contributes at most one
instruction file. `AGENTS.md` always wins. Set `"instruction_fallbacks": ["RULES.md", "CLAUDE.md"]` in your
user config to try these names in order when it is absent. The default is `["CLAUDE.md"]`; use `[]` for no
fallbacks. Only plain, non-hidden file names are accepted. This does not change your personal `AGENTS.md`.

## What is implemented

- Rust CLI, terminal interaction, headless execution and JSONL events.
- OpenAI Responses, OpenAI-compatible Chat Completions and Anthropic Messages over HTTP, including SSE parsing,
  live response deltas, provider-specific reasoning settings, image attachments, and tool call results.
- GitHub Copilot via the optional official SDK adapter. Install the [Copilot extra](../FreeHand/docs/copilot.md), point
  `FREEHAND_COPILOT_PYTHON` at that environment's Python, then run
  `frabhand login copilot --allow-plaintext --default`. All other agent providers run without this adapter.
- Vertex AI Gemini and Claude via Google Application Default Credentials. Run `gcloud auth application-default login`,
  then `frabhand login vertex --project PROJECT` or `frabhand login vertex-claude --project PROJECT`. Set a
  different model with `--model`. Rust supports user and service-account credential files and Google Cloud instance
  credentials. Federated credential files use the same optional Google SDK as Python: install the `vertex` extra
  and point `FREEHAND_GOOGLE_PYTHON` at that environment's Python. No `gcloud` process is needed to refresh
  configured credentials. Access tokens stay in memory.
- Switch models during a turn with `Alt+P`, `/model` or `/model NAME`. The current turn
  finishes on its original model. The last valid selection applies before the next turn, including queued messages.
  Once applied, an explicit model choice on the active connection also becomes the default for new sessions.
  A startup `--model` override or a choice on a different connection does not change this default.
  While a switch is pending, Enter queues a follow-up instead of steering the current response.
  In `/model`, use Left/Right with an empty search, or Tab/Shift+Tab, to browse saved connections. Typing
  searches across connections by model and name. A cross-connection selection is local to this session. The
  destination must have usable credentials. Changing API format converts the history and omits incompatible
  reasoning. `/connection ID` remains available for a direct switch.
- OpenAI Responses WebSocket steering in `--steer --tui`. Text entered during a turn is sent to
  the current response when supported; a message not accepted by the service is sent in a follow-up call.
  The client falls back to HTTP if WebSocket transport is unavailable.
- Bash execution with configurable environment filtering, user lifecycle hooks, live output, timeout and Unix
  process-group cancellation. The terminal sends `on_session_start` once per open and `on_session_end` with
  the departing session ID and directory on normal exit or before switching. A forced kill may skip the hook.
  Externally edited transcripts can recover from a provider rejection.
- ChatGPT sign-in with browser OAuth/PKCE and token refresh, hosted API-key presets, gateways and model catalog sync.
  On full-screen startup the default home refreshes model metadata and pricing from `https://models.dev/api.json`
  in the background when the catalog is over a day old. Failed attempts wait an hour. Isolated homes only opt in
  with an explicit `model_catalog_url`; set it to `null` to disable catalog access. `frabhand models --sync`
  refreshes manually. Among catalog offers, manufacturer prices take priority, then the most common rate.
- Rust session list, continue, retry, rename, fork, Markdown/HTML export and trash recovery. CLI utilities include
  `trace --request/--verify`, `stats --days/--by-model`, `doctor`, `check`, `gc`, and `update`.
  `gc --dry-run` previews expired Trash, old tool output files and orphaned trace directories.
  `--switch-connection` explicitly sends previous messages to the selected destination. A failed headless switch
  does not authorize that destination for later turns. A rollback cannot undo an already sent request or shell action.
  JSON exports, like Markdown and HTML, include archived history.
- ACP v1 over stdio: create and load sessions, replay archived messages and tool results, send text, images and embedded
  resources, and cancel a running prompt. On Unix, editor-provided stdio and streamable HTTP MCP servers are
  reachable via `frabhand mcp` from Bash during the active turn. The editor session reuses connections in memory.
  Sign in from the CLI before using an editor that needs credentials.
- MCP servers from the user's `config.json`: `mcp add`, `list`, `remove`, `tools` and `call`, using stdio or streamable
  HTTP. `mcp add NAME --persistent -- COMMAND [ARGS...]` keeps a Unix stdio server alive across invocations (five
  minutes idle). In `--env` and `--header` values, `${NAME}` expands from the environment at runtime.
- `/add-dir PATH` and `/remove-dir PATH` manage extra `@` completion folders for this project. Omit the
  path to enter one or pick a folder to remove. Adding a folder does not change the working directory,
  load project instructions from it, or grant project trust.
- In the full-screen terminal only, `request_user_input` can ask one to three questions. Requests open
  automatically and preserve your draft. Reopen with Alt+Q or F2. Choose with the arrow keys or type
  an answer, press Enter to confirm, F3 to skip the request or Esc to return to the draft.
  While a request waits for an answer, `session.json` reports `waiting_user_input` until you answer,
  skip or cancel. Hiding the question does not end the wait. A waiting request receives one tool result;
  otherwise the agent can continue and the answer arrives as a later user message. Questions are not approvals.
  The conversation shows each numbered question on the left and its answer in a right-aligned message box.
  Skipped questions have a dim note instead. The same layout is used when replaying a matching saved exchange.
  When the last queued message is an answer, press ↑ to withdraw and edit it even with a draft in progress.
  Enter resubmits the answer; Esc discards it without sending. Both restore the original draft and cursor.
- Personal skills and slash commands under `$FRABHAND_HOME/{skills,commands}`, plus trusted project skills and
  commands. Use `skills` to list them, or enter `/NAME arguments` to expand one. CLI and ACP expand slash
  commands as user messages. New sessions announce available skills and MCP names. Project files and skills require
  `--trust-project` or a saved trusted-project setting.
- In the full-screen terminal, `/rewind` or Escape twice on an empty draft selects a turn, including archived ones.
  Rewinding restores the conversation and puts the selected text and images back in the draft. It does not
  change project files. Use Git for file history. Existing legacy file backups remain under
  `$FRABHAND_HOME/snapshots`. Rewinding no longer writes a second conversation to
  `conversation-before-rewind.json`. Existing copies from older versions are left untouched.
- Manual context management: `context info` estimates the input size, `context trim --keep-turns N` archives older
  messages at safe turn boundaries. `context restore ARCHIVE` only restores the latest active archive when
  the retained messages are unchanged. An older ID is rejected even if the same exchange was repeated.
  Set `"compaction": {"enabled": true, "threshold_tokens": N}` to request summaries at a fixed threshold. The runtime
  can also summarize near the model's context limit or after an overflow. Summaries preserve recent tool round trips
  and the original messages remain available in Markdown/HTML exports. If the service rejects a compacted
  conversation after recovery, frabhand restores the original and skips the same rejected summary request
  on retry. This does not add any new automatic compaction triggers.
- ChatGPT plan reset: after a recognized plan-limit error, wait for the reported reset or poll every 60 seconds if no
  reset was reported. Wait at most 5 hours 5 minutes (or `retry_budget_s`, if lower). Only the blocked request is
  retried. Ctrl-C cancels it; the process must remain running for auto-resume. API key quota errors are not
  polled. Disable with `--no-auto-resume` or `"auto_resume_usage_limit": false` in the settings.

### Image attachments

The CLI, terminal and ACP accept up to eight PNG, JPEG, GIF or WebP attachments, up to 20 MB per original.
ACP also limits the entire message, including base64, to 32 MiB. Images within the byte budget are sent unchanged.
For larger images, frabhand makes a local copy up to 4096 pixels on the longer side, rejecting inputs over 40 MP
when resizing. JPEG stays JPEG; other resized formats become PNG, so animated images lose their animation.
Original files are not modified.

The default output budget is 4,000,000 bytes per image. Set `image_max_bytes` in `config.json`
or override it for a model (1,024–4,000,000 bytes). For example:

```json
{
  "image_max_bytes": 3000000,
  "model_options": { "vendor/model": { "image_max_bytes": 1500000 } }
}
```

`trace.jsonl` stores a full request or a smaller `delta` against the preceding request in that session, ignoring
intervening response and error records. A delta identifies its base by SHA-256, keeps a prefix of `input`,
`messages` or `items`, and records the replacement tail and changed or removed request fields. Older full
records remain readable without migration. Keep the log in order: a delta depends on the preceding chain.
Use `frabhand trace` to expand deltas to full JSONL records or `frabhand trace --request N` for a single body.
This affects local storage only, not model inputs or token usage.

Sent images are stored once per session under `image-blobs/`, keyed by SHA-256. The transcript and request
traces keep short `freehand-image:` references; keep the folder with the session. `trace --request` expands the
references and `trace --verify` checks the reconstructed request. A branch copies the images in its retained history.
Deleting or changing the original does not change earlier turns. Reattach the file to send a newer version.

When a trace is opened, frabhand automatically converts eligible full requests to deltas under an exclusive
session lock. Opening a session also does this for traces up to 1 MiB. Larger traces wait for explicit trace
access so that the conversation can resume without a log scan. Unchanged files skip the conversion check,
not replay or `trace --verify`. Conversion checks available wire digests and all reconstructed events in order.
Only smaller traces replace the original, atomically, after a temporary byte-for-byte backup is verified.
The backup is discarded automatically when conversion ends. A busy session, damaged trace or failed backup
leaves the original in place.

In an edited transcript, only explicit user image blocks (including nested tool results) import local paths or
`file:` URLs. Use a regular PNG, JPEG, GIF or WebP in the workspace, session `images/` or temporary directory.
These files are limited to 20 MB or the smaller configured `image_max_bytes`. Unavailable images are replaced
individually with text notes. Plain text and tool arguments do not attach files.

### Context edit animations

Use `/context-animation` to open the picker, or `/context-animation fast` to set a mode directly. The choice
persists in the active profile's `config.json` as `context_animation`, independent of `context_bar`.

- `original` (default) uses FreeHand's 215/30-second animation in four rows above the input.
- `fast` plays the same frames in 2.5 seconds.
- `minimal` changes only the footer for 1.6 seconds, without holding the reply.
- `off` shows the result without animation or delay.

In the full-screen terminal, tool edits appear during the turn. Edits saved through `/context` appear on the next
submission. Successful automatic compactions use the same animation and result format, without changing when
compaction runs. Narrow windows shorten the title first, then wrap the counts in scrollback if needed. The model
and tools keep running while the display stages the change; the result precedes buffered output. Changing the
mode ends a running animation. Pressing Esc twice still interrupts work. Replaying history never plays the animation.

The animation requires an input token count, a known window and a change over 0.5 percentage points. Viewing an
image alone does not trigger it. For edits the estimate (`≈`) scales the text share of the previous input by the
change in serialized length, accounting separately for images at 1,500 tokens each. Compaction uses the runtime's
before and after estimates. Actual usage replaces the estimate when reported by the provider.

### Automatic session titles

With `"session_titles": "auto"` explicitly set in `config.json`, the full-screen terminal requests a title
after a successful turn if the session still lacks a manual, imported or generated name. Opening or browsing
a session does not trigger a request. An unnamed session can retry after successful work in a new terminal run,
not on every turn: each session gets at most one attempt per process. This is a separate, potentially billable
request to the session model, using up to 2,000 characters of the first question in the current context and
1,000 of the reply. It has no tools and adds no transcript messages. Set `"session_titles": "off"` to disable
it. `/rename TITLE` always takes priority.

For terminal integrations, `session.json` marks a generated or imported name with `title_source` (`generated`
or `imported`); manual names use `title_set_by_user`. Without either marker `title` may contain a first-message
preview and should not be used as a public tab label. On opening a legacy `freehand-*` import, frabhand
checks the original ID, working directory and title in `$FREEHAND_HOME/sessions` (default `~/.freehand/sessions`).
Only if the source directory is absent does it try `trash` in the same home. An exact match adds the `imported`
marker without changing the transcript or its order in the resume picker. The source is never restored or modified.

For the [frabhand icon](assets/frabhand.svg) in Herdr, copy the SVG to `my-icons/` in the Herdr app configuration
folder. Set the `frabhand` entry in `programs.json` to use `"icon": "my-icons/frabhand.svg"` and `"tint": false`.

The [optional Linux Herdr patch](../scripts/herdr-agent-titles.patch) adds the same metadata check to an existing
`herdr-agent` bridge with a `hand_title` function. It is not for Herdr itself and is **not** installed by Cargo.
Check compatibility before applying it once, then relaunch the interactive client:

```bash
patch --dry-run -N -F 0 ~/.local/bin/herdr-agent < scripts/herdr-agent-titles.patch
patch -N -F 0 -b ~/.local/bin/herdr-agent < scripts/herdr-agent-titles.patch
```

### Next prompt

`/next` asks the current model for an optional follow-up after a completed turn. `/next on` enables automatic
suggestions (off by default); `/next off` disables them and `/next status` shows the setting.
The full-screen terminal displays a suggestion only in an empty composer. Press Tab or → to edit it, Esc to
dismiss it, or just type a different prompt. Only Enter sends your draft. Line mode prints `Next:` instead.
A suggestion uses a separate, potentially billable model call without tools and is not added to the transcript.

### Earned Codex reset credits

In the terminal, `/auto-reset on` opts in for the current Codex account and workspace. `/auto-reset` shows
status and `/auto-reset off` revokes consent without needing a working Codex login. From a shell, use
`frabhand auto-reset on`, `frabhand auto-reset status` or `frabhand auto-reset off`. These use the same
account setting as the terminal and do not start a separate background service.

With auto-reset on, `frabhand auto-reset watch-once` runs in the foreground. Every 10 seconds it checks
this account’s current five-hour window. At 5% remaining or below it submits at most one reset using the
earliest-expiring credit selected at startup. It stops on a window or account change, a prior reset or
withdrawal of consent. Stop this watcher with Ctrl+C; the separate expiry setting remains unchanged.

frabhand uses the standalone CLI or the Codex bundled with the registered OpenAI VS Code extension.
Automatic redemption is off by default. Turn it on and confirm to let frabhand use an eligible credit
in the last five minutes before the **credit** expires. This is independent of the usage window's usual reset.
frabhand rechecks the selected ChatGPT account, workspace and credit through the
[Codex CLI app server](https://developers.openai.com/codex/app-server#8-earned-rate-limit-resets-chatgpt).
It does not read Codex credentials directly and inherits the CLI's `CODEX_HOME`, if set. Use a recent Codex CLI
that reports credit details and supports redemption. Credits without a known expiry are not used automatically.

The check only runs while a frabhand interactive terminal is running. If you switch Codex accounts or
workspaces, turn the option off and on again to approve the new account.
Turning it off prevents further requests, but cannot cancel a redemption already submitted.

## Publishing a CLI release

1. Match the Rust package version in `Cargo.toml` and `Cargo.lock`. Use a new `X.Y.Z` version for each
   release. The Python package has its own release cycle.
2. From **Actions → frabhand release → Run workflow**, test the intended ref without publishing. The workflow
   requires passing [Rust CI](ci.md), builds and tests the four native archives, and uploads the `frabhand-release`
   artifact with `SHA256SUMS`. Wait for the `main` push checks to pass first to avoid repeating them.
3. To publish, push an annotated tag named `frabhand-vX.Y.Z` on the tested commit. For example, for version
   `0.1.0` at the current commit:

   ```sh
   git tag -a frabhand-v0.1.0 -m 'frabhand 0.1.0'
   git push origin frabhand-v0.1.0
   ```

   This rebuilds from the tag and publishes a public GitHub Release marked **Latest** after all checks pass.
   Only `frabhand-vX.Y.Z` is a release tag for frabhand. A manual run never creates a release.

## Compatibility boundaries

| Area | Remaining differences |
| --- | --- |
| CLI | `status` and `stats` print JSON in Rust, and `update` rebuilds from a Rust checkout. |
| Terminal | Rust has simpler Markdown styling, paste handling, mouse selection and sign-in prompts. |
| Editor integration | Persistent editor-supplied MCP subprocesses require Unix |

Offline tests exercise providers, OAuth/PKCE, token rotation and MCP via loopback servers, without validating live
sign-ins or endpoints. Rust CI runs the tests on Linux and macOS and checks compilation on Windows without running
the agent there.

## Profiles and migration

frabhand uses `FRABHAND_HOME` first, then the legacy `CRABHAND_HOME`, never `FREEHAND_HOME`.
Without an override, it uses `~/.frabhand` unless only the older `~/.crabhand` directory exists.
It does not copy, rename or merge these directories. `frabhand profiles` shows the current home
and saved profile names. `frabhand --profile work login` and `frabhand --profile work`
use the same `profiles/work` directory. Profiles separate local settings, sessions and saved credentials, not
shell permissions, environment keys or external tools. Traces can contain private project data.

Stop all clients first. To import into a **new** home, run `frabhand --profile old migrate --from ~/.freehand`.
This copies legacy Rust sessions, trash, snapshots, history, traces and drafts; it never deletes the originals.
Inspect settings (hooks, connections) before opting in with `--include-settings`. Prefer a fresh login over
`--include-auth` because two clients rotating a copied credential can invalidate each other's sessions. This
command does not import Python sessions, live daemons, workspaces, worktrees, or provider-specific login caches.
Transcript bindings in copied sessions are redirected to their new home. Absolute project paths are not rewritten:
keep those project folders available.

## Python sessions

`import freehand` reads the Microsoft Python client's `sessions/` tree. Unlike `migrate`, it works inside an
existing profile. It uses `FREEHAND_HOME` or `~/.freehand`; pass `--from DIR` to point at another **home**.

```sh
frabhand import freehand --list
frabhand import freehand SESSION_ID --dry-run
frabhand import freehand SESSION_ID
frabhand import freehand --project .
frabhand --profile old import freehand --all --dry-run
frabhand --profile old import freehand --all
```

* Output is one JSON record per source. Give the full source ID or a unique prefix. Inspect `origin`, `model`,
  `converted` and `incomplete_history` in previews. Use the resulting `id` (`freehand-` plus the full source ID)
  with `frabhand --resume ID`. Existing sessions, including those moved to Trash, are not replaced or synced.
* The `/resume` picker shows `[FreeHand]` sources alongside existing sessions. Tab filters for FreeHand, Ctrl+A
  changes folder scope, and Enter copies and opens the selection. The line prompt supports `/resume freehand:ID`.
  An interactive `frabhand --resume` also accepts numbered selections. Rename/delete apply only to local sessions.
* Stop the original client first. Active or locked sessions are skipped. The importer does not execute hooks,
  replay commands or make model requests. A later turn sends imported context, including prior instructions and
  tool results, to the **frabhand** connection. Use trusted source data and check the destination before continuing.
* The working directory, title, timestamps, tool pairs, supported embedded images and aggregate usage are retained.
  Imported usage is attributed to the last update, not reconstructed per request. Compatible models and efforts
  are reused when possible. Conversion between provider formats can omit provider-only reasoning or metadata.
  Compacted history is restored only where the original journal and retained messages agree in the same format.
  Otherwise the current context is kept and `incomplete_history` is set. Unsupported local image paths are refused.
* No account files, remote addresses, hooks, raw logs, standalone tool-output files, Python prompts or filesystem
  snapshots are migrated.

ChatGPT sign-in requests the app name `frabhand` for new registrations. Existing clients keep their issued IDs and
may still display `Freehand` on reauthentication. This name hint is not a verification badge.

## Verification

```sh
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
```

To compare the full-screen interfaces, initialize the pinned FreeHand submodule and install `tmux` and `uv`.
The probes use disposable homes and a local mock model server. No account or model API key is needed.

```sh
cargo build --locked
uv run --project FreeHand python tests/terminal_parity/compare.py
uv run --project FreeHand python tests/terminal_parity/screens.py
```

Both accept an optional binary path, e.g. `target/release/frabhand`. `compare.py` exercises a conversation,
interruption, tools and resume. `screens.py` compares selected regions and cursor positions in both themes,
including Markdown and input reflow at 48, 80 and 120 columns. It ignores trailing padding, styling on spaces,
branding and variable fields such as paths and timers. Newline and Esc shortcuts differ between the apps.
The default comparison verifies those hints, the cursor and the grid separately before comparing the common bindings.
Pass `--strict` to see the raw shortcut layout difference and a duplicated combining accent seen at the end
of a line in the 80-column reference pane. frabhand must preserve the original character.

### Local terminal performance check (Linux)

`measure.py` uses the same temporary homes, loopback provider and tmux as the screen probes, plus Linux `/proc`.
Pass two release binaries to alternate their run order, or omit one for a single-build measurement:

```sh
cargo build --locked --release
uv run --project FreeHand python tests/terminal_parity/measure.py --runs 5 \
  /path/to/previous-frabhand target/release/frabhand
```

It streams a short changing tail after a long paragraph into a 96×36 pane, resizes eight times, then reopens
4,000 synthetic question/answer pairs. It reports process CPU time, bytes sent to the pane during the turn,
resume latency (including tmux and polling), resident and peak memory at first display, and binary size.
CPU is measured in scheduler ticks; short resizes may register as zero. Repeated sample text compresses well;
results are for comparison, not thresholds or guarantees for other sessions. No real sessions are read or rewritten.

The terminal uses Ratatui Core buffers for the visible rows and its Crossterm backend for cell updates.
Identical styled transcript rows keep their cells, including overlapping rows when scrolling. Search, selection,
a palette change or a resize disables reuse. The four-row Slam stage can redraw independently of history and draft layout.
Resize, editor return or Ctrl+L forces a full repaint. Crossterm still handles input and the terminal lifecycle.
Streamed output is filtered with `vte` before rendering. Pasted tabs appear as `^I` in the draft, remain tabs
in the submitted text and `/copy code`, and expand to four-cell stops in displayed code and drag selections.

Markdown still uses pulldown-cmark events and the asynchronous syntect/two-face worker. In a trial with
`tui-markdown` 0.3.15 the default output retained heading and fence markers and used different list indentation
and quote prefixes. Keeping the existing formatter also preserves the source offsets needed to reflow tables,
find across soft wraps and copy without inserting repeated hanging indents. Image placeholders use the alt
text or the destination filename, without opening or fetching a resource. Like Rich, the renderer places them
before the paragraph but wraps the combined line to keep the rest of the text visible. See the
[remaining narrow-screen differences](parity/upstream-issues.ko.md) for tables, punctuation and joined emoji.

Large Markdown blocks retain at most two viewport layouts. On resume the terminal shows recent complete turns
first. When edits and archives only affect earlier turns, expanding with Ctrl+O or searching restores those
messages on demand. Large edit histories can use up to four readers to verify independent files in parallel;
the terminal still applies the edits in their original replay order. If an edit reaches the visible turns or
repeated exchanges need exact turn numbers, the terminal reconstructs the history before displaying them.
If saved history is unavailable, the terminal warns instead of showing the edited model input as the original.
After restoring the missing files, press Ctrl+O or search to retry. The disposable `resume-cache/` in the
frabhand home holds file stamps and edit or archive lengths, not conversation text.

Extending a conversation search rescans previously matching blocks, new or streaming text and expanded
command logs backed by files that may change on disk. Changing the layout or shortening the query triggers
a fresh scan. Release builds strip symbols; use a development build when debugging.

## License

frabhand is distributed under the [MIT License](../LICENSE) with the original Microsoft Corporation copyright
notice. See [Third-Party Notices](../THIRD_PARTY_NOTICES.md) for bundled third-party code and assets.

## Usage and limits

`stats --all --by-model --days 30` includes project and daily totals (UTC day start, Unix seconds).
Title and follow-up calls are accounted separately from the conversation transcript
and count toward `max_cost_usd`. This is a local estimate checked before a request, not a provider-enforced cap:
an in-flight request can exceed it, and unpriced calls have unknown cost. Use a provider budget for hard limits.

## Local housekeeping

* `frabhand storage` lists logical bytes in the active home, excluding sibling profiles. Images, traces and
  command output inside sessions are counted separately, never twice. Trash includes all of its contents.
* `frabhand gc --dry-run --older-than 30d` previews the existing cleanup policy. Omit `--dry-run` to delete.
  Live sessions are not deleted; old command output and orphaned traces can be reclaimed.
* `frabhand sessions search 'text'` matches titles and the original conversation, including archived messages
  and text removed from the model input by `/context`.
  Add `--outputs` to scan saved command output; use `--all` for other projects, `--limit 10` to change the limit.
* `frabhand export-settings > preferences.json` saves a portable subset of scalar preferences. It does not read
  the credential store or export connections, command hooks, project paths, or arbitrary request options.
