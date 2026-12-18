# frabhand

[English](README.md) · **한국어**

frabhand는 [Freehand]를 Rust로 재구현한 [CrabHand]에서 출발한 터미널 중심 프로젝트입니다.

## 주요 기능 비교

| 기능 | [Freehand] | [CrabHand] | frabhand |
| --- | :---: | :---: | :---: |
| 구현 언어 | Python | Rust | Rust |
| Windows 셸 | Git Bash | Git Bash | [PowerShell 7](docs/rust.md#windows-shell) |
| 웹 UI | ✅ | ✅ | ❌ |
| 한국어 터미널 UI | ❌ | ❌ | ✅ |
| [모델 질문 기능](docs/rust.md#model-questions) | ✅ | ❌ | ✅ |
| `/model` 토큰 단가 표시 | ✅ | ❌ | ✅ |
| MCP OAuth 로그인 | ✅ | ❌ | ✅ |
| `/add-dir` | ✅ | ❌ | ✅ |
| `/next` | ❌ | ✅ | ✅ |
| `/auto-reset` | ❌ | ✅ | ✅ |
| `/fast` | ❌ | ❌ | ✅ |
| [유휴 시 자동 리로드](docs/rust.md#idle-reload) | ❌ | ❌ | ✅ |
| 독립 프로필 (`--profile`) | ❌ | ❌ | ✅ |
| 파일 스냅샷 복구 | ✅ | ✅ | ❌ |

실행 파일이 새 버전으로 교체되면 추천 문구만 표시된 상태에서도 같은 세션으로 자동 재시작합니다.
작성 중인 초안이나 실행 중인 셸 명령이 있으면 재시작을 보류합니다. 분리된 백그라운드 작업은 기다리지 않습니다.

[빌드 및 실행](docs/rust.md#build-and-run) · [CLI 안내서](docs/rust.md) (영문) ·
[설정 자동완성](docs/rust.md#editor-settings)

[Freehand]: https://github.com/microsoft/FreeHand/tree/bbd9ba0b90d56904eb70bd5d6033d6b32d07adac
[CrabHand]: https://github.com/Sesame-Oil/CrabHand/tree/cdb352ee48faa92cefefd6208ab34ec00cae1944/rust
