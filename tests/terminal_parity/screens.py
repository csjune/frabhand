"""Compare tmux frames against pinned FreeHand over local SSE, with the same setup as compare.py.

uv run --project FreeHand python tests/terminal_parity/screens.py [path-to-frabhand]

Compare selected regions, not logos, paths, auth/account state, token estimates or clocks.
Trailing padding and styles on spaces are ignored. Use --strict for raw shortcut layout and upstream glitches.
"""
from __future__ import annotations

import argparse
import difflib
import re
import time
from pathlib import Path

from rich.ansi import AnsiDecoder
from rich.cells import cell_len

from compare import RUST, terminal


SAMPLES = {
    'headings': '# 제목 One\n\n## Second heading\n\n### Third heading',
    'inline': 'Plain **bold** *italic* `inline` and ***both***.',
    'lists': '- alpha\n- beta\n  - child\n  - next\n- end\n\n9. nine\n10. ten',
    'list-code': '1. first item\n\n   ```py\n   print("hello")\n   ```\n\n2. last item',
    'nested-number': '9. nine\n   1. child alpha\n   2. child beta\n10. ten',
    'list-wrap': '- first This is a long list item with enough text to wrap on a small terminal.\n  - second item',
    'quote-list': '> - one\n> - two\n>   - sub\n> - end',
    'quote-wrap': '> An important block of quoted text with **bold** content and words that wrap in a terminal.',
    'quote-table': '> | Name | Value |\n> |---|---|\n> | a | b |',
    'quotes': '> first line\n>\n> > nested **quote**\n>\n> last line',
    'links': 'Visit [the guide](https://example.org/manual) for details.',
    'table': '| Language | Example |\n|---|---|\n| **Rust** | `let` |\n| 한국어 | *테스트* |',
    'checkbox': '- [x] test done **yes**\n- [ ] TODO\n  - [X] sub-item',
    'html-key': '비교 <kbd>Ctrl</kbd> + <b>Enter</b> and A<br>B &amp; 한글 &lt;신호&gt;.',
    'space': 'left\u00a0right &nbsp; &copy; `a\u00a0b`',
    'comment': 'before\n\n<!-- hidden\nsecond line\n-->\n\nafter',
    'blank-code': '```text\n\n    block\n\n    next\n\n```',
    'empty-code': '```\n```',
    'mixed-images': '[docs](guide) ![map](x.png) ![](img/y.png) **end**',
    'image-only': '![](logo.png)',
    'email': '<reader@example.org> [local file](<src/my files/file.rs>)',
    'rule': 'above\n\n---\n\nbelow',
    'indent': '```python\nif ready:\n\tstart()\n\tif nested:\n\t\tfinish()\n```',
    'patch': '```diff\n--- old.rs\n+++ new.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n```',
    'json': '```json\n{ "flag": true, "data": [1, 2], "key": null }\n```',
    'rust': '```rust\nfn greet(name: &str) -> String {\n    format!("Hello, {name}!")\n}\n```',
    'code': '```ts\nconst retries: number = 42; // checked\n```',
    'korean': '한글과 English가 섞인 문장에서 줄바꿈을 확인합니다. ' * 3 + '마지막입니다。',
    'punctuation': '가나다라마바사아자차카타파하' * 3 + '（닫기） 마침표。' * 4,
    'wide': '한글 😀 cafe\u0301 🦀 문장 ' * 6 + '끝',
    'url': '한글 https://example.org/' + 'long-path/' * 9 + 'end',
}
SAMPLE = ['Streaming **ready**\n\n', '\n\n'.join(f'Section {name}\n\n{text}' for name, text in SAMPLES.items()),
          '\n\nSection done']
WIDTHS = (48, 80, 120)


def rows(pane):
    decoder = AnsiDecoder()
    result = []
    for line in pane.splitlines():
        rich = decoder.decode_line(line)
        text = rich.plain.rstrip()
        styles = [''] * len(text)
        for span in rich.spans:
            style = span.style
            attributes = [name for name in ('bold', 'italic', 'underline', 'strike') if getattr(style, name)]
            for name, color in [('fg', style.color), ('bg', style.bgcolor)]:
                if color and not color.is_default:
                    attributes.append(f'{name}={color.get_truecolor().hex}')
            for i in range(span.start, min(span.end, len(text))):
                if not text[i].isspace():
                    styles[i] = ' '.join(attributes)
        result.append((text, styles))
    return result


def shortcuts(app, pane, cursor):
    # Check deliberately different shortcuts before comparing the common bindings in column-major order.
    if app == 'freehand':
        height, width, key_width = 6, 29, 10
        different = {4: ('alt+enter', 'new line'), 9: ('esc', 'stop the model'), 10: ('esc esc', 'rewind, or clear')}
    else:
        height, width, key_width = 9, 35, 12
        different = {4: ('shift+enter', 'new line (or Ctrl+J)'), 9: ('esc esc', 'stop the model'),
                     10: ('esc esc', 'rewind/clear (idle)')}
    assert cursor == f'2 {len(pane) - height - 2}', (app, cursor)
    items = []
    for column in range(18 // height):
        x = column * width
        for row, (text, styles) in enumerate(pane[-height:]):
            assert text[x:x+2] == '  ', (app, text)
            split = x + 2 + key_width
            key = text[x+2:split].rstrip()
            label = text[split:x+width].rstrip()
            assert key and label and not label.startswith(' '), (app, text)
            index = column * height + row
            if index in different:
                assert (key, label) == different[index], (app, key, label)
                for start, part in ((x+2, key), (split, label)):
                    assert all(c == ' ' or styles[start+i] == styles[start] for i, c in enumerate(part))
                items.append((str(index), [styles[x+2]]))
                items.append((str(index), [styles[split]]))
            else:
                items.append((key, styles[x+2:x+2+len(key)]))
                items.append((label, styles[split:split+len(label)]))
    return pane[-height-3:-height] + items


def unlabelled_meter(row):
    # frabhand right-aligns the same meter (or just the percentage) without the label.
    text, styles = row
    if text.endswith('% context'):
        prefix, percent, _ = text.rsplit(' ', 2)
        label = ' context'
        at = len(prefix) + 1
        return (text[:at] + ' ' * len(label) + percent,
                styles[:at] + [''] * len(label) + styles[at:-len(label)])
    label = 'context '
    at = text.rindex(label)
    return (text[:at] + ' ' * len(label) + text[at + len(label):],
            styles[:at] + [''] * len(label) + styles[at + len(label):])


def collect(app, binary, theme, strict=False):
    frames = {}
    with terminal(app, binary, theme, SAMPLE) as (mux, keys, wait, server, _, _):
        def snap(label, width=96, marker='Ask anything'):
            # A resize may briefly leave a blank pane or a cursor at (0, 0).
            deadline = time.monotonic() + 8
            last = None
            while time.monotonic() < deadline:
                pane = mux('capture-pane', '-e', '-p', '-t', 'probe')
                cursor = mux('display-message', '-p', '-t', 'probe', '#{cursor_x} #{cursor_y}').strip()
                if marker in pane and '─' * width in pane and cursor == last and cursor != '0 0':
                    decoded = rows(pane)
                    if any(text == '─' * width for text, _ in decoded):
                        frames[label + '/cursor'] = [(cursor, [])]
                        return decoded
                last = cursor
                time.sleep(.075)
            raise AssertionError(f'{app}: no stable {label} frame with {marker}')

        def resize(width):
            mux('resize-window', '-t', 'probe', '-x', str(width), '-y', '236')

        resize(96)
        frames['startup'] = snap('startup')[-4:]
        keys('?')
        wait('search history')
        help_pane = snap('shortcuts')
        if strict:
            frames['shortcuts'] = help_pane[-9:]
        else:
            cursor = frames.pop('shortcuts/cursor')[0][0]
            frames['shortcuts'] = shortcuts(app, help_pane, cursor)
        keys('Escape')
        wait('Ask anything', absent=('search history',))
        keys('/status', 'Enter')
        wait('Credentials')
        keys('/usage', 'Enter')
        wait('This session: 0 model calls')
        commands = snap('commands')
        for label in ('Model', 'This session ', 'Tokens', 'Extras', 'This session:'):
            frames['commands/' + label.strip()] = [next(r for r in commands if r[0].lstrip().startswith(label))]
        keys('sample', 'Enter')
        wait('Streaming', 'ready')
        stream = snap('stream', marker='Streaming')
        # The sent prompt intentionally differs. Verify its geometry before comparing the streaming reply.
        if app == 'frabhand':
            first = next(i for i, r in enumerate(stream) if r[0].endswith('│ sample │')) - 1
            after = first + 3
            box = ('╭────────╮', '│ sample │', '╰────────╯')
            assert [text for text, _ in stream[first:after]] == [line.rjust(96) for line in box]
        else:
            first = next(i for i, r in enumerate(stream) if '› sample' in r[0])
            after = first + 1
            if not strict:
                # A reply now starts its own thread rather than extending the prompt's gutter.
                assert stream[after][0] == ' │'
                stream[after] = ('', [])
                text, styles = stream[after + 1]
                assert text.startswith(' ├─ ')
                stream[after + 1] = (' ╭─ ' + text[4:], styles)
        frames['stream'] = stream[first if strict else after:after + 2]
        server.resume.set()
        wait('Section done', 'Worked for')
        # The last fence is queued after the earlier languages; wait for asynchronous highlighting.
        deadline = time.monotonic() + 6
        while True:
            reply = snap('complete')
            if any('checked' in text and 'italic' in styles[text.index('checked')] for text, styles in reply):
                break
            if time.monotonic() > deadline:
                raise AssertionError(f'{app}: missing code highlighting')
        for width in WIDTHS:
            resize(width)
            reply = snap(str(width), width)
            sections = [(i, m[1]) for i, (text, _) in enumerate(reply) if (m := re.search(r'Section ([\w-]+)', text))]
            assert [name for _, name in sections] == [*SAMPLES, 'done'], (app, width, sections)
            for (start, name), (end, _) in zip(sections, sections[1:]):
                frames[f'{width}/{name}'] = reply[start:end]
        mux('set-buffer', '한글 테스트 ' * 7 + 'cursor')
        mux('paste-buffer', '-p', '-t', 'probe')
        wait('cursor')
        keys('Left', 'Left')
        for width in WIDTHS:
            resize(width)
            label = f'editor-{width}'
            reply = snap(label, width, 'cursor')
            first = next(i for i, r in enumerate(reply) if r[0].startswith('› 한글'))
            if app == 'freehand' and not strict:
                reply[-1] = unlabelled_meter(reply[-1])
            frames[label] = reply[first-1:]
    return frames


def difference(expected, actual):
    left = [row[0] for row in expected]
    right = [row[0] for row in actual]
    if left != right:
        return '\n'.join(difflib.unified_diff(left, right, 'FreeHand', 'frabhand', n=1, lineterm=''))
    for row, ((text, a), (_, b)) in enumerate(zip(expected, actual), 1):
        for i, (x, y) in enumerate(zip(a, b)):
            if x != y:
                return f'row {row}, column {cell_len(text[:i])+1} {text[i]!r}: {x or "plain"} -> {y or "plain"}'
    return ''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--strict', action='store_true')
    parser.add_argument('binary', type=Path, nargs='?', default=RUST)
    args = parser.parse_args()
    failed = 0
    for theme in ('dark', 'light'):
        expected, actual = (
            collect(app, args.binary.absolute(), theme, args.strict) for app in ('freehand', 'frabhand')
        )
        assert expected.keys() == actual.keys()
        before = failed
        for key in expected:
            # Some versions of prompt_toolkit duplicate the combining mark at the right edge.
            # Never normalize frabhand: it must preserve exactly one accent from the fixture.
            if key == '80/wide' and not args.strict:
                for i, (text, styles) in enumerate(expected[key]):
                    if text.endswith('cafe\u0301\u0301') and cell_len(text) == 79:
                        expected[key][i] = (text[:-1], styles[:-1])
                        print(f'{theme}/{key}: removed duplicate reference accent at column 79')
            diff = difference(expected[key], actual[key])
            if diff:
                failed += 1
                print(f'{theme}/{key}: {diff}', flush=True)
        print(f'{theme}: {len(expected)} comparisons, {failed - before} differences', flush=True)
    return int(failed != 0)


if __name__ == '__main__':
    raise SystemExit(main())
