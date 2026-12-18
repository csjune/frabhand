# FreeHand 원본에서 관찰한 터미널 문제

최초 확인: Microsoft FreeHand `f0e2395` (0.1.5), Linux, 로컬 모의 응답. 원본 코드는 변경하지 않았다.

[웹·데스크톱의 긴 대화 전환 개선](https://github.com/microsoft/FreeHand/pull/780)이 반영된 `3a712af`에서도
아래 네 문제가 모두 재현됐다. 41단계와 47단계의 첫 재생은 비어 있었고, 두 세션의 제목 요청은 한 번뿐이었다.
80열 결합 문자 중복은 두 테마 모두에서 확인했다. `/undo`는 두 파일이 삭제 대상으로 표시되는 것까지만
확인하고 취소했다. 다른 버전이나 터미널에도 같은 문제가 있다는 뜻은 아니다.

## PR 중복 확인 (`3a712af` 기준)

[Microsoft FreeHand의 이슈](https://github.com/microsoft/FreeHand/issues) 277개와
[PR](https://github.com/microsoft/FreeHand/pulls) 506개를 열린 항목과 닫힌 항목 모두 포함해 확인했다.
아래는 검색 당시 열린 항목이다. `/undo`는 이번 중복 조사에서 제외했다.

- **긴 턴 재개**: [PR #505](https://github.com/microsoft/FreeHand/pull/505)가 같은 증상을 직접 수정한다.
  40단계 경계에서 앞으로 건너뛰지 않고 직전 비대기 사용자 질문까지 거슬러 올라가며, 긴 단일 턴 검사도 있다.
- **자동 제목**: 같은 현상을 명시한 별도 이슈는 찾지 못했다. 하지만 터미널 탭 제목에 관한
  [PR #635](https://github.com/microsoft/FreeHand/pull/635)에는 `UI.open()`에서 `self.titling = False`로
  재설정하는 변경이 있다. 임시 복사본에 이 한 줄만 적용하고 첫 제목 응답을 지연시킨 채 `/new`로 전환하니
  두 세션의 제목 요청이 1회에서 2회로 늘었다. PR 전체를 적용한 결과가 아니다. 별도 수정 PR보다
  #635에 이 시나리오의 회귀 검사를 제안하는 편이 낫다.
- **결합 악센트 중복**: [이슈 #644](https://github.com/microsoft/FreeHand/issues/644)와
  [PR #645](https://github.com/microsoft/FreeHand/pull/645)는 선택기 등의 `tui.wrap()`이 넓은 문자나
  결합 문자를 잘못 자르는 문제다. #645의 `tui.py` 변경을 임시 복사본에 적용해도 80열 답변의 중복은
  다크·라이트에서 모두 재현됐다. 아래의 독립 재현은 이 증상이 FreeHand 외부에서도 발생함을 보여준다.

## 긴 작업 뒤 재개하면 마지막 대화가 보이지 않음

- 재현: 질문 하나, 도구 실행 39개, 최종 답변 하나가 **타임라인 41단계**가 되도록 구성하고
  세션을 재개한다. 여기서 단계 수는 `step`, `shared`, `refusal`을 제외한 `export.timeline` 항목 수다.
- 기대: 적어도 마지막 질문과 답변은 보인다. 실제: 첫 복원에서 0개가 표시된다.
  도구 38개(합계 40단계)일 때는 40개가 전부 보였다. 45개(47단계)일 때도 0개였다.
- 원인: [UI.replay](../../FreeHand/src/freehand/ui.py#L1606)가 최근 40단계를 자른 뒤
  첫 사용자 질문 이전의 항목을 다시 제거한다. 그 안에 질문이 없으면 빈 목록이 된다.
- 우회: 재개 후 `Ctrl+O`로 전체 기록을 펼친다. **화면에서 숨기는 문제로, 저장 기록 삭제가 아니다.**
- frabhand: [replay.rs](../../src/terminal/replay.rs)는 필요한 경우 마지막 질문까지 거슬러 올라간다.
  관련 테스트: `cargo test --locked replay_keeps_the_last_user_and_answer_after_many_tools`.

## 80열로 바꿀 때 줄 끝 결합 악센트가 중복됨

- 재현: `tmux`와 원본 서브모듈이 있는 환경에서 저장소 루트에서 아래 명령을 실행한다.

  ```sh
  cargo build --locked
  uv run --project FreeHand python tests/terminal_parity/screens.py --strict
  ```

- `wide` 예제는 `한글 😀 cafe\u0301 🦀 문장 `을 6번 반복하고 `끝`을 붙인다. `\u0301`은 실제 결합 문자다.
  같은 화면을 48열에서 80열로 바꾸면 첫 줄 79번째 셀의 `e`에 U+0301이 두 번 붙었다.
  다크·라이트 모두 `80/wide`에서 차이가 났다. 48열과 120열에서는 재현되지 않았다.
- 엄격 비교는 차이를 출력하고 실패로 종료한다. 기본 검사는 원본의 해당 중복만 한 번 제거해 비교한다.
  frabhand 출력에는 보정을 적용하지 않는다. 저장 데이터 손상이나 특정 라이브러리의 문제로 단정하지 않는다.
- 원본 업데이트 시 `--strict`로 다시 검사하고 재현되지 않으면 예외를 제거한다.

### FreeHand 없이 출력 단계만 재현

`prompt_toolkit 3.0.53`에서 아래 코드는 `2`를 출력했다. 입력의 U+0301은 하나뿐이다. 뒤에 `!`를 하나
붙이면 `1`이다. 실제 터미널이나 tmux 없이도 재현되므로 FreeHand의 줄바꿈 문제로 단정하지 않는다.

```python
from prompt_toolkit.application import Application
from prompt_toolkit.data_structures import Size
from prompt_toolkit.input import DummyInput
from prompt_toolkit.layout import FormattedTextControl, Layout, Window
from prompt_toolkit.output import DummyOutput
from prompt_toolkit.renderer import Renderer
from prompt_toolkit.styles import DummyStyle


class Capture(DummyOutput):
    text = ""

    def get_size(self):
        return Size(rows=2, columns=80)

    def write(self, data):
        self.text += data


out = Capture()
layout = Layout(Window(FormattedTextControl("a" * 78 + "e\u0301"), wrap_lines=False))
app = Application(layout=layout, input=DummyInput(), output=out, full_screen=True)
Renderer(DummyStyle(), out, full_screen=True).render(app, layout)
print(out.text.count("\u0301"))
```

`Window._copy_body()`가 앞 칸의 `e`와 결합한 뒤에도 다음 칸에 폭 0인 악센트가 남는다. 관련된
[prompt_toolkit 이슈 #274](https://github.com/prompt-toolkit/python-prompt-toolkit/issues/274)와
[PR #2045](https://github.com/prompt-toolkit/python-prompt-toolkit/pull/2045)는 분해 문자와 자소 묶음
전반을 다룬다. 이 특정 중복까지 해결하는지는 미확인이다.

## `/new`로 연 두 번째 세션에서 자동 제목 요청이 누락됨

- 재현: `session_titles=auto`로 첫 답변을 받은 뒤 제목 응답을 지연시킨다. 같은 프로세스에서
  `/new`로 전환해 두 번째 질문과 답변을 마쳐도 두 번째 세션의 제목 요청이 시작되지 않았다.
  먼저 요청한 제목은 응답을 보내면 첫 세션에 정상적으로 저장된다.
- 원인: [ui.py](../../FreeHand/src/freehand/ui.py#L2070)는 한 세션에서 재시도하지 않도록
  `self.titling`을 설정하지만 세션을 전환할 때 초기화하지 않는다.
- frabhand는 세션별로 작업을 관리한다. [compare.py](../../tests/terminal_parity/compare.py)의
  `test_late_titles_follow_the_original_session`은 두 앱의 공통 동작을, `test_frabhand_concurrent_titles`는
  두 세션 모두에서 자동 제목을 저장하는지 검사한다.

## 모델 작업과 사용자 셸 실행이 겹치면 `/undo`가 두 작업의 파일을 함께 제안함

- 재현: 임시 작업 폴더에서 스냅샷을 켜고 모델 응답을 잠시 지연시킨다. 그동안 입력창에서
  `!printf mine > mine.txt`를 실행한다. 이후 모델의 Bash 도구로 `a.txt`를 생성한 뒤 `/undo`를 연다.
- FreeHand의 미리보기에 `a.txt`와 `mine.txt`가 모두 `remove (added)`로 표시된다. **승인하면** 사용자가
  직접 만든 파일도 삭제된다. 사용자 셸과 모델 작업이 겹치면 복원 대상 파일을 먼저 확인한다.
- frabhand의 [사용자 셸](../../src/tool.rs)은 [TurnLease](../../src/snapshots.rs)를 사용한다. 같은 작업 폴더에서
  두 작업의 변경을 구분할 수 없으면 해당 체크포인트를 남기지 않는다. 외부 편집기 등 모든 변경을 감지하는 것은 아니다.
- 회귀 검사: `cargo test --locked overlapping_turns_cannot_record_each_others_file_changes`.

## 좁은 화면의 Markdown 비교에서 유지한 차이 (`3a712af`)

Linux의 tmux 3.4에서 로컬 모의 응답 50개를 각각 36·48·64·80·96·120열, 다크·라이트에서 비교했다.
각 예제의 **본문 행과 공백 이외의 글자 스타일**을 비교한 별도 점검이다. 전체 UI나
[정식 화면 검사](../../tests/terminal_parity/screens.py)의 비교 건수가 아니다. 수정 전 480/600건에서
수정 후 558/600건이 일치했고, 이전에 일치했던 예제는 그대로였다. 남은 42건은 모두 텍스트나 배치가 다르다.

| 사례 | 차이가 난 너비 | 두 테마 합계 | frabhand가 유지하는 표시 |
|---|---|---:|---|
| 표의 `a<br>b<br />c` | 전부 | 12 | `abc`로 합치지 않고 한 셀 안에서 세 줄로 표시 |
| 긴 경로·긴 셀·8열 표 | 경로 36·48·64·80, 긴 셀 36·48, 8열 표 36 | 14 | `…`로 자르지 않고 줄바꿈, 필요하면 테두리 생략 |
| 긴 결합 이모지 | 36·48·64·80 | 8 | tmux 3.4가 이동한 칸 수를 반영해 뒤쪽 문구를 보존 |
| 문단 중간의 이미지 | 36·48 | 4 | 대체 문구를 앞에 두되, 남은 너비에 맞게 본문을 다시 배치 |
| 한국어 마침표 | 일반 문단 48, 중첩 목록 64 | 4 | 줄 첫 글자로 `.`만 남지 않게 직전 음절과 묶음 |

표와 마침표는 기존 표시 정책이다. 아래 두 가지는 실제 비교에서 글자가 보이지 않았던 경우다.
원본에 저장된 답변이 사라졌다는 뜻은 아니며, 특정 라이브러리만의 결함으로 단정하지 않는다.

- **이미지와 링크**: `[guide](https://example.org/go) ![diagram](image.png) end`를 답변에 넣는다.
  FreeHand의 36열 화면에서는 주소가 `https://exampl`에서 끊기고 다음 행이 `end`로 시작했다.
  48열에서는 `end`의 `e`까지만 보였다. frabhand에서는 주소와 마지막 단어가 모두 남는다.
- **결합 이모지**: 아래 문장을 한 문단으로 표시하고 너비를 36열로 줄인다. FreeHand에서는 `✅ OK and`가
  보이지 않았다. frabhand도 수정 전에는 마지막 `d`가 잘렸다. 다른 터미널에 일괄적으로 넓은 칸 수를
  적용하지 않는다. [실제 터미널 검사](../../tests/terminal_parity/compare.py)의
  `test_frabhand_joined_emoji_keeps_every_word_after_resize`가 다섯 너비에서 문구 보존을 확인한다.

  ```text
  Flag 🇰🇷 ZWJ 👨‍👩‍👧‍👦 🧑🏾‍💻 ♥️ ✅ OK and something longer to wrap at different widths. 끝
  ```
