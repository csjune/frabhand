# frabhand CLI guide

[Install](#prebuilt-binaries) · [Build](#build-and-run) · [Terminal](#terminal) · [Models](#models-and-connections) ·
[Sessions](#sessions) · [Profiles](#profiles-and-migration) · [MCP](#mcp-and-acp) · [Costs](#usage-and-limits)

**Commands run with your permissions, without a sandbox or approval prompts.** Isolate untrusted work.
Project trust lets frabhand load local instructions and skills. At `[Y/n]`, Enter accepts and `n` declines;
the choice is saved. Non-interactive runs do not implicitly trust new projects. Only use `--trust-project`
if you intend to share the project's instructions with the model.

## Prebuilt binaries

Look for `frabhand-vX.Y.Z` on [GitHub Releases](https://github.com/csjune/frabhand/releases).
If there is no matching release, [build from source](#build-and-run). Windows needs [PowerShell 7](#windows-shell).

| Platform | Archive |
| --- | --- |
| Linux x86-64 | `frabhand-linux-x86_64.tar.gz` |
| Linux ARM64 | `frabhand-linux-aarch64.tar.gz` |
| macOS Apple Silicon | `frabhand-macos-aarch64.tar.gz` |
| Windows x64 | `frabhand-windows-x86_64.zip` |

The [Linux/macOS installer](../scripts/install-frabhand.sh) uses `$HOME/.local/bin`;
the [Windows installer](../scripts/install-frabhand.ps1) uses `%LOCALAPPDATA%\Programs\frabhand`.
No admin rights are needed. Set `FRABHAND_INSTALL_DIR` or `FRABHAND_VERSION` before running the script to
override the directory or release. Add the directory to `PATH`, run `frabhand --version` and rerun the script to update.

For manual installs, compare the archive's SHA-256 with `SHA256SUMS` from the same release before extracting
`frabhand` or `frabhand.exe` onto `PATH`. Use `sha256sum FILE`, `shasum -a 256 FILE` on macOS or
`Get-FileHash FILE -Algorithm SHA256` on Windows. Checksums detect corruption, not publisher identity.
Builds are unsigned and not notarized. Linux packages target Ubuntu 24.04 glibc, not musl.

## Build and run

Use a Git checkout, not a source archive. Install Rust 1.100.1 or newer and a C compiler for TLS.
Cargo embeds the prompt and model metadata from the pinned FreeHand submodule. From the repository root:

```sh
git submodule update --init --recursive
cargo install --locked --path .
frabhand --version
frabhand doctor
```

Add Cargo's bin directory to `PATH` if needed. To build without installing, use
`cargo build --locked --release --bin frabhand` and run the binary under `target/release/`.
Optimized local builds still show a [development version](releasing.md#cli-versioning).
`frabhand update` rebuilds from a Rust checkout. The separate Python `freehand` command is unchanged.

```sh
frabhand login                  # ChatGPT; see login --help for other services
frabhand                        # interactive; --tui requires full screen, --line uses a line prompt
frabhand -p 'Explain the tests' --json
printf '%s\n' 'Explain this output' | frabhand -p -
frabhand -c -p 'Continue the last task'
frabhand --resume SESSION_ID --fork
frabhand --resume-pending       # retry unfinished work without adding another prompt
```

`frabhand '/status'` runs a terminal command; `-p '/status'` sends a prompt to the model. Avoid secrets in
shell history. `doctor` is offline; `check` makes a potentially billable model request and runs a shell command.

With `-p --json`, stdout contains one event per line. Startup errors after parsing emit a `result` with
`status: error`, `summary` and `error_code`. Empty tasks and unknown session IDs exit with code 2.
Ctrl+C during a request reports `interrupted` and exits with 130.

## Windows shell

Install **PowerShell 7** before using the installer or CLI. Open a new terminal after installation.

```powershell
winget install --id Microsoft.PowerShell --source winget
pwsh -Version
```

The `powershell` tool, `!`, `!!`, hooks and status commands use `pwsh.exe` without a profile. There is no
Windows PowerShell 5.1, Git Bash, WSL or CMD fallback. Configured executables such as MCP servers run directly.
Linux and macOS use Bash. Hooks receive JSON on stdin; a failing pre-hook blocks execution.

| `config.json` | Windows | Linux and macOS |
| --- | --- | --- |
| Timeout (seconds) | `shell_timeout_s` (default 120) | `bash_timeout_s` (default 120) |
| Hooks | `pre_shell`, `post_shell` | `pre_bash`, `post_bash` |

## Terminal

Type `/` for the menu, `/help` for commands or `?` for shortcuts. Set the active profile's UI language with
`frabhand language ko` or `frabhand language en`.

| Action | Keys or commands |
| --- | --- |
| Send or queue text | Enter. For a new line use Shift+Enter, Alt+Enter or Ctrl+J. |
| Withdraw queued input | ↑ on an empty draft, before the provider receives it |
| Edit the draft | Ctrl+G opens `$VISUAL` or `$EDITOR`. Ctrl+Z or Ctrl+_ undoes; Ctrl+Y redoes. |
| Move or delete by word | Alt+B/F or Ctrl+←/→ to move; Ctrl+W or Alt+D to delete |
| Search | Ctrl+R for history; Ctrl+F for conversation. Tab includes intermediate output. |
| Navigate | Alt+↑/↓ between prompts; PgUp/PgDn to scroll; End for the latest message |
| Shell | `!command` shares output with the model; `!!command` keeps it local. Esc stops either. |
| Stop a model turn | Esc twice within two seconds or Ctrl+C immediately |
| Inspect or copy | Ctrl+O expands command output. `/copy code 2` copies code from the penultimate reply. |
| Select text | Drag to copy, double-click a word or path, or use `/mouse off` for native selection |
| Display | `/theme auto`, `/vim on`, `/thinking titles` and `/mouse on` also work during turns. |

Over SSH, copying uses OSC 52. `/add-dir PATH` and `/remove-dir PATH` change `@` completion folders for
this project, not the working directory, trust settings or instruction sources.

### Model questions

Full-screen questions preserve the draft and are **not approvals**. Click an option, press its number (1–6)
with an empty option field, or use the arrows and Enter. Enter alone never accepts a highlighted default.
Type an answer instead to use free text. F2 switches between the sheet and the ordinary draft.
Tab and Shift+Tab move between questions without submitting. ←/→ also switch questions unless editing
free text, where they move the cursor. Enter confirms an answer and advances. On the last question, Enter
submits the group or returns to a missing answer. F3 skips the group. Esc hides the sheet; Alt+Q or F2
reopens it with the same answers and cursor. Hiding a blocking question does not unblock the agent.

An asynchronous answer arrives as a later user message unless the agent waits on the same request ID.
A normal turn end releases untouched questions without sending an answer. Partially answered groups remain
editable and prevent idle reload. When the last queued message is an answer, ↑ recalls it for editing.
Enter resubmits and Esc discards a recalled answer; both restore the original draft and cursor.

Set `"request_user_input": false` in the active profile's `config.json` to omit structured questions from
the next turn, even in an existing full-screen session. `/questions on|off|status` controls this preference.
It never changes an in-flight question. Ordinary text questions still work independently of `/next`.

Click an HTTP(S) address in an answer to open it locally, or right-click to copy. Over SSH or on headless
Linux, clicking copies instead. Dragging selects text and never opens the address.

`/resume` sorts by last conversation change, not rename or pin time. ▶ shows the elapsed turn time;
? marks a session waiting for an answer. Old sessions fall back to the previous update timestamp.

### Image attachments

Repeat `--image FILE` or paste with Ctrl+V (on Linux, use `wl-paste` or `xclip`). An empty bracketed paste
also checks the clipboard for an image. Attach up to eight PNG,
JPEG, GIF or WebP images, each up to 20 MB. ACP limits the entire encoded message to 32 MiB. During a turn,
a draft with images stays in the composer; press Enter again after the turn. Interactive mode skips invalid
images with a warning but can still send the text and valid images. If submission fails before local storage
confirms the message, its draft and attachments return. Already saved messages are not queued again.

`image_max_bytes` sets the per-image output budget (1,024–4,000,000 bytes; default 4,000,000). Larger files
are resized locally to at most 4,096 pixels on the long side. Resizing rejects inputs over 40 MP and converts
non-JPEGs to PNG, dropping animation. Originals stay intact. Reattach a changed file to send the new version.

### Next prompt

`/next` requests a follow-up suggestion. `/next on` enables automatic suggestions (off by default);
`/next status` checks and `/next off` disables them. Tab or → accepts a visible suggestion into the draft,
Esc dismisses it and only Enter sends it. Line mode prints `Next:`. Suggestions and automatic titles use
separate, potentially billable model calls without tools and do not enter the transcript.

### Automatic session titles

Set `"session_titles": "auto"` in `config.json` to name untitled sessions after a successful full-screen turn.
The model receives up to 2,000 characters of the first question in context and 1,000 of the reply. Browsing
alone never triggers a request. Each session gets at most one attempt per process. `/rename TITLE` takes
priority; `"session_titles": "off"` disables generation.

### Idle reload

After three quiet seconds, the full-screen terminal checks the local executable every two seconds.
A compatible replacement with a higher SemVer version resumes the same session, profile and working directory.
For the same development version, the revision must differ and have a strictly later Git committer timestamp.
File modification time only detects replacement. No download, installation or signature check is performed;
use a trusted directory. Set `"auto_reload": false` in `config.json` before launch to opt out.

| State | Reload behavior |
| --- | --- |
| Draft, attachment, queued message, question, picker or unfinished turn | Waits until clear |
| Active model, shell, title, suggestion or status command | Waits for the work to finish |
| Visible suggestion | Can reload and discard it. Accepting it creates a protected draft. |
| Detached external job | Does not wait for or track the job |

Reload does not resend the initial prompt, images or fork options. Line mode, one-shot requests and ACP do not reload.

## Models and connections

Use `/login` or `frabhand login --help` to choose a service. `/logout` removes saved sign-ins, not environment
variables. The CLI supports ChatGPT OAuth, OpenAI Responses, OpenAI-compatible Chat Completions, Anthropic
Messages and gateways. `frabhand status` lists available credentials without printing secrets.

- **Vertex AI:** use Application Default Credentials and `frabhand login vertex --project PROJECT` or
  `frabhand login vertex-claude --project PROJECT`. For federated credentials, install the `vertex` extra
  and set `FREEHAND_GOOGLE_PYTHON` to that environment's Python.
- **Copilot:** install the [Copilot extra][copilot] and set `FREEHAND_COPILOT_PYTHON`. Only run
  `frabhand login copilot --allow-plaintext --default` if you accept local plaintext credential storage.

Open `/model` with Alt+P. Search by model or connection name; Tab and Shift+Tab browse saved connections.
Prices are standard USD per million tokens for input, cache reads, cache writes and output. `$0` is a known
zero rate; `—` means unknown. Prices do not reflect every discount or long-context rate.

| Change | Effect |
| --- | --- |
| `/model NAME` during a turn | Each queued message retains the model and effort selected when queued. |
| Select a model on the active connection | Also sets the default for new sessions. `--model` does not. |
| Select another connection or use `/connection ID` | Applies to this session. Requires usable credentials. |
| `--steer --tui` with OpenAI Responses | Sends text to the current response where supported, else as a follow-up. |

The queue previews the next message and counts additional messages. Interrupting returns unsent messages
ahead of any new draft. Messages already accepted into an active response are part of the conversation.

`gateway.model_providers` maps model IDs or trailing `*` prefixes to `openai-responses`, `openai-chat` or
`anthropic`. Exact matches win, then the longest prefix, then model-family defaults. For example,
`"model_providers": {"team-*": "openai-chat", "team-special": "anthropic"}` overrides two routes without
changing the gateway address. The default routes include Chat for Qwen, DeepSeek, Gemini and Mistral,
and Anthropic for Claude. Other unrecognized models use Responses.

For OpenRouter BYOK, reported gateway and upstream costs are added when no explicit price overrides them.
A gateway-prefixed model can use a matching catalog price; the longest matching model name wins.

**Switching connections can send previous messages to another service.** A resumed session normally keeps
its saved connection. To change it from the CLI, pass `--switch-connection` with the destination options.
The stricter cost and turn limits apply. History conversion may omit incompatible reasoning. Rollback cannot
undo a sent request, incurred cost or shell action.

`frabhand models --sync` refreshes the catalog. The default home checks `https://models.dev/api.json` at
full-screen startup if the catalog is over a day old. Set `model_catalog_url` to `null` to disable access.
Isolated homes require an explicit URL. In `config.json`, `model_options` can override `context_window`,
`max_output_tokens`, `reasoning_effort`, `request_extra`, `service_tier` and `image_max_bytes` per model:

```json
{"model_options": {"example-model": {"context_window": 64000, "image_max_bytes": 1500000}}}
```

### Astra instruction caching

Direct OpenAI Responses requests for the exact deployment `gpt-6.3-astra` move fixed instructions into the
first developer message by default, without changing stored messages. Set `"cache_instructions": false` to
opt out. Gateways are opt-in (`true`); leave it off if the endpoint needs nonempty top-level `instructions`.
This is independent of `prompt_cache_key`. Persistent, compaction, title and suggestion requests
keep the original layout. Cache hits and savings are not guaranteed.

### Fast mode (ChatGPT)

Fast is off by default and **can increase usage**. `/fast` toggles it; `/fast on`, `/fast off` and
`/fast status` set or inspect it. `--fast` opts in at startup. This session override is independent of
`/effort` and takes effect next turn. Changing models or connections clears it. It does not apply to API keys,
titles or suggestions. An explicit `service_tier` is respected.

### Persistent reasoning

`/effort persistent` or `--effort persistent` starts a 24-hour hosted clock only with an API key on the official
OpenAI Responses endpoint and `gpt-6.3-astra`. **This can use substantially more tokens.** Turn and cost limits
still apply. Continuations keep the original deadline; missing, changed or expired deadlines stop the task.
Use `/effort high` to exit. ChatGPT sign-in and custom gateways do not support this mode. Reopening an old
ChatGPT session does not switch it to API billing.

## Sessions

`-c` continues the latest session in the current directory. `--resume` opens the picker; with `-p` and no ID,
it behaves like `-c`. If none exists, a one-shot continuation starts a new session unless `--fork` is set.
Use `--resume ID` to select a session and `--fork` to work in a copy.

| In the full-screen terminal | Action |
| --- | --- |
| `/project-name NAME` | Label the current folder in this profile. Omit NAME to inspect it; use `-` to reset. |
| `/resume` | Search by session title, project alias or path. Pins come first; Ctrl+A toggles all folders. |
| Ctrl+R / Ctrl+D in the picker | Rename / confirm moving a session to Trash. The active session is protected. |
| Ctrl+T | Switch between `/resume` and `/trash`. Enter restores; Ctrl+D then `y` permanently deletes. |
| `/rewind` or Esc twice on an idle, empty draft | Restore text and images, **not project files**. Use Git for files. |

`/project-name` stores a single-line name of up to 80 characters under `project_aliases` in `config.json`.
The key is the absolute session folder. Labels do not rename files, grant trust or change session titles.

Opening a session from another folder changes frabhand's working directory, not the parent shell's.
If the folder is unavailable, the current session stays open. New, unnamed, untouched sessions move to Trash
on normal exit or session switch. List them with `frabhand sessions trash`; use `frabhand sessions restore ID`
to recover one. Pinned, reopened and nonempty sessions are not cleaned up this way.

### Export and history

`/export` saves HTML; `/export notes.md` saves Markdown. `frabhand sessions export ID` defaults to Markdown;
add `--html` or `-o transcript.html` for HTML. **Review exports before sharing.** `/context` edits model input,
not the original transcript. Exports include archived messages and shared `!` output, but not `!!` output.
HTML embeds saved images. `--json` exports raw provider data, not a shareable transcript.

`frabhand sessions search 'text'` searches titles and original history. Add `--outputs` for saved command
output, `--all` for other projects or `--limit 10` to change the result count. If history files are missing,
restore them and press Ctrl+O or search to retry. Check `transcript.invalid-*.json` for malformed edits and
`transcript.conflict-*.json` for concurrent edits that could not be merged.

### Context management

`frabhand context info` estimates input size. `frabhand context trim --keep-turns N` archives older turns;
`frabhand context restore ARCHIVE` accepts only the latest active archive with unchanged retained messages.
Set `"compaction": {"enabled": true, "threshold_tokens": 64000}` for a custom threshold. Summaries can also
run near the model limit or after overflow. Original messages remain in exports.

### Context edit animations

`/context-animation` changes display only: `original` (default, about 7 seconds), `fast` (2.5 seconds),
`minimal` (footer only) or `off`. The model keeps working during playback. `≈` indicates estimated usage.

## Editor settings

For completion and validation in JSON Schema-aware editors, add `$schema` to your profile's `config.json`.
Merge the following keys into the existing object rather than replacing your configuration:

```json
{
  "$schema": "https://raw.githubusercontent.com/csjune/frabhand/main/docs/config.schema.json",
  "request_user_input": true,
  "cache_instructions": false
}
```

For offline use point the editor at a local copy of [the schema](config.schema.json). Frabhand does not
fetch it. The two options shown above are saved with new sessions. To change them for a saved session,
close it and edit that session's own `config.json` before resuming.

## Profiles and migration

`frabhand profiles` shows the active home and saved profiles. `FRABHAND_HOME` takes priority over legacy
`CRABHAND_HOME`. The default is `~/.frabhand`, or `~/.crabhand` if only that exists. Homes are not merged.
`frabhand --profile work login` and `frabhand --profile work` use `profiles/work` under the same home.
Profiles separate settings, sessions and stored credentials, not shell permissions, environment keys or tools.

To copy **legacy Rust data**, stop all clients and run `frabhand --profile old migrate --from ~/.freehand`
with a new, unused destination. This copies sessions, Trash, snapshots, history, traces and drafts; it never
deletes the source or rewrites project paths. Review hooks and connections before using `--include-settings`.
Prefer a new sign-in over `--include-auth`: sharing rotating credentials can invalidate both sessions.

### Python sessions

Stop the original client. `import freehand` reads `FREEHAND_HOME` or `~/.freehand`; `--from DIR` overrides
the source home. Unlike `migrate`, it works inside an existing profile.

```sh
frabhand import freehand --list
frabhand import freehand SESSION_ID --dry-run
frabhand import freehand SESSION_ID
frabhand --profile old import freehand --all --dry-run
```

Review `origin`, `model`, `converted` and `incomplete_history` before importing. Use `--project .` to limit
an import to the current project. Resume with the returned `freehand-` ID. In `/resume`, Tab filters for
FreeHand sources; Enter copies and opens one. Line mode accepts `/resume freehand:ID`.

Locked sessions are skipped. Existing copies, including Trash, are never replaced. Import does not run hooks,
commands or model calls. It excludes credentials, endpoints, raw logs and filesystem snapshots. Conversion may
omit reasoning or unrecoverable history. **Continuing can send imported instructions and tool results to the
selected frabhand provider.** Check the destination first.

## Tools and integrations

### Inline skills and instruction files

Use `frabhand skills` to list skills. `/NAME arguments` invokes a skill or command; only skills expand
inline, once per name. Type `/` after whitespace and complete with Tab or Enter. Paths and code are ignored.
Personal skills and commands live in the profile's `skills/` and `commands/` directories. The default home
also reads `~/.agents/skills/`. Managed skills override shared ones; trusted project skills take priority.

In trusted projects, each directory from the Git root to the working directory contributes at most one
instruction file. `AGENTS.md` wins. Set `"instruction_fallbacks": ["RULES.md", "CLAUDE.md"]` to try alternatives
in order, or `[]` to disable fallbacks. The default is `["CLAUDE.md"]`. Use plain, non-hidden file names.

### MCP and ACP

Use `frabhand mcp add`, `list`, `tools`, `call` and `remove` for stdio or streamable HTTP servers.
`frabhand mcp add NAME --persistent -- COMMAND` keeps a Unix stdio server alive for five idle minutes.
An explicit server `cwd` takes priority; otherwise each Git root (or current non-Git directory) gets its own
server. Removing the configuration stops its persistent servers across those projects.
`${NAME}` in `--env` and `--header` values expands at runtime. Avoid literal secrets on the command line.

For OAuth, run `frabhand mcp login NAME`, then `frabhand mcp tools NAME`. Use HTTPS without a query string;
HTTP is allowed on `127.0.0.1` and `::1`. `--no-browser`, `--port` and `--timeout` control login. The redirect
is `http://127.0.0.1:PORT/callback`. If dynamic registration is unavailable, set `oauth.client_id` on the
`mcp_servers` entry. `oauth.scope` and `oauth.client_secret` (e.g. `${MCP_CLIENT_SECRET}`) are optional.

Interactive `mcp tools` and `mcp call` can open the browser on a Bearer challenge. Set `FRABHAND_MCP_AUTOLOGIN=0`
to disable this. Scripts and `/mcp` never auto-open it. An explicit `Authorization` header takes precedence.
`frabhand mcp logout NAME` or removing the server clears its profile-local sign-in.

Sign in from the CLI before launching `frabhand acp` over stdio in an editor. ACP v1 supports session replay,
text, images, embedded resources and cancellation. On Unix, `frabhand mcp` can also reach editor-provided
servers during the active turn. These do not inherit profile credentials.

### Personal status line

Configure a trusted command in the active profile's `config.json`. It runs in the session directory on startup,
after turns and when switching sessions, models or effort. Only the first stdout line appears. It stays out of
transcripts and model requests. Use `footer_command` instead if `status_line` is already a model-facing boolean.

```json
{"status_line": {"command": "git branch --show-current", "timeout_s": 5, "refresh_s": 30}}
```

`timeout_s` defaults to 5 (0.1–120 seconds); omit `refresh_s` or set it to 0 for event-only updates.
JSON on stdin includes `session`, `cwd`, `model`, `provider`, `effort`, `last_context_tokens`, `context_window`,
`input_tokens`, `output_tokens`, `cost_usd`, `elapsed_s` and `status`. Errors or timeouts clear the row.
`context_bar` accepts `wide`, `line` or `block`. For turns lasting at least 30 seconds, `notify` accepts
`bell` (default), `off` or `system` (native notifications on macOS).

For tab labels, use `title_set_by_user` or `title_source` (`generated` or `imported`) in `session.json`.
Otherwise `title` may expose a prompt preview.

### Program status (OSC 7501)

The full-screen TUI reports `idle`, `working`, `blocked` (`kind=question`), `done` and `error` with
`app=frabhand` using the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status).
Cancellation returns to `idle`; leaving the TUI clears the record. Line mode and headless output are unchanged.

By default Unix terminals get a nonblocking capability query. Without a reply within two seconds, no status
is sent. Windows reports directly without querying: Win32 console input can mistake replies for typed text.
Set `"osc_7501": true` in the profile's `config.json` to report directly on any platform, or `false` to
send neither queries nor reports (for example, when a separate bridge is already reporting status).

Reports can include the session title if explicitly named, generated or verified on import. Titles may be visible
outside the terminal. Prompt previews, replies, question text and error details are not sent.

### Herdr

In a Herdr terminal (`HC_TERMINAL_ID`), the full-screen TUI also sets the tab title via OSC 2 when status
reporting is active. `/rename`, generated titles and session switches update it without a bridge. Unnamed
sessions show a localized placeholder and a short ID instead of a prompt preview. Exiting clears the tab title.
Set `"osc_7501": false` to disable both status and tab title updates.

For the **+** menu, put `frabhand` on Herdr's PATH, copy the [icon](assets/frabhand.svg) to
`~/.config/herdr-app/my-icons/frabhand.svg` and merge this entry into `~/.config/herdr-app/programs.json`:

```json
{"programs":{"frabhand":{"name":"frabhand","icon":"my-icons/frabhand.svg","tint":false,"run":["frabhand"]}}}
```

The [optional Linux patch](../scripts/herdr-agent-titles.patch) targets an existing `herdr-agent` bridge with
`hand_title`, not Herdr itself. Check compatibility first, then apply once and restart the client:

```sh
patch --dry-run -N -F 0 ~/.local/bin/herdr-agent < scripts/herdr-agent-titles.patch
patch -N -F 0 -b ~/.local/bin/herdr-agent < scripts/herdr-agent-titles.patch
```

## Usage and limits

`/usage` shows session costs. `frabhand stats --all --by-model --days 30` reports project and daily totals
in UTC. External Codex and Claude Code usage follows event timestamps where available. Missing usage without
reported cost is unpriced, not free. `max_cost_usd` includes titles and suggestions but is a local check
before requests. **An in-flight request can exceed it.** Use provider-side budgets for hard limits.

Anthropic prompt-cache refresh is off by default. `"cache_keepalive_s": 240` permits extra billable requests
while a command runs. `cache_keepalive_max` limits refreshes per response (0 disables them). A miss or failure
stops refreshes; unknown savings or a positive `max_cost_usd` prevent them.

For a recognized ChatGPT plan limit, frabhand waits until reset or polls every 60 seconds if the time is
unknown. It retries only the blocked request, for at most 5 hours 5 minutes or a shorter `retry_budget_s`.
Keep the process running; Ctrl+C cancels. Disable with `--no-auto-resume` or `"auto_resume_usage_limit": false`.
API-key quota errors are not polled.

### Earned Codex reset credits

Automatic redemption is off by default. `/auto-reset` shows status. `/auto-reset on` asks for consent for
the current account and workspace; use `/auto-reset off` to revoke it. The shell equivalents are
`frabhand auto-reset status`, `on` and `off`. A recent Codex CLI must report an eligible credit with an expiry.
frabhand uses the Codex app server, not the credential file. Changing accounts requires fresh consent.

| Mode | When a credit may be used |
| --- | --- |
| Running interactive terminal | During the last five minutes before the **credit** expires |
| `frabhand auto-reset watch-once` | At 5% or less remaining in the current five-hour **usage window** |

The foreground watcher checks every 10 seconds and uses at most one credit, the earliest expiring at startup.
It stops on an account or window change, a prior reset or revoked consent. Ctrl+C stops only the watcher.
No background service is installed. Revocation cannot cancel an already submitted redemption.

## Local housekeeping

- `frabhand storage` reports bytes by category in the active home, excluding sibling profiles.
- `frabhand gc --dry-run --older-than 30d` previews cleanup. **Omitting `--dry-run` deletes data.** Age applies
  to Trash and old command outputs. Legacy standalone traces with neither a live session nor a Trash entry
  are removed regardless of age. `gc --days 0` is not Trash-only.
- `frabhand trace --request N` reconstructs a request; `frabhand trace --verify` checks integrity. Keep
  `image-blobs/` and the ordered trace with the session. Logs may contain sensitive project data.
- `frabhand export-settings > preferences.json` saves portable preferences without credentials, connections,
  hook commands, project paths or arbitrary request options.

## License

[MIT License](../LICENSE) · [Third-party notices](../THIRD_PARTY_NOTICES.md) · [Security](../SECURITY.md)

---

[Development and CI](ci.md) · [Native releases](releasing.md)

[copilot]: https://github.com/microsoft/FreeHand/blob/d99e89f386375084ed0730e6e27992e6f3c260c5/docs/copilot.md
