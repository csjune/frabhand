# Python Freehand와 Rust frabhand 동작 비교

기준 커밋 `079eaa0` · Python `0.1.5` · Rust `0.1.0` · Windows x86-64 · 2026-12-12

[CLI·설정·웹 API 대조표](interfaces.ko.md) · [컨텍스트 한도가 다른 모델 ID 279개](context-windows.csv)
[원본 터미널 문제와 재현 방법](upstream-issues.ko.md)


## 후속 확인: Linux 터미널

아래 초기 대조표는 당시 버전 기준이다. 현재의 [자동 제목 동작](../rust.md#automatic-session-titles)은
세션을 재개한 뒤 성공한 작업에도 적용되며, 이전 FreeHand 세션의 제목 출처도 확인한다.

**컨텍스트 편집 연출을 이식했다.** [원본 meter.py](../../FreeHand/src/freehand/meter.py)의
215프레임(30fps 기준) 타이밍을 [Rust 렌더러](../../src/terminal/meter/slam.rs)에 적용했다. `original`은
약 7.17초 동안 입력창 위 4줄에서 재생한다. [속도 설정](../rust.md#context-edit-animations)도 지원한다.

- 96×36 tmux 터미널에서 로컬 모의 서버가 90,000 입력 토큰을 보고하도록 하고 긴 답변을 짧게 바꿨다.
  FreeHand `f0e2395`와 frabhand 모두 모델의 도구 편집은 -85%, 수동 편집은 -87%로 표시했다.
  두 앱의 환경 정보·메시지 형식이 다르므로 같은 질문으로 시작해도 추정 토큰 수 자체는 다를 수 있다.
- [비교 검사](../../tests/terminal_parity/compare.py)는 앱별 실제 기록을 원본 `estimate_tokens`에 넣어
  표시값을 확인한다. 원본과 달리 frabhand가 도구 실행 전에 저장하는 아직 과금되지 않은 응답과 도구
  호출은 편집 전후에 그대로인 경우에만 계산에서 제외한다. 연출이 끝나면 편집 결과와 이후 출력이
  순서대로 표시되는지, 완료 전 취소와 스크롤·창 크기 변경 시 초안이 보존되는지도 확인한다.

## 먼저 확인할 차이

**새 대화에서 마지막으로 선택한 모델을 기억하는 기능은 이식됐다.** 현재 기본 연결에서 명시적으로 고른
모델에 한한다. 추론 강도, 이전 세션의 임시 옵션, 연결 설정의 저장 범위는 아직 다르다.

| 우선순위 | 확인한 차이 | 사용자 영향 | 권장 조치 |
|---|---|---|---|
| 1 | `-c --api-base B`를 Python은 무시하지만 Rust는 적용·저장 | 과거 대화가 다른 서버로 전송될 수 있음 | 기본은 기존 연결 유지. 이전을 원하면 명시적 전환·확인 제공 |
| 1 | `/effort low` 후 재시작하면 Rust는 이전 기본값으로 복귀 | 모델만 기억하고 추론 강도는 기억하지 않음 | 모델과 같은 활성 연결 보호·저장 정책 사용 |
| 1 | 내장 ID 5,142개 중 279개에서 컨텍스트 한도 불일치 | 표시되는 남은 용량 및 요약 시점 차이 | 한도 출처·우선순위 통일. 실측 확인 없이 큰 값을 정답으로 간주하지 말 것 |
| 1 | `-c --model B` 다음 `-c`에서 Python은 A, Rust는 B | 일회성 옵션이 기존 세션에 남음 | 임시 실행 옵션과 명시적 변경을 분리 |
| 1 | `-c --fork -p`가 Python에서는 기존 대화를 이어감 | 원본을 보존한다고 생각하고 수정할 수 있음 | Rust의 복제 동작 유지, Python에서는 명시적 복제 또는 오류 처리 |
| 1 | Python 프로필 동기화가 Rust 전용 중첩 키를 제외 | 백엔드를 바꿔 쓰면 연결별 설정이 달라질 수 있음 | 양쪽에 공통 스키마 또는 알 수 없는 키 보존 정책 적용 |
| 2 | Python은 범위 밖 Bash 제한 시간을 거부, Rust는 보정 후 실행 | 같은 도구 입력이 한쪽에서만 실행됨 | 범위 검증과 오류 반환 일치 |
| 2 | Rust의 64,000자 입력 제한과 출력 캡처 상한 | 붙여넣은 요청이나 긴 로그의 뒷부분 누락 가능 | 잘림을 명시하고 전체 입력·로그 보존 경로 제공 |
| 2 | Rust 웹은 잘못된 설정으로 시작할 때 복구 패널에 도달하기 어려움 | 설정 오류 후 수동 편집 필요 | 정상 설정 파싱 없이 여는 진단·복구 화면 추가 |

우선순위는 위험도와 사용 빈도에 따른 제안이다. **차이 자체가 버그라는 뜻은 아니다.** 예를 들어 Rust의
명시적 포크, 응답 중 모델 예약, Windows 지원은 유지할 이유가 충분하다.

### 수치로 확인한 범위

| 대조 대상 | 결과 |
|---|---|
| 캐시가 없는 내장 모델 ID 5,142개 | 동일한 수치 4,651 · 서로 다른 수치 279 · 양쪽 모두 미상 212 |
| 한도가 다른 279개 | Rust가 더 작음 201 · 더 큼 78 · 한쪽만 미상인 경우 0 |
| 추론 단계 테이블 303개, 7,853개 행 | 같은 표를 넣었을 때 제공 단계와 순서 불일치 0. 호스트 접미사 매핑도 동일 |
| 내장 단가표 | 52개 모델의 키와 값 모두 동일. 실제 청구액이나 외부 가격의 최신성을 검증한 것은 아님 |
| 서비스 프리셋 | 양쪽 22개 이름 동일. Rust Vertex 2종은 별도 처리. 폼·인증 방식은 다름 |
| 기본 슬래시 메뉴 | 공통 23개 · Rust 추가 3개 · 별칭과 사용자 정의 명령 제외 |
| 연결 프로필 키 | 공통 12개 · Rust 추가 9개 |
| Chat Completions 모의 요청 | 모델 이름 10종의 `messages`, `tools` 제외 본문 필드가 해당 테스트 설정에서 일치 |

### 모델 한도 예시 (토큰)

| 모델 ID | Python | Rust | Rust − Python |
|---|---:|---:|---:|
| `gpt-6.1-sol` | 500,000 | 1,050,000 | +550,000 |
| `gpt-6.2-sol` | 1,050,000 | 1,000,000 | −50,000 |
| `gpt-6-astra` | 272,000 | 1,050,000 | +778,000 |
| `gpt-5.6-sol` | 272,000 | 262,144 | −9,856 |
| `claude-sonnet-4-6` | 1,000,000 | 200,000 | −800,000 |
| `deepseek-v4-pro` | 1,048,576 | 128,000 | −920,576 |
| `glm-5.3` | 1,048,576 | 131,072 | −917,504 |

Python은 정확한 캐시 값 다음에 수동 표 `CONTEXT_WINDOWS`를 우선한다. Rust는 캐시의 모델 ID 및 기본 이름,
번들 메타데이터의 ID 및 기본 이름을 먼저 사용하고 일부 GPT 계열에 대체값을 적용한다. 두 구현은 같은
`model-metadata.json`을 사용해도 결론이 다르다. 설정에 명시한 `context_window`, 모델별 옵션, 실시간
캐시로 숫자가 바뀔 수 있다. 이 표는 공급자 보증 한도나 사용자 현재 설정이 아니다.

## 상세 대조

**실측**은 임시 설정·실행 파일·Python 함수·로컬 모의 API로 확인한 내용이다. 나머지는 코드와 도움말을
대조했다. 근거 링크의 `P`는 `src/freehand`, `R`은 `rust/src`를 뜻한다.

목차: [모델·설정](#models) · [CLI](#cli) · [세션](#sessions) · [터미널](#terminal) · [웹](#web) ·
[런타임](#runtime) · [배포](#build) · [검증 조건](#methods)

<a id="models"></a>

### 1. 모델 선택과 설정

**M01 · 새 모델 기본값**

- Python: `/model` 선택 후 현재 세션과 활성 연결의 새 대화 기본값을 저장
- Rust: `079eaa0`에서 같은 동작 이식. 전환 적용 후 저장하며 비활성 연결은 제외
- 근거: [P:session.py:304][s1] [R:connections.rs:209][s2] [R:session.rs:371][s3]

**M02 · 터미널 추론 강도**

- Python: `/effort`도 `set_config`를 거쳐 새 대화에 반영
- Rust: 세션 파일만 갱신. **실측**: 기본 high → low 선택 → 새 프로세스 high
- 근거: [P:ui.py:2441][s4] [R:interactive.rs:229][s5]

**M03 · 웹 추론 강도**

- Python: 웹에서 기존 대화의 모델과 추론 강도 모두 기본값 저장 대상
- Rust: 기존 대화에서 강도만 고르면 세션 전용. 세션 미선택 시 전역 설정 경로는 별도
- 근거: [P:control.py:1088][s6] [R:web_state.rs:73][s7] [R:web.js:955][s8]

**M04 · 새 대화 생성**

- Python: `/new`는 현재 전역 설정을 다시 읽고 시작 옵션과 권한을 합침
- Rust: 기존 세션의 `Config`를 그대로 복제. 과거 세션의 모델·주소·강도 등이 새 대화에도 남을 수 있음
- 근거: [P:ui.py:2536][s9] [R:interactive.rs:264][s10]

**M05 · 재개할 때 모델 지정**

- Python: 재개 시 `--model`은 그 실행에만 덮어씀
- Rust: 모델 변경을 `switch_config`로 기존 세션 파일에 기록. **실측** A→B→B. 전역 기본값은 바뀌지 않음
- 근거: [P:ui.py:3313][s11] [R:main.rs:476][s12]

**M06 · 재개할 때 연결 지정**

- Python: 재개 시 `--provider`, `--api-base`, `--api-key-env` 무시·경고
- Rust: 해당 옵션과 `--auth`를 적용하고 필요한 경우 기록 형식 변환. **실측** 주소 B에 다음 요청과 이후 요청이 전송됨
- 근거: [P:cli.py:595][s13] [P:cli.py:703][s14] [R:main.rs:464][s15]

**M07 · Chat Completions 기본값**

- Python: `--provider openai-chat` 직접 지정 시 `--api-base`와 `--model` 필수
- Rust: 제공자 기본 주소 및 `gpt-6.2-sol` 대체값 존재. 자격 증명 확인은 별개
- 근거: [P:cli.py:1354][s16] [R:config.rs:30][s17]

**M08 · 모델 오타 방지**

- Python: `/model NAME`이 알려진 목록에 없으면 가까운 이름·강행·취소를 안내
- Rust: 이름 형식과 설정 유효성 검증 후 적용. 목록 기반 오타 확인 단계 없음
- 근거: [P:ui.py:2402][s18] [R:models.rs:173][s19]

**M09 · 직접 입력한 모델명**

- Python: 직접 입력한 새 이름을 해당 터미널 캐시에 추가
- Rust: 수동 입력을 허용하지만 선택만으로 공급자 발견 목록에 영구 추가하지 않음
- 근거: [P:ui.py:2395][s20] [R:terminal/model_cache.rs:77][s21]

**M10 · 터미널 모델 캐시 식별자**

- Python: 터미널 자체 캐시는 제공자와 주소 기준. 공용 발견 캐시는 별도 인증·주소 키 사용
- Rust: 터미널 캐시에 연결 ID를 포함한 연결 식별자 사용. 로그인 변경 시 캐시 초기화 경로 존재
- 근거: [P:ui.py:3007][s22] [P:ui.py:3053][s23] [R:terminal/model_cache.rs:40][s24]

**M11 · 갱신 주기와 화면**

- Python: 공용 백그라운드 목록 유효 시간 600초. 터미널 객체의 목록이 우선 반환될 수 있음
- Rust: 600초 후 비동기 갱신. 열린 목록은 커서가 움직이지 않도록 순서 유지
- 근거: [P:ui.py:3046][s25] [R:terminal/model_cache.rs:12][s26] [R:terminal/model_cache.rs:104][s27]

**M12 · 응답 중 모델 선택**

- Python: 응답 중 터미널 Alt+P는 끝난 뒤 전환하라는 안내
- Rust: 응답 중 Alt+P·`/model`로 마지막 유효 선택 예약. 대기 메시지 전 적용
- 근거: [P:tui.py:1132][s28] [R:terminal.rs:1249][s29] [R:terminal.rs:2112][s30]

**M13 · 강도 보정 알림**

- Python: 모델 변경으로 추론 단계가 보정되면 이전 값과 새 값을 출력
- Rust: 일반 `/model NAME` 성공 문구는 모델명 중심. 보정은 내부에서 실행
- 근거: [P:ui.py:2434][s31] [R:interactive.rs:195][s32] [R:models.rs:136][s33]

**M14 · 웹 예약 설정**

- Python: 웹은 진행 중 구성 변경을 키별로 모아 둠
- Rust: 모델·강도·연결은 목표 설정 객체 하나로 예약. 강도만 바꿀 때 기존 모델 선택 의도를 유지
- 근거: [P:control.py:1088][s6] [R:web_state.rs:73][s7]

**M15 · 재개 시 모델 옵션 계산**

- Python: CLI/웹 `/model` 경로와 달리 재개 오버라이드는 런타임 설정 사전에 직접 덮어씀
- Rust: 재개 `--model`은 `models::selection`에서 옵션·한도·단계 재계산
- 근거: [P:ui.py:3313][s11] [R:main.rs:476][s12]

**M16 · 컨텍스트 최대치**

- Python: 고정 한도표 우선. 정확한 ID의 캐시를 조회
- Rust: 기본 모델 이름의 캐시도 조회하고 번들 데이터 우선. **실측** 279개 불일치
- 근거: [P:session.py:121][s34] [P:session.py:512][s35] [R:models.rs:158][s36]

**M17 · 연결별 저장 범위**

- Python: 연결 단위 설정 12개
- Rust: 21개. 추가 키는 `accounts`, `bash_timeout_s`, `compaction`, `retry_budget_s`, 요청·스트림 재시도, 무제한 재시도, 스트림 유휴 시간, 셸
  환경 정책
- 근거: [P:session.py:244][s37] [R:connections.rs:10][s38]

**M18 · 프로필 동기화**

- Python: `sync_connection`은 활성 프로필의 config를 허용 목록으로 재생성
- Rust: 명시적 모델 저장은 최상위 모델과 해당 프로필의 모델 필드만 수정. **실측** Python 동기화에서 중첩 키 3개 제외. 최상위 삭제는 아님
- 근거: [P:session.py:247][s39] [R:connections.rs:209][s2]

**M19 · 사용자 설정 전달**

- Python: 새 세션에 전달되는 키를 `USER_SETTINGS`로 제한. 런타임이 아는 키와 다름
- Rust: `Settings`의 필드를 직접 읽음. **실측** 전역 `stream=false`, `parallel_tool_calls=false`, `prompt_cache_key=false`,
  `reasoning_summary=detailed`가 Rust 요청에만 반영
- 근거: [P:session.py:46][s40] [P:session.py:531][s41] [R:config.rs:74][s42] [R:provider.rs:405][s43]

**M20 · 모델 기본값 저장**

- Python: 모델별 기본값 묶음을 매 세션에 저장
- Rust: `model_options` 또는 명시적 컨텍스트 한도가 있을 때만 `model_defaults`를 구성
- 근거: [P:session.py:559][s44] [R:config.rs:340][s45]

**M21 · 연결 검증**

- Python: 웹 연결 검증 시 Anthropic `auth=none` 거절, 프로필 크기 검사
- Rust: 같은 금지 분기는 없음. **실측** 로컬 Anthropic 모의 서버에 무인증 요청 성공. 실제 서비스의 허용 여부와 무관
- 근거: [P:connections.py:156][s46] [R:config.rs:356][s47] [R:provider.rs:586][s48]

**M22 · 터미널 설정 저장**

- Python: Python이 수동 관리하는 UI 설정 일부도 연결 프로필 동기화를 동반
- Rust: Rust 터미널의 테마·마우스 등은 해당 설정 키를 직접 편집
- 근거: [P:session.py:295][s49] [P:ui.py:2487][s50] [R:interactive.rs:69][s51]

<a id="cli"></a>

### 2. 명령행·실행·세션 수명

**C01 · Windows**

- Python: Windows 네이티브에서 도움말·버전 외 실행 차단. WSL2 안내
- Rust: Windows에서 네이티브 CLI 사용. Git Bash를 탐색
- 근거: [P:cli.py:1195][s52] [R:tool.rs:19][s53]

**C02 · 실행 화면**

- Python: 기본 대화형 UI는 prompt_toolkit 기반
- Rust: TTY에서는 전체 화면, 파이프 등에서는 줄 입력. `--line`, `--tui` 명시 가능
- 근거: [P:cli.py:687][s54] [R:main.rs:1247][s55]

**C03 · 최상위 옵션**

- Python: Python에만 있는 최상위 긴 옵션 없음
- Rust: 전용 긴 옵션 11개. 예: `--auth`, `--steer`, `--image`, `--no-stream`, `--resume-pending`
- 근거: [P:cli.py:1206][s56] [R:main.rs:43][s57]

**C04 · 헤드리스 포크**

- Python: `--fork`는 대화형 재개에서 처리. **실측** `-c --fork -p`는 원본 세션 한 개 유지
- Rust: 헤드리스도 복제. **실측** 같은 시나리오에서 세션 두 개 생성
- 근거: [P:cli.py:694][s58] [P:cli.py:1367][s59] [R:main.rs:461][s60]

**C05 · 재개할 세션 선택**

- Python: `--resume` 선택은 검색 가능한 UI. 지정 ID가 유일하지 않으면 대화형 경로에서 새 세션으로 갈 수 있음
- Rust: CLI 시작 시 번호 또는 ID를 줄 입력으로 선택. `--resume ID` 검색 실패는 오류
- 근거: [P:cli.py:665][s61] [R:main.rs:408][s62]

**C06 · JSON 종료 상태**

- Python: 이어서 실행한 `-p --json` 성공 시 `result.status=replied`
- Rust: **실측** 새 실행과 재개 모두 성공 시 `done`. 이벤트의 기본 필드명은 같아도 상태 문자열은 다름
- 근거: [P:ui.py:3324][s63] [R:agent.rs:341][s64]

**C07 · 세션 관리 명령**

- Python: `sessions list/export/rm`. 대화형 포크 및 이름 변경은 별도
- Rust: CLI에 rename, fork, trash, restore, delete 별도 하위 명령
- 근거: [P:cli.py:713][s65] [R:main.rs:316][s66]

**C08 · 내보내기**

- Python: 세션 내보내기는 Markdown·HTML
- Rust: CLI `sessions export --json` 추가
- 근거: [P:cli.py:713][s65] [R:main.rs:319][s67]

**C09 · 로그인 상태 출력**

- Python: `status`는 로그인·키 상태를 사람이 읽는 안내로 출력
- Rust: 일반 `status`는 JSON. `--provider copilot status`는 텍스트
- 근거: [P:cli.py:329][s68] [R:main.rs:859][s69]

**C10 · 통계 범위**

- Python: `stats`는 Python 세션 전반과 외부 Codex·Claude Code 로그를 텍스트 보고
- Rust: Rust 세션은 기본 현재 폴더, `--all`로 확대. 외부 로그도 읽음. JSON 출력
- 근거: [P:stats.py:69][s70] [P:stats.py:125][s71] [R:maintenance.rs:421][s72]

**C11 · 요청 검증**

- Python: 기본 `trace`는 호출·실패·편집 요약, 요청 재구성 지원
- Rust: 기본은 세션의 추적 원문, `--verify`는 저장된 본문 해시를 검사
- 근거: [P:cli.py:752][s73] [R:main.rs:1126][s74]

**C12 · 업데이트**

- Python: `update`는 uv·pipx·pip 중 설치 방식 탐색
- Rust: Rust 소스에서 재빌드·설치. `--manifest-path` 제공
- 근거: [P:cli.py:1167][s75] [R:main.rs:968][s76]

**C13 · 연결 검사**

- Python: `check`의 ChatGPT 경로는 목록을 보고 검사 모델을 고름
- Rust: 설정과 옵션을 바탕으로 검사 세션 생성. 최대 4회, 스냅샷·사용량 자동재개 끔
- 근거: [P:cli.py:435][s77] [R:main.rs:932][s78]

**C14 · 프로젝트 신뢰 질문**

- Python: 프로젝트 신뢰 판단이 없으면 대화형 시작 시 질문 경로
- Rust: 루트 또는 현재 폴더에 지시 파일이 있고 표준 입력이 터미널일 때 질문. `--trust-project` 지원
- 근거: [P:cli.py:699][s79] [R:main.rs:499][s80]

**C15 · 헤드리스 신뢰 경고**

- Python: 프로젝트 파일·스킬이 있지만 신뢰하지 않은 헤드리스 실행에 경고
- Rust: `find_config`의 헤드리스 경로는 신뢰 플래그에 따라 제외. 동일한 경고 경로 없음
- 근거: [P:cli.py:604][s81] [R:main.rs:499][s80]

**C16 · 미완료 턴**

- Python: 미완료 상태용 독립 `--resume-pending` 없음
- Rust: 저장된 미완료 턴을 사용자 메시지 추가 없이 재시도 가능
- 근거: [P:cli.py:1193][s82] [R:main.rs:1236][s83]

**C17 · 웹과 로그인 옵션**

- Python: `web --no-open`, `login --region` 등
- Rust: 웹에서 `--no-browser` 별칭 추가. Vertex에 `login --location` 추가
- 근거: [P:cli.py:1237][s84] [R:main.rs:129][s85] [R:main.rs:238][s86]

<a id="sessions"></a>

### 3. 세션 파일, 문맥 및 복구

**S01 · 세션 ID와 경로**

- Python: `$FREEHAND_HOME/sessions/날짜-시간-짧은ID`
- Rust: `rust-sessions/유닉스초-UUID`. 자동 상호 이전 없음
- 근거: [P:session.py:571][s87] [R:session.rs:271][s88]

**S02 · 세션 메타데이터**

- Python: `session.json`에 ISO 시각·대화형 여부·프로젝트·워크트리 등, 실행 상태는 `.state/meta.json`
- Rust: `session.json`에 초 단위 시각, 누적 사용량, 상태, 핀, 아카이브 등을 함께 보관
- 근거: [P:session.py:594][s89] [R:session.rs:83][s90]

**S03 · 파일 구성**

- Python: 첫 헤드리스 요청은 `task.md`, `log/journal.jsonl`, `log/result.md`와 `.state` 파일
- Rust: **실측** 세션 루트의 `transcript.json`, `session.json`, `trace.jsonl` 등 사용
- 근거: [P:cli.py:620][s91] [R:session.rs:359][s92]

**S04 · 세션 설정 호환**

- Python: 세션 설정은 `workdir`, `project_instructions`, `gateway` 사용
- Rust: 작업 폴더는 세션 정보, `trusted`, `connection_gateway` 등 별도 스키마. 단순 디렉터리 복사로 호환 불가
- 근거: [P:session.py:531][s41] [R:config.rs:206][s93]

**S05 · 잠금 수명**

- Python: 세션 자문 잠금은 `.state/session.lock`을 작업 범위에서 획득
- Rust: `Session` 객체가 열린 동안 루트 `session.lock` 핸들 보유
- 근거: [P:runtime/agent.py:1640][s94] [R:session.rs:110][s95] [R:session.rs:314][s96]

**S06 · 요청 저장 방식**

- Python: `trace/{id}`의 내용 기반 조각·프레임으로 본문 재구성
- Rust: 세션 내부 `trace.jsonl`에 본문과 SHA-256 저장. 다른 도구로 읽으려면 포맷 변환 필요
- 근거: [P:runtime/calltrace.py:38][s97] [R:session.rs:583][s98]

**S07 · 휴지통과 작업공간**

- Python: `trash/`, `snapshots/`, `workspaces/`
- Rust: `rust-trash/`, `rust-snapshots/`, `rust-workspaces/`. 정리 및 복구 대상 분리
- 근거: [P:session.py:576][s99] [P:session.py:761][s100] [R:maintenance.rs:110][s101] [R:web_state.rs:1001][s102]

**S08 · 복제 제목**

- Python: 포크 제목에 `(branch)` 사용
- Rust: 포크 제목에 `(fork)` 사용
- 근거: [P:session.py:739][s103] [R:session.rs:548][s104]

**S09 · 대화형 호출 제한**

- Python: 기본 대화형 `max_turns=None`
- Rust: 기본 1,000회 한도. `max_turns`를 설정에서 읽고 루프에서 적용
- 근거: [P:session.py:554][s105] [R:config.rs:330][s106] [R:agent.rs:393][s107]

**S10 · 요약 전 기록**

- Python: 요약 전 원본을 `compaction-*.json`으로 보관
- Rust: `context-archives/` 아래 아카이브 체인, 경계·공급자·복구용 정보 저장
- 근거: [P:runtime/agent.py:1538][s108] [R:context.rs:289][s109] [R:context.rs:408][s110]

**S11 · 수동 문맥 관리**

- Python: 사용자용 별도 `context` 하위 명령 없음. `/context`는 편집기 실행
- Rust: `/context` 유지 외 `context info/trim/restore` 제공
- 근거: [P:ui.py:2516][s111] [R:main.rs:262][s112]

**S12 · 요약 예산 검증**

- Python: 예비·유지 토큰 설정은 0도 허용
- Rust: 웹 예산 검증은 지정값을 1~100,000,000으로 제한. 전체 파일 파서와 웹 검증은 다름
- 근거: [P:runtime/compaction.py:64][s113] [R:web_state.rs:542][s114]

**S13 · 스냅샷 저장**

- Python: 대화형 파일 복구, 전용 스냅샷 저장소가 Git 원본 객체를 빌려 쓰는 경로 존재
- Rust: 전용 Git 저장소 및 겹침 감지 잠금 파일, `snapshots` CLI와 헤드리스 켜기/끄기 제공
- 근거: [P:snapshots.py:199][s115] [R:snapshots.rs:84][s116] [R:main.rs:274][s117]

**S14 · 프롬프트 구성**

- Python: 시스템 프롬프트는 파일에서 읽고 대화형·웹별 부가 안내를 붙임
- Rust: 공통 `prompt.md`를 빌드에 포함하고 경로·이미지 표현 치환. 진행 안내는 요청 시 조건부 추가
- 근거: [P:session.py:581][s118] [R:session.rs:279][s119] [R:agent.rs:740][s120]

**S15 · 첫 메시지**

- Python: 첫 메시지에 OS 버전·셸과 `<mcp_servers>` 안내 사용
- Rust: OS·아키텍처 및 셸 구성 방식과 MCP 태그·문구가 다름
- 근거: [P:session.py:980][s121] [P:mcp.py:521][s122] [R:instructions.rs:37][s123]

**S16 · 기본 제목**

- Python: 세션 제목은 사용자 지정·자동 제목·첫 줄 대체 경로. 첫 줄 기본 절단 80자
- Rust: 첫 입력에서 100자까지 기본 제목으로 저장. 웹의 자동 생성은 별도 요청
- 근거: [P:session.py:665][s124] [R:agent.rs:260][s125] [R:web.js:156][s126]

<a id="terminal"></a>

### 4. 터미널 사용자 경험

**T01 · 테마**

- Python: 테마 자동 감지·재탐색과 UI 갱신 경로 존재
- Rust: `COLORFGBG`를 기준으로 밝은 배경을 판단하는 자체 팔레트
- 근거: [P:ui.py:2474][s127] [P:terminal_theme.py:1][s128] [R:terminal/layout.rs:143][s129]

**T02 · Vim**

- Python: prompt_toolkit의 VI/Emacs 입력 모드, 선택·삭제·복사 동작 연동
- Rust: 자체 일반/입력 모드. `i h l x 0 $ b w` 등의 일부 조작. 완전한 VI와 다름
- 근거: [P:tui.py:767][s130] [R:terminal.rs:1898][s131]

**T03 · 붙여넣기**

- Python: 긴 붙여넣기는 `[Pasted text …]`, 이미지는 `[Image …]` 토큰. 통째로 삭제·복원
- Rust: 붙여넣기 문자열을 입력 버퍼에 직접 삽입. 이미지 목록은 별도 관리
- 근거: [P:tui.py:69][s132] [P:tui.py:616][s133] [R:terminal.rs:1675][s134]

**T04 · 입력 한도**

- Python: 긴 텍스트를 접고 전송 시 펼치는 경로
- Rust: Rust 입력 버퍼는 64,000자, 남은 만큼만 삽입. 문자 수 기준이며 토큰 수가 아님
- 근거: [P:tui.py:956][s135] [R:terminal.rs:46][s136] [R:terminal.rs:150][s137]

**T05 · 이미지 경로**

- Python: 경로에서 이미지 추출 시 WSL의 Windows 경로 변환·실패 안내 지원
- Rust: 셸 토큰과 확장자, 실파일 여부 기준. 최상위 `--image` 반복 지정도 가능
- 근거: [P:inputs.py:47][s138] [P:inputs.py:186][s139] [R:interactive.rs:32][s140]

**T06 · 이미지 클립보드**

- Python: macOS 클립보드 PNG·TIFF 변환, Linux Wayland·X11
- Rust: macOS PNG·Linux 도구 사용. Windows용 기본 이미지 클립보드 분기는 확인되지 않음
- 근거: [P:inputs.py:207][s141] [R:terminal.rs:496][s142]

**T07 · 텍스트 클립보드**

- Python: 로컬 복사 명령이 없으면 OSC 52 사용
- Rust: Windows PowerShell `Set-Clipboard`, Unix에서 `wl-copy`, `xclip`, `clip.exe` 등. 같은 OSC 52 대체 경로 없음
- 근거: [P:tui.py:562][s143] [R:interactive.rs:364][s144]

**T08 · 상태와 사용량**

- Python: `/status`는 자격 증명 출처·추가 기능 등 요약. `/usage`는 사용량·요금제 안내
- Rust: 두 명령이 같은 모델·제공자·문맥·사용량 JSON 경로
- 근거: [P:ui.py:2352][s145] [P:ui.py:2556][s146] [R:interactive.rs:255][s147]

**T09 · MCP 목록**

- Python: `/mcp`의 서버 선택과 도구 정보 표시
- Rust: 인수 없이 서버 이름, 인수 있으면 서버의 도구 이름을 줄 단위 출력
- 근거: [P:ui.py:2819][s148] [R:interactive.rs:303][s149]

**T10 · 자동 제목**

- Python: 대화형 턴 종료 후 옵션에 따라 백그라운드 제목 생성
- Rust: Rust 터미널은 첫 메시지 기반 제목. 생성 요청은 웹에서 확인
- 근거: [P:ui.py:2046][s150] [R:agent.rs:260][s125] [R:web.js:156][s126]

**T11 · 추가 메뉴**

- Python: Esc 두 번으로 되감기. `/retry`, `/connection`, `/rewind`는 기본 메뉴에 없음
- Rust: 세 명령이 메뉴에 있음. `--line` 도움말에서는 `/rewind` 제외
- 근거: [P:ui.py:52][s151] [P:tui.py:65][s152] [R:terminal/layout.rs:10][s153] [R:main.rs:1298][s154]

**T12 · 명령 충돌**

- Python: 등록된 명령 목록을 전달해 사용자 명령과 기본 명령 이름 충돌을 걸러냄
- Rust: 사용자 명령 수집기에서 고정된 7개 이름을 제거. 입력 경로에 따라 기본 명령 처리 우선순위가 다를 수 있음
- 근거: [P:usercommands.py:62][s155] [P:ui.py:1795][s156] [R:commands.rs:285][s157]

**T13 · 명령 파일 읽기**

- Python: 명령 설명용 20,000자 경로, 본문 확장은 파일 전체. 인수는 첫 공백 기준
- Rust: 설명용 80,000바이트, 본문 읽기 한도 262,144바이트. 공백 문자 전반으로 분리
- 근거: [P:usercommands.py:58][s158] [P:usercommands.py:68][s159] [R:commands.rs:257][s160] [R:commands.rs:291][s161]

**T14 · 렌더링**

- Python: 별도 애니메이션 모듈과 Rich·prompt_toolkit 렌더링
- Rust: crossterm, pulldown-cmark 기반 자체 줄·셀·색상 및 선택 범위 처리. 시각적 동일성은 미검증
- 근거: [P:meter.py:23][s162] [P:tui.py:208][s163] [R:terminal/layout.rs:1][s164] [R:terminal/scroll.rs:13][s165]

<a id="web"></a>

### 5. 브라우저·워크벤치

**W01 · 화면 구성**

- Python: `app.js`, `workbench.js`, `panels.js`, 타임라인 등 별도 UI 모듈
- Rust: 자체 HTML과 JS를 바이너리에 포함. Markdown·터미널 렌더러 두 파일은 Python 웹 자산을 재사용
- 근거: [P:web/app.js:1][s166] [R:web.rs:436][s167]

**W02 · 언어**

- Python: 영어·중국어 UI 전환 사전과 번역 로직 존재
- Rust: `lang=en` 및 자체 영어 문구. 동일한 번역 사전 로드 경로 없음. Python도 해당 사전에 한국어는 없음
- 근거: [P:web/i18n.js:519][s168] [R:web.html:1][s169]

**W03 · 아이콘**

- Python: 모델 아이콘 API, 파일 아이콘과 시작 화면 모듈
- Rust: 동일 아이콘 API·시작 화면 자산을 등록하지 않음
- 근거: [P:server.py:847][s170] P:web/file-icons.js:1 [R:web.rs:220][s171]

**W04 · API 구조**

- Python: 전역 상태와 세션 ID별 요청·이벤트 경로
- Rust: `status`, `events`, `run`, `sessions` 등으로 재구성. 한쪽 UI를 다른 서버에 그대로 연결할 수 없음
- 근거: [P:server.py:918][s172] [P:server.py:1188][s173] [R:web.rs:224][s174]

**W05 · 검색 대상**

- Python: 전체 대화형 세션의 제목·프로젝트·사용자/답변 본문에서 검색. 빈 질의는 빈 목록
- Rust: 현재 작업 폴더에서 500개까지, 최대 40건. 제목·ID·기록 검색, 빈 질의도 목록 반환
- 근거: [P:server.py:387][s175] [R:web_state.rs:283][s176]

**W06 · 검색 요약**

- Python: 본문 검색 결과는 일치 위치 근처 텍스트를 표시
- Rust: 일치 메시지의 앞 240자를 반환. 뒤쪽에 검색어가 있어도 요약에 안 보일 수 있음
- 근거: [P:server.py:414][s177] [R:web_state.rs:305][s178]

**W07 · 초안 저장**

- Python: 서버 SQLite `workbench.sqlite3`와 브라우저 저장소를 동기화. 클라이언트별 순번 관리
- Rust: `rust-drafts/{폴더 해시}/{세션 또는 new}.json`과 브라우저 `sessionStorage` 보조본
- 근거: [P:workbench_state.py:17][s179] [P:web/state.js:1][s180] [R:web_state.rs:436][s181] [R:web.js:127][s182]

**W08 · 초안 구성**

- Python: 텍스트·이미지·파일 초안과 읽음 상태를 별도 사전으로 관리
- Rust: 초안 본문은 세션·텍스트·이미지. 읽음 상태는 `rust_read_sessions` 별도 키
- 근거: [P:web/state.js:6][s183] [R:web.js:109][s184] [R:web_state.rs:322][s185]

**W09 · 대기열**

- Python: 진행 중 요청은 `queued`, `waiting`, `deferred`로 구분하고 이미지 파일을 `.state/queue`에 보관
- Rust: 작업별 메모리 큐와 미전송 반환 목록. 해당 큐 진입 경로에 합산 8건 제한
- 근거: [P:control.py:519][s186] [R:web.rs:601][s187]

**W10 · 메시지 반환**

- Python: 중지·실패 시 미전송분을 이벤트의 `give_back` 등으로 전달
- Rust: `queue/return`에서 반환 목록을 가져와 초안과 합치고 처리 완료. 프로세스가 살아 있을 때의 반환 기능
- 근거: [P:control.py:718][s188] [R:web.rs:286][s189] [R:web_state.rs:485][s190]

**W11 · 셸 명령**

- Python: 대화에 연결된 `sessions/{id}/shell` 요청
- Rust: 같은 전용 API 없음. Unix 터미널 패널과 CLI의 `!`는 별도 기능
- 근거: [P:server.py:1212][s191] [R:web.rs:224][s174]

**W12 · 설정 복구**

- Python: `web`은 잘못된 config로도 복구 패널을 열도록 예외 처리. 백업 후 `repair-config` 제공
- Rust: 웹 시작 전 `config::settings` 필요. Health는 ping과 실행 여부 중심. 같은 복구 작업 없음
- 근거: [P:cli.py:1345][s192] [P:workbench.py:580][s193] [P:web/workbench.js:2611][s194] [R:main.rs:1165][s195]
  [R:web.js:1667][s196]

**W13 · 백그라운드 서버**

- Python: `web.json`에서 백그라운드 서버를 찾음
- Rust: `rust-web/{cwd 해시}/endpoint.json`으로 분리. 같은 홈에서도 폴더별 서비스 탐색 경로가 다름
- 근거: [P:daemon.py:30][s197] [R:web_daemon.rs:64][s198]

**W14 · 연결 생성**

- Python: 서비스 폼에 프리셋·인증 출처·기본 모델·지역/리소스 자리표시자 제공. Ollama·LM Studio 바로가기
- Rust: 기본 연결 편집기는 프로토콜·주소·인증·모델·고급 JSON 중심. CLI 지원 프리셋 수와는 별개
- 근거: [P:connections.py:120][s199] [P:connections.py:138][s200] [R:web.js:1038][s201]

**W15 · 연결 점검**

- Python: 연결 저장 시 `check_required` 표시, UI에서 연결 검사와 목록 선택·저장 체크리스트
- Rust: 저장 응답은 ID와 성공 여부. 별도 실시간 모델 조회와 줄 단위 목록 편집
- 근거: [P:connections.py:266][s202] [P:web/workbench.js:1618][s203] [R:web_state.rs:1679][s204] [R:web.js:1087][s205]

**W16 · 모델 옵션**

- Python: 모델 메타데이터 조회 API와 모델별 한도 편집 폼
- Rust: 고급 설정에서 `model_options` JSON 편집. 같은 메타데이터 전용 경로는 없음
- 근거: [P:workbench.py:395][s206] [P:web/workbench.js:2214][s207] [R:web.js:1064][s208]

**W17 · 개인화**

- Python: 바로가기 등 UI 상태를 워크벤치 저장소와 동기화
- Rust: `rust_web_shortcuts`, `rust_model_preferences`로 단축키·즐겨찾기·최근 목록 별도 관리
- 근거: [P:web/state.js:1][s180] [P:web/workbench.js:2572][s209] [R:web_state.rs:563][s210] [R:web.js:868][s211]

**W18 · MCP 도구 조회**

- Python: MCP 서버의 도구 조회 전용 경로와 별도 MCP 설정 처리
- Rust: `tools`에서 MCP 저장·삭제 및 스킬 편집. 서버별 도구 목록 전용 웹 경로 없음. CLI 조회는 있음
- 근거: [P:server.py:950][s212] [P:server.py:1167][s213] [R:web_state.rs:1847][s214]

**W19 · HTML 미리보기**

- Python: HTML은 별도 미리보기 서비스가 URL을 생성
- Rust: 파일 텍스트를 `sandbox` iframe의 `srcdoc`에 넣음. 상대 파일 참조와 렌더링 조건이 다름
- 근거: [P:server.py:985][s215] [P:html_preview.py:1][s216] [R:web.js:1366][s217]

**W20 · 문서 미리보기**

- Python: PDF·이미지·다운로드 경로를 구분하고 CSV는 워크벤치 전용 처리
- Rust: 한 파일 응답의 종류에 따라 이미지·표·Markdown·PDF를 렌더링. PDF는 Blob URL로 열기
- 근거: [P:server.py:904][s218] [P:workbench.py:464][s219] [R:web.js:1344][s220]

**W21 · Git 일괄 작업**

- Python: Git 작업에 `commit-all`, `commit-push`, `push-auto`, `merge-back` 제공
- Rust: 일반 커밋·푸시와 PR 생성 경로. `merge-back`은 CLI `worktree`에 있음. PR 생성 중 커밋·푸시는 별도 지원
- 근거: [P:workbench.py:689][s221] [R:workbench.rs:555][s222] [R:web.js:1282][s223] [R:main.rs:299][s224]

**W22 · 원격 저장소 및 stash**

- Python: 원격 URL 추가·제거, stash·pop
- Rust: 추가로 `remote-set`, `stash-list` 처리. Git 작업 이름과 입력 구조도 다름
- 근거: [P:workbench.py:709][s225] [P:workbench.py:762][s226] [R:workbench.rs:565][s227] [R:workbench.rs:672][s228]

**W23 · 커밋 조회**

- Python: 커밋 패치 조회에 4~64자리 16진수 ID 요구
- Rust: `Inspect commit`에 커밋 또는 참조를 받는 UI
- 근거: [P:workbench.py:440][s229] [R:web.js:1313][s230]

**W24 · 되감기**

- Python: 세션 `rewind-preview`, `revert-files`, `put-back` 등 별도 작업
- Rust: 단일 세션 작업 API에서 `snapshot-paths`, `rewind`, `put-back` 등을 처리. 양쪽 모두 되감기 기능 있음
- 근거: [P:server.py:1013][s231] [P:server.py:1214][s232] [R:web_state.rs:166][s233]

**W25 · 작업공간 이동**

- Python: 독립 작업공간을 `save-as`, `promote` 작업으로 관리
- Rust: `workspaces`의 `move/remove`, 프로젝트 분리 및 별도 `copy-files` 경로
- 근거: [P:workbench.py:632][s234] [R:web_state.rs:765][s235] [R:web.rs:272][s236]

**W26 · 리셋 크레딧**

- Python: Codex CLI에서 사용률·리셋 시각을 읽어 보여 줌
- Rust: 추가로 계정별 동의를 받아 만료 임박 시 적격 리셋 크레딧 자동 사용 기능 제공. 기본 꺼짐
- 근거: [P:limits.py:133][s237] [R:codex_reset.rs:1][s238] [R:web.js:1485][s239]

**W27 · 후속 질문**

- Python: 제목 생성은 Python 세션 함수, 다음 질문은 별도 취소·만료 컨트롤러
- Rust: `suggestion` 단일 API로 제목과 후속 질문 처리. 세션 안에서 종류별 파일·잠금 사용
- 근거: [P:session.py:789][s240] [P:suggestions.py:39][s241] [R:web_state.rs:1521][s242]

**W28 · 웹 터미널**

- Python: 웹 터미널은 POSIX PTY 기반. 별도 프로세스 모듈 사용
- Rust: 통합 터미널의 HTTP 등록이 Unix 빌드로 제한됨. Windows 네이티브 CLI 지원과 별개
- 근거: [P:terminals.py:22][s243] [R:web.rs:292][s244]

<a id="runtime"></a>

### 6. 모델 통신·도구 실행·확장

**R01 · 통신 계층**

- Python: Responses와 Chat에 Python 네트워크 구현, Anthropic은 SDK 사용
- Rust: reqwest·자체 응답 처리. Anthropic Messages도 직접 요청
- 근거: [P:runtime/providers.py:326][s245] [P:runtime/providers.py:1129][s246] [R:provider.rs:567][s247]

**R02 · Vertex**

- Python: Vertex 인증에 선택 설치 `google-auth` 사용
- Rust: 일부 기본 자격 증명은 자체 구현. 외부 계정 등은 Python 보조 프로그램 사용
- 근거: [P:runtime/auth.py:496][s248] [R:vertex.rs:31][s249] [R:vertex_adc.py:1][s250]

**R03 · 스티어링**

- Python: OpenAI의 자동 스티어링 판단은 호스트·모델명 및 상호작용 가능 여부 기준
- Rust: 스트리밍과 제공자를 먼저 검증. 자동 모드는 공식 기본 주소의 경로까지 확인
- 근거: [P:runtime/providers.py:359][s251] [R:config.rs:478][s252]

**R04 · 캐시 키**

- Python: 모델 요청의 `prompt_cache_key`는 런타임 메타 세션 ID
- Rust: 세션 정보의 ID 사용. 별도 저장 체계라 같은 폴더에서 재개해도 구현 간 캐시 키를 공유하지 않음
- 근거: [P:runtime/providers.py:304][s253] [R:agent.rs:744][s254]

**R05 · 도구 설명**

- Python: Bash 도구 설명 필드에 상세 예시 포함
- Rust: **실측** 도구 이름은 같지만 `description` 인자의 설명 길이·문구가 다름. 동일 요청 바이트로 간주할 수 없음
- 근거: [P:runtime/agent.py:308][s255] [R:provider.rs:360][s256]

**R06 · 잘못된 제한 시간**

- Python: 제한 시간을 정수로 변환하고 1~86,400초 밖이면 거부
- Rust: 유한 숫자를 1~86,400초로 제한한 뒤 실행. **실측** `86401`은 Python이 거부, Rust는 `printf hello` 실행
- 근거: [P:runtime/agent.py:1562][s257] [R:tool.rs:241][s258]

**R07 · 출력 순서**

- Python: stdout과 stderr를 한 파일로 연결해 기록
- Rust: 개별 수집 후 stdout 다음에 `[stderr]` 구역 추가. 혼합 출력 순서와 로그 형식이 다름
- 근거: [P:runtime/agent.py:1578][s259] [R:tool.rs:423][s260]

**R08 · 대용량 로그**

- Python: 전체 결과 파일 보존. 대형 출력은 모델에 보여 줄 때 파일 앞뒤를 읽음
- Rust: 각 스트림 4,000,000바이트까지만 캡처 후 파일 기록. **실측** 4,050,000바이트 출력에서 캡처 제한 메시지 확인
- 근거: [P:runtime/agent.py:1624][s261] [R:tool.rs:199][s262] [R:tool.rs:271][s263]

**R09 · 실행 결과 표기**

- Python: 정상 실행 꼬리에 종료 코드와 소요 시간 포함
- Rust: **실측** 종료 코드만 포함. 일반 모델용 출력 기본 상한은 양쪽 모두 40,000자
- 근거: [P:runtime/agent.py:1635][s264] [R:tool.rs:265][s265]

**R10 · 셸 선택**

- Python: `bash`가 없으면 `sh`도 탐색. POSIX 세션·프로세스 그룹 사용
- Rust: Unix는 Bash, Windows는 Git Bash 탐색. Unix용 프로세스 그룹 종료를 Windows까지 보장하지 않음
- 근거: [P:runtime/agent.py:1576][s266] [R:tool.rs:19][s53] [R:tool.rs:187][s267]

**R11 · 환경 필터**

- Python: 셸 환경 패턴은 Python `fnmatch` 사용, 값은 Python 문자열 변환
- Rust: 자체 바이트 패턴 매칭과 JSON 값 문자열화. 예컨대 불리언 문자열의 대소문자 차이
- 근거: [P:runtime/shellenv.py:16][s268] [R:tool.rs:93][s269] [R:tool.rs:144][s270]

**R12 · 훅 실행 시점**

- Python: `on_session_start`는 훅 부착 시점에 호출. `post_turn`은 UI와 웹 경로에서 확인
- Rust: 첫 턴에서 시작 훅, 에이전트 공통 턴 처리에서 종료 훅 실행. 재개·헤드리스 실행 횟수에 유의
- 근거: [P:hooks.py:100][s271] [P:ui.py:3299][s272] [P:control.py:741][s273] [R:agent.rs:287][s274]
  [R:agent.rs:361][s275]

**R13 · 훅 명령 해석**

- Python: 훅은 `subprocess.run(shell=True)`와 임시 파일 사용
- Rust: Unix `sh -c`, Windows `cmd /D /C`. 모델 도구가 Git Bash여도 Windows 훅은 cmd 명령임
- 근거: [P:hooks.py:67][s276] [R:hooks.rs:25][s277]

**R14 · MCP 결과**

- Python: `mcp call`은 사람이 읽는 결과. `tools --json` 지원
- Rust: `call --json`도 지원. 이미지·오디오 결과는 `rust-mcp-results` 아래 보관
- 근거: [P:cli.py:898][s278] [P:mcp.py:497][s279] [R:mcp_cli.rs:243][s280] [R:mcp_cli.rs:396][s281]

**R15 · 상시 MCP**

- Python: 상시 stdio 서버는 Unix 소켓 데몬을 사용
- Rust: CLI도 Unix에서 별도 프록시 사용. 비 Unix에서는 persistent 등록·접속 거부
- 근거: [P:mcp.py:279][s282] [R:mcp_cli.rs:176][s283] [R:mcp_persistent.rs:29][s284]

**R16 · 터미널 MCP 경로**

- Python: `/mcp`에서 Python의 MCP 클라이언트 선택 경로 사용
- Rust: Rust `/mcp NAME`은 `Connection::open` 직행. persistent stdio를 거부하는 분기가 있어 Unix CLI 프록시와 다름
- 근거: [P:ui.py:2819][s148] [R:interactive.rs:303][s149] [R:mcp.rs:394][s285] [R:mcp_cli.rs:176][s283]

**R17 · ACP 기능 광고**

- Python: ACP는 `mcpCapabilities.http=true`, `sse=false`를 알림
- Rust: HTTP MCP 기능을 Unix에서만 알림. `session/new`, `load`, `prompt`, `cancel`, `update` 등은 공통
- 근거: [P:acp.py:286][s286] [R:acp.rs:389][s287]

**R18 · ACP 명령 확장**

- Python: ACP는 메시지를 컨트롤러에 전달. 전용 슬래시 명령 확장 호출은 해당 경로에서 확인되지 않음
- Rust: ACP 프롬프트에 `commands::expand` 사용
- 근거: [P:acp.py:147][s288] [P:control.py:518][s289] [R:acp.rs:571][s290]

**R19 · 원격 로그인**

- Python: `login`에서 SSH·컨테이너 환경을 감지해 콜백 포트 전달 안내
- Rust: Rust `/login`은 SSH 연결 여부로 브라우저 실행을 조정. 독립 CLI에 `--no-browser` 제공
- 근거: [P:cli.py:210][s291] [P:cli.py:274][s292] [R:terminal_auth.rs:100][s293] [R:auth.rs:331][s294]

**R20 · 전송 기본값**

- Python: 일괄 호출용 환경의 SSE·WebSocket 등 Python 전송 모듈 사용
- Rust: Rust 전용 전송 계층. 기본 HTTP 클라이언트는 연결 제한 15초, 읽기 300초, 리디렉션 미추적. 요청별 설정은 별도
- 근거: [P:runtime/providers.py:74][s295] [P:runtime/wsclient.py:1][s296] [R:auth.rs:43][s297]

<a id="build"></a>

### 7. 빌드·배포·검증 체계

**B01 · 런타임**

- Python: `freehand` 패키지, Python 3.10 이상. 복사형 런타임은 3.9 호환 제약
- Rust: `frabhand` 바이너리, Cargo의 `rust-version` 선언은 1.85. 최소 버전 빌드 자체는 이번에 검증하지 않음
- 근거: [pyproject](../../FreeHand/pyproject.toml) · [가이드](../../AGENTS.md) · [Cargo](../../Cargo.toml)

**B02 · 의존성**

- Python: prompt_toolkit, Rich, Anthropic 등이 기본 의존성
- Rust: 일반 실행은 네이티브 바이너리. Copilot 및 일부 Google 인증은 별도 Python 환경 필요
- 근거: [의존성](../../FreeHand/pyproject.toml#L25) · [Rust 안내](../rust.md)

**B03 · 설치**

- Python: 설치 스크립트 기본 경로. Python CLI와 패키지 관리자로 업데이트
- Rust: Cargo로 소스 빌드 또는 네이티브 바이너리 설치
- 근거: [소스 빌드](../rust.md#build-and-run) · [바이너리 설치](../rust.md#prebuilt-binaries)

**B04 · Harbor**

- Python: Harbor는 Python 런타임 파일 전송 및 `.state/meta.json` 수집
- Rust: 같은 어댑터에 `rust_binary`를 넘겨 실행 파일 업로드, `rust-sessions/*/session.json` 수집
- 근거: [P:integrations/harbor.py:138][s298] [P:integrations/harbor.py:222][s299]

**B05 · 테스트**

- Python: pytest·브라우저·Electron 관련 검증이 별도 존재
- Rust: Cargo 테스트와 Clippy. Rust CI에서 Windows는 컴파일 검사, Linux·macOS는 오프라인 테스트
- 근거: [CI](../../FreeHand/.github/workflows/ci.yml) · [Rust CI](../../.github/workflows/rust-ci.yml#L42)

**B06 · 데스크톱**

- Python: Microsoft 원본의 Electron 코드는 서브모듈에만 존재
- Rust: 별도 데스크톱 앱 없이 `frabhand web`으로 브라우저에서 사용
- 근거: [Rust 웹 인터페이스](../rust.md#what-is-implemented)

## 같거나 유사한 부분: 빠진 기능으로 세지 않은 항목

- 양쪽 기본 OpenAI Responses 새 대화 모델은 `gpt-6.1-sol`이다. Python 저수준 런타임의 독립 기본값
  `gpt-6-astra`를 일반 CLI 기본 모델로 해석하지 않았다. `openai-chat`의 초기화는 M07처럼 다르다.
- 설정 홈은 `FREEHAND_HOME` 또는 `~/.freehand`이다. `config.json`, `models.json`, `auth.json`의
  호환 경로와 `config.lock` 사용 코드가 있다. 실제 인증 파일과 개인 세션은 열지 않았다.
- 대화에서의 명시적 모델 변경, 기본 연결 보호, 게이트웨이에서 Claude/Gemini/그 밖의 모델 분기,
  연결별 저장 목록 우선, 모델별 옵션 5개 및 추론 강도 보정은 양쪽에 있다. 세부 저장 경로는 위 표 참조.
- 기본 4종 제공자, OAuth/PKCE, 스트리밍, 문맥 요약, 이미지, 도구 실행, 요금제 제한 자동 재개,
  사용자 명령과 스킬, 프로젝트 신뢰, 파일 스냅샷, 대화 분기·되감기, 웹 작업 대기열은 양쪽에 구현이 있다.
- 두 구현 모두 MCP를 Bash를 통해 사용하고, ACP v1을 제공한다. 설치·플랫폼 및 호출 경로 제약은 별도다.
- Markdown·HTML 내보내기, 요청 추적 검증, `stats --by-model`, 외부 Codex·Claude Code 사용량 집계,
  웹에서의 Git·초안·모델 선택·후속 질문·사용량 보기 역시 양쪽에 있다. 출력과 보관 규격까지 같지는 않다.

<a id="methods"></a>

## 검증 방법과 한계

1. **기준과 환경**: 동일 체크아웃의 `src/freehand`와 `rust/src`를 읽고 Python 3.11.5, 빌드된
   `rust/target/debug/frabhand.exe`를 사용했다. 저장소 코드나 원래 사용자의 홈 설정은 수정하지 않았다.
2. **Windows 제약**: Python의 원래 진입점은 Windows에서 도움말과 버전 외 동작을 차단한다. 이를 실제로
   확인했다. 이후 Python 비교는 임시 프로세스에서 홈 경로 함수를 임시 폴더로 대체하고 `cli.run_print`를
   직접 호출했다. 주소 변경·포크 검증은 같은 임시 처리에 더해 `cli` 모듈 안에서만 플랫폼 판별을 대체해
   `cli.main` 파서를 통과시켰다. Windows의 정식 Python 지원이나 POSIX 동작 전체를 검증한 것이 아니다.
3. **모델 한도**: `model-metadata.json`의 `models` 키와 Python 수동 표 키의 합집합을 사용했다.
   Python은 `session.context_window(name, cache={})`, Rust는 빈 홈의 `--line`에서 `/model NAME` 후
   `/status`의 `context.context_window`를 읽었다. 사용자 한도·모델별 옵션·발견 캐시를 넣지 않았다.
   250개씩 나눠 전체 5,142개를 비교했다. CSV는 차이가 있는 행만 수록한다.
4. **추론 단계**: 내장 `efforts`의 각 서비스 표를 차례로 로컬 테스트 호스트의 `models.json`에 배치해
   Python `modelmetadata.efforts`와 Rust `/model` → `/effort`를 비교했다. 서비스별 7,853행을 확인했으며
   동일 모델명이 여러 표에 포함될 수 있다. 별도로 호스트 접미사 매핑을 비교했다. 외부 서비스 조회는 아니다.
5. **모의 서버**: 저장소의 [Responses 모의 서버](../../FreeHand/tests/fakes.py#L69)와
   [Chat·Anthropic 모의 서버](../../FreeHand/tests/fake_providers.py#L61)를 로컬 루프백에서만 사용했다.
   새 임시 홈·작업 폴더에서 `auth=none`, 로컬 주소, 짧은 재시도 예산으로 실행했다. 실제 계정·유료 호출은 없다.
   Anthropic은 이 컴퓨터의 Python SDK가 없어 Python 요청 단계에서 중단됐다. 이 경로는 소스 대조와
   Rust 모의 호출 결과만 사용했다.
6. **재개**: A로 시작 → 같은 폴더에서 `-c --model B` → `-c` 순으로 전송 모델과 세션 파일을 검사했다.
   별도 시나리오에서 A 서버로 시작 → `-c --api-base B` → `-c --fork`를 각각 `-p --json`과 조합했다.
   Python은 A 3회, B 0회, 세션 1개였고 Rust는 A 1회, B 2회, 세션 2개였다. 실서비스 주소로 반복하지 말 것.
7. **호환 Chat 모델**: `deepseek-v4-pro`, `gemini-4-neon`, `qwen3.8-max`, `grok-4.7`, `kimi-k3.1-pro`,
   `glm-5.3`, `openai/gpt-oss-120b`, `anthropic/claude-opus-5.5`, `o3-mini`, `gpt-6.1-sol`을
   로컬 Chat 주소에서 시험했다. 입력은 high, 출력 한도 746, 기본 서비스 티어, 추가 요청 필드 1개였다.
   공급자별 실주소에서만 활성화되는 동작까지 검증한 것은 아니다.
8. **도구**: 모의 응답이 `printf hello`와 큰 숫자 출력만 실행하도록 구성했다. 제한 시간 86,401초는
   실제로 기다린 시간이 아니라 요청한 값이다. 405만 바이트 시험은 결과 끝부분과 캡처 표시를 확인했다.
9. **정적 확인**: CLI 도움말 23개 위치, 기본 메뉴, 활성 설정 스키마, API 라우터, UI 호출 위치, 제공자,
   세션 저장·복구, CI와 배포 파일을 대조했다. 본문 123개 항목은 비교 단위이며 서로 독립적인 결함 수가 아니다.

**미검증 범위**: 실제 OAuth·Copilot·Vertex·유료 서비스, 브라우저와 Electron의 픽셀·포커스·접근성,
Windows 외 OS의 키·PTY 동작, 실제 원격 Git 작업, 긴 실행의 네트워크 오류·경합, 전체 회귀 테스트와 성능은
이번에 검증하지 않았다. 소스에 보이는 경로가 없다는 것은 해당 기능이 다른 형태로도 절대 불가능하다는 뜻이 아니다.

[s1]: ../../FreeHand/src/freehand/session.py#L304
[s2]: ../../src/connections.rs#L209
[s3]: ../../src/session.rs#L371
[s4]: ../../FreeHand/src/freehand/ui.py#L2441
[s5]: ../../src/interactive.rs#L229
[s6]: ../../FreeHand/src/freehand/control.py#L1088
[s7]: ../../src/web_state.rs#L73
[s8]: ../../src/web.js#L955
[s9]: ../../FreeHand/src/freehand/ui.py#L2536
[s10]: ../../src/interactive.rs#L264
[s11]: ../../FreeHand/src/freehand/ui.py#L3313
[s12]: ../../src/main.rs#L476
[s13]: ../../FreeHand/src/freehand/cli.py#L595
[s14]: ../../FreeHand/src/freehand/cli.py#L703
[s15]: ../../src/main.rs#L464
[s16]: ../../FreeHand/src/freehand/cli.py#L1354
[s17]: ../../src/config.rs#L30
[s18]: ../../FreeHand/src/freehand/ui.py#L2402
[s19]: ../../src/models.rs#L173
[s20]: ../../FreeHand/src/freehand/ui.py#L2395
[s21]: ../../src/terminal/model_cache.rs#L77
[s22]: ../../FreeHand/src/freehand/ui.py#L3007
[s23]: ../../FreeHand/src/freehand/ui.py#L3053
[s24]: ../../src/terminal/model_cache.rs#L40
[s25]: ../../FreeHand/src/freehand/ui.py#L3046
[s26]: ../../src/terminal/model_cache.rs#L12
[s27]: ../../src/terminal/model_cache.rs#L104
[s28]: ../../FreeHand/src/freehand/tui.py#L1132
[s29]: ../../src/terminal.rs#L1249
[s30]: ../../src/terminal.rs#L2112
[s31]: ../../FreeHand/src/freehand/ui.py#L2434
[s32]: ../../src/interactive.rs#L195
[s33]: ../../src/models.rs#L136
[s34]: ../../FreeHand/src/freehand/session.py#L121
[s35]: ../../FreeHand/src/freehand/session.py#L512
[s36]: ../../src/models.rs#L158
[s37]: ../../FreeHand/src/freehand/session.py#L244
[s38]: ../../src/connections.rs#L10
[s39]: ../../FreeHand/src/freehand/session.py#L247
[s40]: ../../FreeHand/src/freehand/session.py#L46
[s41]: ../../FreeHand/src/freehand/session.py#L531
[s42]: ../../src/config.rs#L74
[s43]: ../../src/provider.rs#L405
[s44]: ../../FreeHand/src/freehand/session.py#L559
[s45]: ../../src/config.rs#L340
[s46]: ../../FreeHand/src/freehand/connections.py#L156
[s47]: ../../src/config.rs#L356
[s48]: ../../src/provider.rs#L586
[s49]: ../../FreeHand/src/freehand/session.py#L295
[s50]: ../../FreeHand/src/freehand/ui.py#L2487
[s51]: ../../src/interactive.rs#L69
[s52]: ../../FreeHand/src/freehand/cli.py#L1195
[s53]: ../../src/tool.rs#L19
[s54]: ../../FreeHand/src/freehand/cli.py#L687
[s55]: ../../src/main.rs#L1247
[s56]: ../../FreeHand/src/freehand/cli.py#L1206
[s57]: ../../src/main.rs#L43
[s58]: ../../FreeHand/src/freehand/cli.py#L694
[s59]: ../../FreeHand/src/freehand/cli.py#L1367
[s60]: ../../src/main.rs#L461
[s61]: ../../FreeHand/src/freehand/cli.py#L665
[s62]: ../../src/main.rs#L408
[s63]: ../../FreeHand/src/freehand/ui.py#L3324
[s64]: ../../src/agent.rs#L341
[s65]: ../../FreeHand/src/freehand/cli.py#L713
[s66]: ../../src/main.rs#L316
[s67]: ../../src/main.rs#L319
[s68]: ../../FreeHand/src/freehand/cli.py#L329
[s69]: ../../src/main.rs#L859
[s70]: ../../FreeHand/src/freehand/stats.py#L69
[s71]: ../../FreeHand/src/freehand/stats.py#L125
[s72]: ../../src/maintenance.rs#L421
[s73]: ../../FreeHand/src/freehand/cli.py#L752
[s74]: ../../src/main.rs#L1126
[s75]: ../../FreeHand/src/freehand/cli.py#L1167
[s76]: ../../src/main.rs#L968
[s77]: ../../FreeHand/src/freehand/cli.py#L435
[s78]: ../../src/main.rs#L932
[s79]: ../../FreeHand/src/freehand/cli.py#L699
[s80]: ../../src/main.rs#L499
[s81]: ../../FreeHand/src/freehand/cli.py#L604
[s82]: ../../FreeHand/src/freehand/cli.py#L1193
[s83]: ../../src/main.rs#L1236
[s84]: ../../FreeHand/src/freehand/cli.py#L1237
[s85]: ../../src/main.rs#L129
[s86]: ../../src/main.rs#L238
[s87]: ../../FreeHand/src/freehand/session.py#L571
[s88]: ../../src/session.rs#L271
[s89]: ../../FreeHand/src/freehand/session.py#L594
[s90]: ../../src/session.rs#L83
[s91]: ../../FreeHand/src/freehand/cli.py#L620
[s92]: ../../src/session.rs#L359
[s93]: ../../src/config.rs#L206
[s94]: ../../FreeHand/src/freehand/runtime/agent.py#L1640
[s95]: ../../src/session.rs#L110
[s96]: ../../src/session.rs#L314
[s97]: ../../FreeHand/src/freehand/runtime/calltrace.py#L38
[s98]: ../../src/session.rs#L583
[s99]: ../../FreeHand/src/freehand/session.py#L576
[s100]: ../../FreeHand/src/freehand/session.py#L761
[s101]: ../../src/maintenance.rs#L110
[s102]: ../../src/web_state.rs#L1001
[s103]: ../../FreeHand/src/freehand/session.py#L739
[s104]: ../../src/session.rs#L548
[s105]: ../../FreeHand/src/freehand/session.py#L554
[s106]: ../../src/config.rs#L330
[s107]: ../../src/agent.rs#L393
[s108]: ../../FreeHand/src/freehand/runtime/agent.py#L1538
[s109]: ../../src/context.rs#L289
[s110]: ../../src/context.rs#L408
[s111]: ../../FreeHand/src/freehand/ui.py#L2516
[s112]: ../../src/main.rs#L262
[s113]: ../../FreeHand/src/freehand/runtime/compaction.py#L64
[s114]: ../../src/web_state.rs#L542
[s115]: ../../FreeHand/src/freehand/snapshots.py#L199
[s116]: ../../src/snapshots.rs#L84
[s117]: ../../src/main.rs#L274
[s118]: ../../FreeHand/src/freehand/session.py#L581
[s119]: ../../src/session.rs#L279
[s120]: ../../src/agent.rs#L740
[s121]: ../../FreeHand/src/freehand/session.py#L980
[s122]: ../../FreeHand/src/freehand/mcp.py#L521
[s123]: ../../src/instructions.rs#L37
[s124]: ../../FreeHand/src/freehand/session.py#L665
[s125]: ../../src/agent.rs#L260
[s126]: ../../src/web.js#L156
[s127]: ../../FreeHand/src/freehand/ui.py#L2474
[s128]: ../../FreeHand/src/freehand/terminal_theme.py#L1
[s129]: ../../src/terminal/layout.rs#L143
[s130]: ../../FreeHand/src/freehand/tui.py#L767
[s131]: ../../src/terminal.rs#L1898
[s132]: ../../FreeHand/src/freehand/tui.py#L69
[s133]: ../../FreeHand/src/freehand/tui.py#L616
[s134]: ../../src/terminal.rs#L1675
[s135]: ../../FreeHand/src/freehand/tui.py#L956
[s136]: ../../src/terminal.rs#L46
[s137]: ../../src/terminal.rs#L150
[s138]: ../../FreeHand/src/freehand/inputs.py#L47
[s139]: ../../FreeHand/src/freehand/inputs.py#L186
[s140]: ../../src/interactive.rs#L32
[s141]: ../../FreeHand/src/freehand/inputs.py#L207
[s142]: ../../src/terminal.rs#L496
[s143]: ../../FreeHand/src/freehand/tui.py#L562
[s144]: ../../src/interactive.rs#L364
[s145]: ../../FreeHand/src/freehand/ui.py#L2352
[s146]: ../../FreeHand/src/freehand/ui.py#L2556
[s147]: ../../src/interactive.rs#L255
[s148]: ../../FreeHand/src/freehand/ui.py#L2819
[s149]: ../../src/interactive.rs#L303
[s150]: ../../FreeHand/src/freehand/ui.py#L2046
[s151]: ../../FreeHand/src/freehand/ui.py#L52
[s152]: ../../FreeHand/src/freehand/tui.py#L65
[s153]: ../../src/terminal/layout.rs#L10
[s154]: ../../src/main.rs#L1298
[s155]: ../../FreeHand/src/freehand/usercommands.py#L62
[s156]: ../../FreeHand/src/freehand/ui.py#L1795
[s157]: ../../src/commands.rs#L285
[s158]: ../../FreeHand/src/freehand/usercommands.py#L58
[s159]: ../../FreeHand/src/freehand/usercommands.py#L68
[s160]: ../../src/commands.rs#L257
[s161]: ../../src/commands.rs#L291
[s162]: ../../FreeHand/src/freehand/meter.py#L23
[s163]: ../../FreeHand/src/freehand/tui.py#L208
[s164]: ../../src/terminal/layout.rs#L1
[s165]: ../../src/terminal/scroll.rs#L13
[s166]: ../../FreeHand/src/freehand/web/app.js#L1
[s167]: ../../src/web.rs#L436
[s168]: ../../FreeHand/src/freehand/web/i18n.js#L519
[s169]: ../../src/web.html#L1
[s170]: ../../FreeHand/src/freehand/server.py#L847
[s171]: ../../src/web.rs#L220
[s172]: ../../FreeHand/src/freehand/server.py#L918
[s173]: ../../FreeHand/src/freehand/server.py#L1188
[s174]: ../../src/web.rs#L224
[s175]: ../../FreeHand/src/freehand/server.py#L387
[s176]: ../../src/web_state.rs#L283
[s177]: ../../FreeHand/src/freehand/server.py#L414
[s178]: ../../src/web_state.rs#L305
[s179]: ../../FreeHand/src/freehand/workbench_state.py#L17
[s180]: ../../FreeHand/src/freehand/web/state.js#L1
[s181]: ../../src/web_state.rs#L436
[s182]: ../../src/web.js#L127
[s183]: ../../FreeHand/src/freehand/web/state.js#L6
[s184]: ../../src/web.js#L109
[s185]: ../../src/web_state.rs#L322
[s186]: ../../FreeHand/src/freehand/control.py#L519
[s187]: ../../src/web.rs#L601
[s188]: ../../FreeHand/src/freehand/control.py#L718
[s189]: ../../src/web.rs#L286
[s190]: ../../src/web_state.rs#L485
[s191]: ../../FreeHand/src/freehand/server.py#L1212
[s192]: ../../FreeHand/src/freehand/cli.py#L1345
[s193]: ../../FreeHand/src/freehand/workbench.py#L580
[s194]: ../../FreeHand/src/freehand/web/workbench.js#L2611
[s195]: ../../src/main.rs#L1165
[s196]: ../../src/web.js#L1667
[s197]: ../../FreeHand/src/freehand/daemon.py#L30
[s198]: ../../src/web_daemon.rs#L64
[s199]: ../../FreeHand/src/freehand/connections.py#L120
[s200]: ../../FreeHand/src/freehand/connections.py#L138
[s201]: ../../src/web.js#L1038
[s202]: ../../FreeHand/src/freehand/connections.py#L266
[s203]: ../../FreeHand/src/freehand/web/workbench.js#L1618
[s204]: ../../src/web_state.rs#L1679
[s205]: ../../src/web.js#L1087
[s206]: ../../FreeHand/src/freehand/workbench.py#L395
[s207]: ../../FreeHand/src/freehand/web/workbench.js#L2214
[s208]: ../../src/web.js#L1064
[s209]: ../../FreeHand/src/freehand/web/workbench.js#L2572
[s210]: ../../src/web_state.rs#L563
[s211]: ../../src/web.js#L868
[s212]: ../../FreeHand/src/freehand/server.py#L950
[s213]: ../../FreeHand/src/freehand/server.py#L1167
[s214]: ../../src/web_state.rs#L1847
[s215]: ../../FreeHand/src/freehand/server.py#L985
[s216]: ../../FreeHand/src/freehand/html_preview.py#L1
[s217]: ../../src/web.js#L1366
[s218]: ../../FreeHand/src/freehand/server.py#L904
[s219]: ../../FreeHand/src/freehand/workbench.py#L464
[s220]: ../../src/web.js#L1344
[s221]: ../../FreeHand/src/freehand/workbench.py#L689
[s222]: ../../src/workbench.rs#L555
[s223]: ../../src/web.js#L1282
[s224]: ../../src/main.rs#L299
[s225]: ../../FreeHand/src/freehand/workbench.py#L709
[s226]: ../../FreeHand/src/freehand/workbench.py#L762
[s227]: ../../src/workbench.rs#L565
[s228]: ../../src/workbench.rs#L672
[s229]: ../../FreeHand/src/freehand/workbench.py#L440
[s230]: ../../src/web.js#L1313
[s231]: ../../FreeHand/src/freehand/server.py#L1013
[s232]: ../../FreeHand/src/freehand/server.py#L1214
[s233]: ../../src/web_state.rs#L166
[s234]: ../../FreeHand/src/freehand/workbench.py#L632
[s235]: ../../src/web_state.rs#L765
[s236]: ../../src/web.rs#L272
[s237]: ../../FreeHand/src/freehand/limits.py#L133
[s238]: ../../src/codex_reset.rs#L1
[s239]: ../../src/web.js#L1485
[s240]: ../../FreeHand/src/freehand/session.py#L789
[s241]: ../../FreeHand/src/freehand/suggestions.py#L39
[s242]: ../../src/web_state.rs#L1521
[s243]: ../../FreeHand/src/freehand/terminals.py#L22
[s244]: ../../src/web.rs#L292
[s245]: ../../FreeHand/src/freehand/runtime/providers.py#L326
[s246]: ../../FreeHand/src/freehand/runtime/providers.py#L1129
[s247]: ../../src/provider.rs#L567
[s248]: ../../FreeHand/src/freehand/runtime/auth.py#L496
[s249]: ../../src/vertex.rs#L31
[s250]: ../../src/vertex_adc.py#L1
[s251]: ../../FreeHand/src/freehand/runtime/providers.py#L359
[s252]: ../../src/config.rs#L478
[s253]: ../../FreeHand/src/freehand/runtime/providers.py#L304
[s254]: ../../src/agent.rs#L744
[s255]: ../../FreeHand/src/freehand/runtime/agent.py#L308
[s256]: ../../src/provider.rs#L360
[s257]: ../../FreeHand/src/freehand/runtime/agent.py#L1562
[s258]: ../../src/tool.rs#L241
[s259]: ../../FreeHand/src/freehand/runtime/agent.py#L1578
[s260]: ../../src/tool.rs#L423
[s261]: ../../FreeHand/src/freehand/runtime/agent.py#L1624
[s262]: ../../src/tool.rs#L199
[s263]: ../../src/tool.rs#L271
[s264]: ../../FreeHand/src/freehand/runtime/agent.py#L1635
[s265]: ../../src/tool.rs#L265
[s266]: ../../FreeHand/src/freehand/runtime/agent.py#L1576
[s267]: ../../src/tool.rs#L187
[s268]: ../../FreeHand/src/freehand/runtime/shellenv.py#L16
[s269]: ../../src/tool.rs#L93
[s270]: ../../src/tool.rs#L144
[s271]: ../../FreeHand/src/freehand/hooks.py#L100
[s272]: ../../FreeHand/src/freehand/ui.py#L3299
[s273]: ../../FreeHand/src/freehand/control.py#L741
[s274]: ../../src/agent.rs#L287
[s275]: ../../src/agent.rs#L361
[s276]: ../../FreeHand/src/freehand/hooks.py#L67
[s277]: ../../src/hooks.rs#L25
[s278]: ../../FreeHand/src/freehand/cli.py#L898
[s279]: ../../FreeHand/src/freehand/mcp.py#L497
[s280]: ../../src/mcp_cli.rs#L243
[s281]: ../../src/mcp_cli.rs#L396
[s282]: ../../FreeHand/src/freehand/mcp.py#L279
[s283]: ../../src/mcp_cli.rs#L176
[s284]: ../../src/mcp_persistent.rs#L29
[s285]: ../../src/mcp.rs#L394
[s286]: ../../FreeHand/src/freehand/acp.py#L286
[s287]: ../../src/acp.rs#L389
[s288]: ../../FreeHand/src/freehand/acp.py#L147
[s289]: ../../FreeHand/src/freehand/control.py#L518
[s290]: ../../src/acp.rs#L571
[s291]: ../../FreeHand/src/freehand/cli.py#L210
[s292]: ../../FreeHand/src/freehand/cli.py#L274
[s293]: ../../src/terminal_auth.rs#L100
[s294]: ../../src/auth.rs#L331
[s295]: ../../FreeHand/src/freehand/runtime/providers.py#L74
[s296]: ../../FreeHand/src/freehand/runtime/wsclient.py#L1
[s297]: ../../src/auth.rs#L43
[s298]: ../../FreeHand/src/freehand/integrations/harbor.py#L138
[s299]: ../../FreeHand/src/freehand/integrations/harbor.py#L222
