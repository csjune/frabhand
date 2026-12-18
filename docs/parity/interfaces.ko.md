# 부록: Python Freehand / Rust frabhand 인터페이스 대조표

[보고서](README.ko.md) · [컨텍스트 수치 차이 279건](context-windows.csv) · 기준 `079eaa0`

## CLI

양쪽 `--help`를 같은 작업 폴더에서 수집한 후 파서 선언을 대조했다. `--help`와 짧은 이름은 제외했다.
기능이 같은 별칭도 아래에는 실제 입력 가능한 표기로 남겼다. 위치 인수나 기본값까지 같다는 의미는 아니다.
`freehand`와 `frabhand`는 첫 인수로 첫 메시지도 받을 수 있다. Python에서는 이 동작이 도움말에 드러나지 않는다.

| 위치 | 공통 긴 옵션 | Python만 | Rust만 |
|---|---|---|---|
| 최상위 | `--api-base`, `--api-key-env`, `--continue` | — | `--auth`, `--image`, `--line` |
| 최상위 (계속) | `--effort`, `--fork`, `--fork-session` | — | `--no-auto-resume`, `--no-snapshots`, `--no-stream` |
| 최상위 (계속) | `--json`, `--model`, `--print` | — | `--resume-pending`, `--snapshots`, `--steer` |
| 최상위 (계속) | `--provider`, `--resume`, `--version` | — | `--trust-project`, `--tui` |
| `login` | `--allow-plaintext`, `--default`, `--deployment` | — | `--location` |
| `login` (계속) | `--key-env`, `--new-account`, `--no-browser` | — | — |
| `login` (계속) | `--port`, `--project`, `--region` | — | — |
| `login` (계속) | `--resource` | — | — |
| `logout` | `--key-env` | — | — |
| `status` | — | — | — |
| `models` | `--catalog-url`, `--provider`, `--sync` | — | — |
| `skills` | — | — | — |
| `sessions` | `--all`, `--limit` | — | — |
| `sessions export` | `--all`, `--html`, `--limit`, `--output` | — | `--json` |
| `sessions rm` | `--all`, `--limit`, `--yes` | — | — |
| `mcp` | — | — | — |
| `mcp add` | `--env`, `--header`, `--persistent`, `--url` | — | — |
| `mcp tools` | `--json`, `--timeout` | — | — |
| `mcp call` | `--timeout` | — | `--json` |
| `mcp remove` | — | — | — |
| `mcp list` | — | — | — |
| `web` | `--background`, `--json`, `--no-open`, `--port` | — | `--no-browser` |
| `acp` | — | — | — |
| `trace` | `--output`, `--request`, `--verify` | — | — |
| `stats` | `--by-model`, `--days` | — | `--all` |
| `doctor` | — | — | — |
| `gc` | `--days`, `--dry-run` | — | — |
| `update` | — | — | `--manifest-path` |
| `check` | `--api-base`, `--api-key-env`, `--effort`, `--model`, `--provider` | — | — |

- Python `sessions`는 단일 파서라 `--html/-o/-y`가 여러 동작의 도움말에 같이 뜬다. 위 표는 실제 용도별로 배치했다.
- Rust에는 `sessions delete`(`rm`은 별칭), `rename`, `fork`, `trash`, `restore`가 있다.
- Rust 전용: `context info/trim/restore`, `snapshots list/diff/undo/rewind`, `worktree new/merge-back/remove`.
- `web --daemon`은 두 구현의 내부 옵션이다. `--no-open`과 Rust의 `--no-browser`는 같은 용도다.
- `mcp --url`은 도움말 예시에만 보이며 실제 위치는 `mcp add --url`이다.
- 근거: [Python argparse](../../FreeHand/src/freehand/cli.py#L1193), [Rust clap](../../src/main.rs#L43),
  [Rust MCP](../../src/mcp_cli.rs).

## 터미널

- 공통 메뉴 23개: `/context`, `/copy`, `/diff`, `/effort`, `/export`, `/fork`, `/help`, `/login`, `/logout`, `/mcp`,
  `/model`, `/mouse`, `/new`, `/quit`, `/rename`, `/resume`, `/skills`, `/status`, `/theme`, `/thinking`, `/undo`,
  `/usage`, `/vim`
- Rust 추가 메뉴: `/connection`, `/retry`, `/rewind`
- 공통 별칭: `/branch`, `/exit`, `/clear`. `/rewind`의 동등 기능은 Python에도 Esc 두 번으로 있다.

## 사용자 설정에서 새 세션으로 전달되는 키

Python `USER_SETTINGS`에 별도 처리되는 `provider`, `gateway`를 더했다. Rust는 `Settings`와
펼쳐진 `RequestSettings`, `RetrySettings`, `RuntimeSettings`에서 내부 `connection_id`를 뺐다.
`P/R`은 각 경로가 **이 키를 입력으로 직접 읽는다**는 뜻이다. 웹·터미널이 별도로 읽거나,
기존 세션에서 런타임이 해석하는 키까지 모두 합한 표가 아니다. `—`는 해당 경로에 없다는 뜻이다.

| 키 | Python 새 세션 | Rust 새 세션 | Python 연결별 | Rust 연결별 |
|---|:---:|:---:|:---:|:---:|
| `accounts` | — | ✓ | — | ✓ |
| `api_base` | ✓ | ✓ | ✓ | ✓ |
| `api_key_env` | ✓ | ✓ | ✓ | ✓ |
| `auth` | ✓ | ✓ | ✓ | ✓ |
| `auto_resume_usage_limit` | ✓ | ✓ | — | — |
| `bash_timeout_s` | ✓ | ✓ | — | ✓ |
| `compaction` | ✓ | ✓ | — | ✓ |
| `context_window` | ✓ | ✓ | ✓ | ✓ |
| `gateway` | ✓ | ✓ | ✓ | ✓ |
| `image_max_bytes` | — | ✓ | — | — |
| `keep_reasoning_items` | — | ✓ | — | — |
| `max_cost_usd` | — | ✓ | — | — |
| `max_output_tokens` | ✓ | ✓ | ✓ | ✓ |
| `max_turns` | — | ✓ | — | — |
| `mid_turn_steering` | — | ✓ | — | — |
| `model` | ✓ | ✓ | ✓ | ✓ |
| `model_options` | ✓ | ✓ | ✓ | ✓ |
| `next_question` | ✓ | — | — | — |
| `parallel_tool_calls` | — | ✓ | — | — |
| `pricing_per_token` | — | ✓ | — | — |
| `progress_updates` | ✓ | ✓ | — | — |
| `prompt_cache_key` | — | ✓ | — | — |
| `provider` | ✓ | ✓ | ✓ | ✓ |
| `reasoning_effort` | ✓ | ✓ | ✓ | ✓ |
| `reasoning_summary` | — | ✓ | — | — |
| `request_extra` | ✓ | ✓ | ✓ | ✓ |
| `request_max_retries` | ✓ | ✓ | — | ✓ |
| `retry_budget_s` | ✓ | ✓ | — | ✓ |
| `send_reasoning` | ✓ | ✓ | — | — |
| `service_tier` | ✓ | ✓ | ✓ | ✓ |
| `shell_environment_policy` | ✓ | ✓ | — | ✓ |
| `snapshots` | — | ✓ | — | — |
| `status_line` | — | ✓ | — | — |
| `stream` | — | ✓ | — | — |
| `stream_idle_timeout_ms` | ✓ | ✓ | — | ✓ |
| `stream_max_retries` | ✓ | ✓ | — | ✓ |
| `tool_output_max_chars` | — | ✓ | — | — |
| `unbounded_connection_retries` | ✓ | ✓ | — | ✓ |

- `next_question`은 Rust에서도 웹에서 별도로 사용한다. `snapshots` 등은 세션 설정과 UI 경로를 구분해 해석해야 한다.
- `accounts`는 Python에서 `gateway.accounts`로도 전달된다. 최상위 키 처리와 다르다.
- `model_options` 하위 키는 공통: `context_window`, `max_output_tokens`, `reasoning_effort`, `request_extra`, `service_tier`.
- 근거: [Python 설정](../../FreeHand/src/freehand/session.py#L46), [Python 프로필](../../FreeHand/src/freehand/session.py#L244),
  [Rust 설정](../../src/config.rs#L74), [Rust 프로필](../../src/connections.rs#L10).

### 양쪽에서 식별되는 서비스 프리셋

`anthropic`, `azure`, `azure-claude`, `bedrock`, `bedrock-openai`, `deepseek`, `gemini`, `groq`, `kimi`,
`kimi-cn`, `minimax`, `minimax-cn`, `mistral`, `openai`, `openrouter`, `qwen`, `qwen-cn`, `vertex`,
`vertex-claude`, `xai`, `zai`, `zhipu`

Rust의 `vertex`와 `vertex-claude`는 별도 로그인 분기다. 이 표는 각 웹 폼에 같은 버튼이 있다는 뜻이 아니다.
ChatGPT·Copilot 및 임의 호환 주소는 별도 경로이므로 22개 계산에 넣지 않았다.

## 웹 API 작업 대응

동일 작업에 쓰는 대표 경로다. `{id}`는 세션 ID이며, HTTP 메서드·쿼리·본문·응답은 호환을 가정하면 안 된다.
아래 경로의 공통 접두사 `/api/`는 생략했다.

| 작업 | Python | Rust |
|---|---|---|
| 상태, 이벤트 | `state`, `sessions/{id}/events` | `status`, `events` |
| 전송, 중지 | `sessions/{id}/message`, `…/interrupt` | `run`, `steer`, `stop` |
| 대기 취소·복원 | `sessions/{id}/unqueue` 및 초안 처리 | `queue/remove`, `queue/return` |
| 모델 선택 | `sessions/{id}/config` | `sessions` + `action=model` |
| 모델 목록 | `models`, `sessions/{id}/models` | `models?session=…`, `models?connection=…` |
| 연결 | `workbench/connections`, `workbench/connection`, `workbench/connection-models` | `connections` + operation |
| 로그인 | `login`, `provider`, `logout` | `auth` |
| 포크·이름·삭제 | `sessions/{id}/branch`, `…/title`, `…/delete` | `sessions` + `fork/rename/delete` |
| 되감기 | `sessions/{id}/rewind-preview`, `…/rewind`, `…/put-back` | `sessions` + `snapshot-paths/rewind/put-back` |
| 문맥·내보내기 | `sessions/{id}/context`, `…/export` | `sessions` + `context/export` |
| 초안·읽음 | `workbench/state` | `draft`, `activity` |
| 모델 후속 질문 | `sessions/{id}/suggestion` | `suggestion` |
| 작업 폴더 및 스크립트 | `workbench/workspaces`, `workbench/scripts` | `workspaces`, `workbench/scripts` |
| Git | `workbench/git`, `…/git-commit`, `…/git-diff` | `workbench/git` + action |
| 파일 보기 | `sessions/{id}/file-preview`, `…/pdf`, `workbench/csv` | `workbench/file` |
| 사용량 | `workbench/usage`, `workbench/limits` | `usage`, `limits` |
| 서비스 상태 | `workbench/health`, `ping` | `ping` |
| 터미널 | `workbench/terminals`, `workbench/terminal` | `workbench/terminals` (Unix) |
| 스킬과 MCP | `workbench/skills`, `workbench/skill`, `mcp`, `mcp/{name}/tools` | `tools` (관리 범위 상이) |

### Python 웹 라우터에서 확인한 경로 묶음

`/api/` 뒤에 아래 경로가 붙는다. 파일 및 티켓의 동적 경로는 별도로 관리된다.

- **GET**: `archived`, `commands`, `files`, `mcp/{name}/tools`, `model-icons/{id}.svg`, `models`, `ping`,
  `search`, `sessions/{id}`, `settings`, `state`, `ticket`, `workbench/bootstrap.js`
- **GET sessions/{id}/**: `changes`, `context`, `download`, `events`, `export`, `file`, `file-info`,
  `file-preview`, `images/{file}`, `models`, `pdf`, `queued-images/{file}`, `rewind-preview`
- **POST**: `login`, `logout`, `mcp`, `model-icons`, `projects`, `provider`, `sessions`, `settings`, `shutdown`, `trust`
- **POST sessions/{id}/**: `branch`, `config`, `delete`, `file-action`, `flag`, `interrupt`, `message`,
  `put-back`, `revert-files`, `rewind`, `shell`, `suggestion`, `title`, `undo`, `unqueue`
- **GET workbench/**: `advanced`, `connections`, `csv`, `files`, `git`, `git-commit`, `git-diff`, `git-summary`,
  `health`, `limits`, `model-metadata`, `scripts`, `skills`, `state`, `tasks`, `terminals`, `trash`, `usage`,
  `workspaces`
- **POST workbench/**: `advanced`, `cleanup`, `connection`, `connection-models`, `editor`, `endpoint-key`, `git`,
  `limits-install`, `open-folder`, `promote`, `purge`, `repair-config`, `restore`, `save-as`, `scripts`, `skill`,
  `state`, `terminal`

[Python server](../../FreeHand/src/freehand/server.py#L847) · [Python workbench](../../FreeHand/src/freehand/workbench.py#L330)

### Rust 웹 라우터 등록 경로

| 경로 | 메서드 |
|---|---|
| `/api/status` | GET |
| `/api/ping` | GET |
| `/api/shutdown` | POST |
| `/api/run` | POST |
| `/api/stop` | POST |
| `/api/steer` | POST |
| `/api/workbench/files` | GET |
| `/api/workbench/file` | GET |
| `/api/workbench/download` | GET |
| `/api/workbench/file-action` | POST |
| `/api/workbench/git` | GET, POST |
| `/api/history` | GET |
| `/api/events` | GET |
| `/api/sessions` | POST |
| `/api/search` | GET |
| `/api/activity` | GET, POST |
| `/api/draft` | GET, POST |
| `/api/settings` | GET, POST |
| `/api/models` | GET |
| `/api/connections` | GET, POST |
| `/api/auth` | GET, POST |
| `/api/tools` | GET, POST |
| `/api/suggestion` | POST |
| `/api/completions` | GET |
| `/api/usage` | GET |
| `/api/limits` | GET, POST |
| `/api/limits/reset-automation` | POST |
| `/api/trust` | POST |
| `/api/workbench/copy-files` | POST |
| `/api/projects` | GET, POST |
| `/api/workspaces` | GET, POST |
| `/api/workbench/scripts` | GET, POST |
| `/api/queue/remove` | POST |
| `/api/queue/return` | POST |
| `/api/snapshots` | GET |
| `/api/snapshots/undo` | POST |
| `/api/workbench/terminals` | GET, POST (Unix) |

[Rust router](../../src/web.rs#L224) · [Rust 작업 처리](../../src/web_state.rs#L73)

경로 수로 기능 수를 비교하지 않았다. 예를 들어 Rust의 단일 `sessions` POST가 여러 Python 경로에 대응한다.
