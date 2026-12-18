"""Offline parity gate. Run after cargo build --locked, with tmux on PATH:
uv run --project FreeHand python tests/terminal_parity/compare.py [path-to-frabhand]

Check visible content and code colour roles, not time, brand, paths or animation phase.
Only run the pinned FreeHand module and the local build, each with an empty temporary home.
"""
from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parents[2]
RUST = ROOT / 'target/debug/frabhand'


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"data":[]}')

    def do_POST(self):
        payload = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.images.append(sum(
            1 for item in payload['input'] if item.get('role') == 'user'
            for block in item.get('content', []) if isinstance(block, dict) and block.get('type') == 'input_image'
        ))
        step = len(self.server.images)
        is_title = 'You name conversations.' in payload.get('instructions', '')
        if not is_title:
            self.server.questions.append(payload)
        if is_title:
            self.server.titles.append(payload)
            if not self.server.title_ready.wait(8):
                return
        if not self.server.sample and step == 4:
            self.send_response(503)
            self.send_header('Retry-After', '2')
            self.end_headers()
            self.wfile.write(b'{"error":{"message":"temporarily unavailable"}}')
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        events = []
        command = self.server.commands.get(step)
        if not self.server.sample and step == 3:
            command = 'echo tool-marker'
        if command:
            item = dict(type='function_call', id=f'fc{step}', call_id=f'call{step}', name='bash',
                        arguments=json.dumps(command if isinstance(command, dict) else {'command': command}))
        else:
            title = '두 번째 제목' if is_title and 'second topic' in str(payload['input']) else '자동 생성 제목'
            pieces = [getattr(self.server, 'title_text', title)] if is_title else self.server.sample or {
                1: ['abcd'] * 1000 + ['\n\n**burst complete**'],
                2: ['abcdefghij ' * 1500 + '\n\nlong answer complete'],
                5: ['recovered after retry\n\n```ts\n', 'const retries: number = 42; // checked\n', '```'],
                6: ['partial answer\n\n'],
            }[step]
            item = dict(type='message', role='assistant', id=f'msg{step}',
                        content=[dict(type='output_text', text=''.join(pieces))])
            events.extend(dict(type='response.output_text.delta', delta=t, item_id=item['id'],
                               content_index=0, output_index=0) for t in pieces)
        if self.server.sample:
            self.send_events(events[:1])
            if not self.server.resume.wait(15):
                return
            events = events[1:]
        if self.server.sample or step != 6:
            events.append(dict(type='response.output_item.done', item=item, output_index=0))
            usage = dict(input_tokens=self.server.input_tokens, output_tokens=100)
            result = dict(status='completed', output=[item], usage=usage)
            events.append(dict(type='response.completed', response=result))
        if self.server.interval:
            for chunk in events:
                self.send_events([chunk])
                time.sleep(self.server.interval)
        else:
            self.send_events(events)
        if not self.server.sample and step == 6:
            self.server.stop.wait(15)

    def send_events(self, events):
        body = ''.join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events)
        self.wfile.write(body.encode())
        self.wfile.flush()


@contextmanager
def terminal(app, binary, theme='dark', sample=None, titles='off', snapshots=False, extra=(), compaction=None,
             trust_answer=None):
    with tempfile.TemporaryDirectory() as folder, ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        root = Path(folder)
        server.images = []
        server.input_tokens = 1000
        server.commands = {}
        server.titles = []
        server.questions = []
        server.title_ready = threading.Event()
        server.stop = threading.Event()
        server.resume = threading.Event()
        server.sample = sample
        server.interval = 0
        cwd = root / 'project'
        cwd.mkdir()
        cfg = root / ('.' + app)
        cfg.mkdir()
        settings = dict(projects={str(cwd): 'trusted'}, theme=theme, snapshots=snapshots, model='gpt-5',
                        reasoning_effort='high', next_question=False, session_titles=titles)
        if trust_answer is not None:
            settings['projects'] = {}
            (cwd / 'AGENTS.md').write_text('Test instructions')
        if compaction is not None:
            settings['compaction'] = compaction
        (cfg / 'config.json').write_text(json.dumps(settings))
        Image.new('RGB', (4, 4), 'red').save(root / 'blank.png')
        paste = root / 'wl-paste'
        paste.write_text('#!/bin/sh\nif [ "$1" = --list-types ]; then echo image/png; else cat "$HOME/blank.png"; fi\n')
        paste.chmod(0o700)
        env = dict(HOME=str(root), PATH=f"{root}:{os.environ['PATH']}", LANG='C.UTF-8', TERM='xterm-256color',
                   WAYLAND_DISPLAY='mock', COLORTERM='truecolor', PROMPT_TOOLKIT_COLOR_DEPTH='DEPTH_24_BIT',
                   PYTHONPATH=str(ROOT / 'FreeHand/src'), PYTHONDONTWRITEBYTECODE='1')

        def mux(*args):
            return subprocess.check_output(['tmux', '-S', str(root / 'mux'), '-f', '/dev/null', *args],
                                           cwd=cwd, env=env, text=True, timeout=5)

        def keys(*args):
            mux('send-keys', '-t', 'probe', *args)

        def wait(*markers, absent=()):
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline:
                pane = mux('capture-pane', '-p', '-t', 'probe')
                if all(m in pane for m in markers) and not any(m in pane for m in absent):
                    return pane
                time.sleep(.05)
            raise AssertionError(f'{app}: expected {markers}, without {absent}\n{pane}')

        command = [sys.executable, '-m', 'freehand'] if app == 'freehand' else [str(binary), '--auth', 'none']
        command.extend(['--api-base', f'http://127.0.0.1:{server.server_port}/v1', '--model', 'gpt-5', *extra])
        mux('new-session', '-d', '-x', '96', '-y', '36', '-s', 'probe', *command)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            if trust_answer is not None:
                wait("Trust this project's instructions and skills? [Y/n]")
                keys(*trust_answer)
            wait('Ask anything')
            yield mux, keys, wait, server, cfg, command
        finally:
            server.title_ready.set()
            server.stop.set()
            server.resume.set()
            server.shutdown()
            mux('kill-server')


def rewind(app, keys, wait, label, *, files=False, changed=False):
    if app == 'freehand':
        keys('Escape', 'Escape')
    else:
        keys('/rewind', 'Enter')
    wait('❯ ' + label)
    keys('Enter')
    wait('Restore code' if files else 'Restore conversation', 'Never mind')
    # FreeHand puts Cancel last and only offers the combined action when there are file changes.
    index = (2 if files else int(changed)) if app == 'freehand' else (2 if files else 1)
    keys(*(['Down'] * index), 'Enter')
    wait('Rewound to before', 'Ask anything' if files else '› ' + label)


def edit_context(cfg, keys, wait, contents, expected):
    # Limit the fake editor to the disposable session, even when the real editor is on PATH.
    editor = cfg.parent / 'vi'
    (cfg.parent / 'edited').write_text(contents)
    editor.write_text('#!/bin/sh\ncase "$1" in "$HOME"/.*hand/sessions/*/transcript.json) '
                      'cat "$HOME/edited" > "$1";; *) exit 1;; esac\n')
    editor.chmod(0o700)
    keys('/context', 'Enter')
    wait(expected, 'Ask anything')


class Parity(unittest.TestCase):
    def until(self, predicate, failure):
        deadline = time.monotonic() + 6
        while not predicate():
            self.assertLess(time.monotonic(), deadline, failure)
            time.sleep(.05)

    def start_edit(self, app, probe, *, model=False, block=False):
        _, keys, wait, server, cfg, _ = probe
        server.input_tokens = 90000
        server.resume.set()
        keys('question A', 'Enter')
        wait('Worked for', 'end one')
        path, = (cfg / 'sessions').glob('*/transcript.json')
        if model:
            # Read only the disposable session; keep a copy of exactly what the editing tool received.
            script = cfg.parent / 'project' / 'shorten.py'
            script.write_text('import json\nfrom pathlib import Path\n'
                              f'p = Path.home() / {str(path.relative_to(cfg.parent))!r}\n'
                              'Path("before.json").write_bytes(p.read_bytes())\n'
                              'state = json.loads(p.read_text())\n'
                              'items = state if isinstance(state, list) else state["items"]\n'
                              'next(i for i in items if i.get("role") == "assistant")["content"][0]["text"] = "short"\n'
                              'p.write_text(json.dumps(state))\n')
            server.commands[2] = 'python3 shorten.py'
        else:
            original = json.loads(path.read_text())
            edited = json.loads(path.read_text())
            items = edited if isinstance(edited, list) else edited['items']
            next(i for i in items if i.get('role') == 'assistant')['content'][0]['text'] = 'short'
            edit_context(cfg, keys, wait, json.dumps(edited),
                         'Your edits' if app == 'freehand' else 'Reloaded transcript')
        server.sample = ['response after edit\n\n']
        if block:
            server.resume.clear()
        keys('question B', 'Enter')
        if model:
            snapshot = cfg.parent / 'project' / 'before.json'
            self.until(lambda: len(server.questions) == 3, 'model call did not continue during edit')
            original = json.loads(snapshot.read_text())
        return original if isinstance(original, list) else original['items']

    def test_context_animation_preserves_order_and_uses_upstream_estimate(self):
        sys.path.insert(0, str(ROOT / 'FreeHand/src'))
        try:
            from freehand.runtime.agent import estimate_tokens
        finally:
            sys.path.pop(0)
        for model in (False, True):
            during = 'The model is editing its own context' if model else 'Loading your edited context'
            done = 'The model edited its own context' if model else 'You edited the context'
            for app in ('freehand', 'frabhand'):
                sample = ['long reply. ' * 320 + 'end one']
                with self.subTest(model=model, app=app), terminal(app, RUST, sample=sample) as probe:
                    _, _, wait, server, _, _ = probe
                    before = self.start_edit(app, probe, model=model)
                    if model and app == 'frabhand':
                        self.assertEqual(before[-1]['type'], 'function_call')
                        before.pop()  # The command being executed is not part of the billed input.
                    after = json.loads(json.dumps(before))
                    next(i for i in after if i.get('role') == 'assistant')['content'][0]['text'] = 'short'
                    estimated, _, _ = estimate_tokens(90000, before, after)
                    note = f'{done} · 90.0K → ≈{estimated / 1000:.1f}K tokens ({(estimated - 90000) / 900:+.0f}%)'
                    pane = wait(during, '━')
                    self.assertNotIn('response after edit', pane)
                    self.assertNotIn('response after edit', wait(note))
                    pane = wait(note, 'response after edit', 'Ask anything', absent=(during,))
                    self.assertEqual(pane.count(done), 1)
                    self.assertLess(pane.index(done), pane.index('response after edit'))
                    self.assertEqual(len(server.questions), 3 if model else 2)

    def test_frabhand_context_animation_picker_and_fast_stage_with_scroll(self):
        sample = ['long reply. ' * 1200 + 'end one']
        with terminal('frabhand', RUST, sample=sample) as probe:
            mux, keys, wait, _, cfg, _ = probe
            keys('/context-animation', 'Enter')
            wait('❯ original', 'Footer only')
            keys('Down', 'Enter')
            wait('Context animation: fast')
            self.assertEqual(json.loads((cfg / 'config.json').read_text())['context_animation'], 'fast')
            self.start_edit('frabhand', probe)
            wait('Loading your edited context')
            keys('-l', '\033[<64;10;10M' * 4 + 'draft')
            wait('newer lines', '› draft')
            mux('resize-window', '-t', 'probe', '-x', '65', '-y', '24')
            wait('newer lines', '› draft', absent=('─' * 66,))
            keys('End')
            wait('You edited the context', 'response after edit', '› draft', absent=('newer lines',))

    def test_frabhand_context_animation_compacts_before_reply_and_reflows(self):
        sample = ['old detail. ' * 1400 + 'first complete']
        settings = dict(enabled=True, threshold_tokens=400, keep_recent_tokens=1)
        with terminal('frabhand', RUST, sample=sample, compaction=settings) as probe:
            mux, keys, wait, server, _, _ = probe
            server.resume.set()
            keys('/context-animation fast', 'Enter')
            wait('Context animation: fast')
            keys('question A', 'Enter')
            wait('Worked for', 'first complete')
            server.sample = ['response after compaction']
            keys('question B', 'Enter')
            during = wait('Compacting context')
            self.assertNotIn('Loading your edited context', during)
            self.assertNotIn('response after compaction', during)
            pane = wait('Context compacted · ', 'response after compaction', 'Ask anything')
            self.assertEqual(len(server.questions), 3)
            self.assertEqual(server.questions[1]['tools'], [])
            self.assertEqual(pane.count('Context compacted'), 1)
            self.assertLess(pane.index('Context compacted'), pane.index('response after compaction'))
            note = re.search(r'◆ Context compacted · ([^\n]+ → ≈[^\n]+ tokens \(-\d+%\))', pane)
            self.assertIsNotNone(note, pane)
            # The leading space isn't in the match: make the window one cell too narrow for this result.
            mux('resize-window', '-t', 'probe', '-x', str(len(note[0])), '-y', '36')
            wait('◆ Compacted · ' + note[1], 'response after compaction')
            mux('resize-window', '-t', 'probe', '-x', '96', '-y', '36')
            wait(note[0], 'response after compaction')

    def test_frabhand_context_animation_nonblocking_modes(self):
        for mode in ('minimal', 'off'):
            sample = ['long reply. ' * 320 + 'end one']
            with self.subTest(mode=mode), terminal('frabhand', RUST, sample=sample) as probe:
                mux, keys, wait, _, cfg, _ = probe
                keys(f'/context-animation {mode}', 'Enter')
                wait(f'Context animation: {mode}')
                keys('/context-animation invalid', 'Enter')
                wait('use /context-animation')
                self.assertEqual(json.loads((cfg / 'config.json').read_text())['context_animation'], mode)
                self.start_edit('frabhand', probe)
                self.until(lambda: 'response after edit' in mux('capture-pane', '-p', '-t', 'probe'),
                           'footer-only animation held back the response')
                wait('You edited the context', 'Ask anything', absent=('Loading your edited context',))

    def test_frabhand_activity_follows_the_last_message(self):
        # Hold the first reply before any text, then the next one mid-stream.
        with terminal('frabhand', RUST, sample=['', 'first reply']) as (mux, keys, wait, server, _, _):
            keys('first question', 'Enter')
            lines = wait('first question', 'Thinking…').splitlines()
            bubble = next(i for i, row in enumerate(lines) if '╰─' in row)
            self.assertIn('Thinking…', lines[bubble + 2])
            server.resume.set()
            wait('first reply', 'Worked for')
            server.resume.clear()
            server.sample = ['partial reply']
            keys('second question', 'Enter')
            for height in (36, 16, 48):
                mux('resize-window', '-t', 'probe', '-y', str(height))
                lines = wait('partial reply', 'Writing…', 'Write to the model').splitlines()
                reply = next(i for i, row in enumerate(lines) if 'partial reply' in row)
                self.assertEqual(lines[reply + 1].strip(), '│')
                self.assertIn('Writing…', lines[reply + 2])
            server.resume.set()
            wait('Ask anything', 'partial reply', absent=('Writing…',))

    def test_frabhand_esc_confirmation_is_scoped_to_consecutive_presses(self):
        with terminal('frabhand', RUST, sample=['held answer']) as (_, keys, wait, server, _, _):
            keys('test', 'Enter')
            wait('esc esc to interrupt')
            keys('C-f')
            wait('Find conversation')
            keys('Escape')
            wait('esc esc to interrupt', absent=('Find conversation', 'Press Esc again to stop'))
            keys('Escape')
            wait('Press Esc again to stop', absent=('Interrupted',))
            keys('draft')
            wait('draft', 'esc esc to interrupt', absent=('Press Esc again to stop',))
            keys('Escape')
            wait('Press Esc again to stop', 'draft', absent=('Interrupted',))
            wait('esc esc to interrupt', 'draft', absent=('Press Esc again to stop',))
            keys('Escape')
            wait('Press Esc again to stop', 'draft', absent=('Interrupted',))
            server.resume.set()
            wait('Worked for', 'held answer', 'draft', absent=('Press Esc again to stop', 'Interrupted'))

    def test_frabhand_cancel_during_context_animation(self):
        with terminal('frabhand', RUST, sample=['long reply. ' * 320 + 'end one']) as probe:
            mux, keys, wait, server, _, _ = probe
            self.start_edit('frabhand', probe, block=True)
            wait('Loading your edited context')
            self.until(lambda: len(server.questions) == 2, 'model never received the next prompt')
            keys('Escape')
            wait('Press Esc again to stop', absent=('Interrupted',))
            keys('Escape')
            self.until(lambda: 'Interrupted' in mux('capture-pane', '-p', '-t', 'probe'),
                       'interrupt waited for the whole animation')
            pane = wait('You edited the context', 'Interrupted', absent=('Loading your edited context',))
            self.assertLess(pane.index('You edited the context'), pane.index('Interrupted'))
            self.assertEqual(pane.count('You edited the context'), 1)

    def test_context_edit_cannot_rebind_old_files_to_new_question(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['done'], snapshots=app == 'freehand') as probe:
                mux, keys, wait, server, cfg, _ = probe
                cwd = cfg.parent / 'project'
                server.commands = {1: 'echo first > a.txt', 3: 'echo second > b.txt'}
                server.resume.set()
                keys('make A', 'Enter')
                wait('Worked for')
                edit_context(cfg, keys, wait, '{"items":[]}',
                             'Your edits' if app == 'freehand' else 'Reloaded transcript')
                keys('make B', 'Enter')
                self.until(lambda: mux('capture-pane', '-p', '-t', 'probe').count('Worked for') == 2,
                           'second question did not finish')
                self.assertTrue((cwd / 'b.txt').exists())
                rewind(app, keys, wait, 'make B', files=app == 'freehand')
                self.assertEqual((cwd / 'a.txt').read_text(), 'first\n')
                self.assertEqual((cwd / 'b.txt').exists(), app == 'frabhand')

    def test_invalid_context_edit_keeps_conversation_usable(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['answer']) as probe:
                _, keys, wait, server, cfg, _ = probe
                server.resume.set()
                keys('original question', 'Enter')
                wait('Worked for')
                edit_context(cfg, keys, wait, '{bad', 'Your edits' if app == 'freehand' else 'Invalid edit')
                keys('new question', 'Enter')
                self.until(lambda: len(server.questions) == 2, 'invalid edit blocked the next question')
                self.assertIn('original question', str(server.questions[-1]['input']))

    def test_edited_history_is_available_to_copy_and_export_but_not_resent(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['earlier reply']) as probe:
                _, keys, wait, server, cfg, _ = probe
                root = cfg.parent
                clipboard = root / 'wl-copy'
                clipboard.write_text('#!/bin/sh\ncat > "$HOME/copied"\n')
                clipboard.chmod(0o700)
                server.resume.set()
                keys('earlier question ', 'C-v')
                wait('[Image #1]')
                keys('Enter')
                wait('Worked for')
                edit_context(cfg, keys, wait, '{"items":[]}',
                             'Your edits' if app == 'freehand' else 'Reloaded transcript')
                server.sample = ['later reply']
                keys('later question', 'Enter')
                wait('later reply')
                self.assertEqual(server.images, [1, 0])
                self.assertNotIn('earlier question', str(server.questions[-1]['input']))
                self.assertNotIn('earlier reply', str(server.questions[-1]['input']))
                keys('/copy 2', 'Enter')
                self.until(lambda: (root / 'copied').is_file(), 'earlier reply not copied')
                self.assertEqual((root / 'copied').read_text().strip(), 'earlier reply')
                for name in ['all.md', 'all.html']:
                    keys('/export ' + name, 'Enter')
                    target = root / 'project' / name
                    self.until(target.is_file, 'missing export: ' + name)
                    text = target.read_text()
                    for marker in ['earlier question', 'earlier reply', 'later question', 'later reply']:
                        self.assertIn(marker, text)
                    if name.endswith('.html'):
                        self.assertIn('data:image/png;base64,', text)

    def test_shareable_exports_embed_images_but_not_private_shell(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['final reply']) as probe:
                _, keys, wait, server, cfg, _ = probe
                cwd = cfg.parent / 'project'
                server.commands[1] = 'printf tool-%s marker'
                server.resume.set()
                keys('!printf shared-%s output', 'Enter')
                wait('shared-output')
                keys('!!printf private-%s output', 'Enter')
                wait('private-output')
                keys('inspect ', 'C-v')
                wait('[Image #1]')
                keys('Enter')
                wait('Worked for')
                for name in ['report.md', 'report.html']:
                    keys('/export ' + name, 'Enter')
                    target = cwd / name
                    self.until(target.is_file, 'missing export: ' + name)
                    exported = target.read_text()
                    for marker in ['shared-output', 'tool-marker', 'final reply', 'inspect']:
                        self.assertIn(marker, exported)
                    self.assertNotIn('private-output', exported)
                    self.assertNotIn('private-%s', exported)
                    self.assertNotIn('<environment>', exported)
                    if name.endswith('.html'):
                        self.assertIn('<img', exported)
                        self.assertIn('data:image/png;base64,', exported)

    def test_timed_out_tool_keeps_output_and_closes_hook(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['reply']) as probe:
                mux, keys, wait, server, cfg, command = probe
                config = cfg / 'config.json'
                settings = json.loads(config.read_text())
                settings['hooks'] = {'post_bash': 'cat >> completed.json'}
                config.write_text(json.dumps(settings))
                mux('respawn-pane', '-k', '-t', 'probe', *command)
                wait('Ask anything')
                server.commands[1] = dict(command='printf partial-%s output; sleep 30', timeout_s=1)
                server.resume.set()
                keys('test timeout', 'Enter')
                wait('Worked for')
                self.assertEqual(len(server.questions), 2)
                output = next(t['output'] for t in server.questions[-1]['input']
                              if t.get('type') == 'function_call_output')
                self.assertIn('partial-output', output)
                self.assertIn('1s timeout', output)
                hook = json.loads((cfg.parent / 'project/completed.json').read_text())
                self.assertEqual(hook['exit_code'], -9)

    def test_queued_text_does_not_discover_late_images(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['generating now\n\n']) as probe:
                _, keys, wait, server, cfg, _ = probe
                keys('work', 'Enter')
                wait('generating now')
                keys('see late.png', 'Enter')
                wait('see late.png', absent=('› see late.png',))
                Image.new('RGB', (4, 4), 'red').save(cfg.parent / 'project/late.png')
                server.resume.set()
                self.until(lambda: len(server.questions) == 2, 'queued text not sent')
                self.assertEqual(server.images, [0, 0])
                self.assertIn('see late.png', str(server.questions[-1]['input']))

    def test_busy_image_and_clipboard_stay_in_draft(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['ongoing work\n\n']) as probe:
                _, keys, wait, server, cfg, _ = probe
                image = cfg.parent / 'project/example.png'
                Image.new('RGB', (4, 4), 'blue').save(image)
                keys('work', 'Enter')
                wait('ongoing work')
                keys('look at example.png', 'Enter')
                wait('› look at example.png')
                Image.new('RGB', (4, 4), 'red').save(image)
                keys('Space', 'C-v')
                wait('example.png', '[Image #1]')
                server.resume.set()
                wait('Worked for', '› look at example.png', '[Image #1]')
                self.assertEqual(server.images, [0])
                keys('Enter')
                self.until(lambda: len(server.questions) == 2, 'draft not sent on explicit Enter')
                self.assertEqual(server.images, [0, 2])

    def test_busy_command_expands_at_submission(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['ongoing work\n\n']) as probe:
                _, keys, wait, server, cfg, _ = probe
                (cfg / 'commands').mkdir()
                command = cfg / 'commands/notes.md'
                command.write_text('original-command $ARGUMENTS')
                keys('work', 'Enter')
                wait('ongoing work')
                keys('/notes sample', 'Enter')
                wait('sample', absent=('› /notes sample',))
                command.write_text('modified-command $ARGUMENTS')
                server.resume.set()
                self.until(lambda: len(server.questions) == 2, 'custom command not queued')
                self.assertIn('original-command sample', str(server.questions[-1]['input']))
                self.assertNotIn('modified-command', str(server.questions[-1]['input']))

    def test_image_mentions_after_prose_and_command_expansion(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['reply']) as probe:
                _, keys, wait, server, cfg, _ = probe
                cwd = cfg.parent / 'project'
                (cfg / 'commands').mkdir()
                (cfg / 'commands/notes.md').write_text('inspect report.png $ARGUMENTS')
                for file in ('report.png', 'a file.png'):
                    Image.new('RGB', (4, 4), 'red').save(cwd / file)
                server.resume.set()
                keys("Don't ignore report.png and 'a file.png'", 'Enter')
                wait('Worked for')
                keys('/notes sample', 'Enter')
                self.until(lambda: len(server.questions) == 2, 'expanded prompt not sent')
                self.assertIn('inspect report.png sample', str(server.questions[-1]['input']))
                self.assertEqual(server.images, [2, 3])

    def test_attachment_failure_does_not_drop_text_or_valid_images(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['reply']) as probe:
                _, keys, wait, server, cfg, _ = probe
                cwd = cfg.parent / 'project'
                (cwd / 'bad.png').write_bytes(b'not a picture')
                names = [f'p{i}.png' for i in range(9)]
                for file in names:
                    Image.new('RGB', (4, 4), 'red').save(cwd / file)
                server.resume.set()
                keys('read bad.png please', 'Enter')
                wait('not attached', 'Worked for')
                self.assertIn('read bad.png please', str(server.questions[0]['input']))
                keys('compare bad.png ' + ' '.join(names), 'Enter')
                wait('Only 8 images')
                self.until(lambda: len(server.questions) == 2, 'image limit rejected the whole message')
                self.assertEqual(server.images, [0, 8])

    def test_startup_commands_stay_local(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['reply']) as probe:
                mux, keys, wait, server, _, command = probe
                server.resume.set()
                mux('respawn-pane', '-k', '-t', 'probe', *command, '/status')
                wait('This session', 'Ask anything')
                mux('respawn-pane', '-k', '-t', 'probe', *command, '!!printf local-%s only')
                wait('local-only', 'Ask anything')
                self.assertFalse(server.questions)
                keys('next question', 'Enter')
                wait('Worked for')
                payload, = server.questions
                self.assertNotIn('printf local-', str(payload['input']))
                self.assertNotIn('local-only', str(payload['input']))

    def test_interactive_command_case(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['reply']) as probe:
                _, keys, wait, server, cfg, _ = probe
                (cfg / 'commands').mkdir()
                (cfg / 'commands/checkit.md').write_text('expanded marker')
                server.resume.set()
                keys('/CHECKIT topic', 'Enter')
                wait('Worked for')
                self.assertIn('/CHECKIT topic', str(server.questions[0]['input']))
                self.assertNotIn('expanded marker', str(server.questions[0]['input']))

    def test_fork_requires_a_conversation(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['answer']) as probe:
                _, keys, wait, server, cfg, _ = probe
                server.resume.set()
                initial, = (cfg / 'sessions').iterdir()
                keys('/fork', 'Enter')
                wait('Nothing to fork yet: send a message first.')
                self.assertEqual(list((cfg / 'sessions').iterdir()), [initial])
                self.assertFalse(server.questions)
                keys('one question', 'Enter')
                wait('Worked for')
                keys('/branch', 'Enter')
                wait('Forked', 'one question')
                self.assertEqual(len(list((cfg / 'sessions').iterdir())), 2)
                self.assertEqual(len(server.questions), 1)

    def test_new_keeps_explicit_model_and_effort_changes(self):
        for app, busy in [('freehand', False), ('frabhand', False), ('frabhand', True)]:
            session = terminal(app, RUST, sample=['reply\n\n'], extra=('--effort', 'high'))
            with self.subTest(app=app, busy=busy), session as probe:
                _, keys, wait, server, _, _ = probe
                if busy:
                    keys('work', 'Enter')
                    wait('reply')
                keys('/model gpt-5.1', 'Enter')
                wait('Next turn: gpt-5.1' if busy else 'Model: gpt-5.1')
                keys('/effort low', 'Enter')
                if busy:
                    wait('low', absent=('› /effort low',))
                else:
                    wait('low', 'Ask anything')
                server.resume.set()
                if busy:
                    wait('Worked for', 'Ask anything')
                keys('/new', 'Enter')
                wait('Ask anything', 'gpt-5.1', 'low', absent=('Model: gpt-5.1', 'Worked for'))
                keys('new work', 'Enter')
                wait('Worked for', 'new work')
                self.assertEqual(server.questions[-1]['model'], 'gpt-5.1')
                self.assertEqual(server.questions[-1]['reasoning']['effort'], 'low')

    def test_ctrl_u_edits_draft_without_withdrawing_queue(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['partial reply\n\n']) as probe:
                _, keys, wait, server, _, _ = probe
                keys('work', 'Enter')
                wait('partial reply')
                keys('queued-A', 'Enter', 'unsent-B')
                wait('queued-A', '› unsent-B')
                keys('C-u')
                wait('queued-A', absent=('› queued-A', 'unsent-B'))
                if app == 'frabhand':
                    keys('C-z')
                    wait('› unsent-B', 'queued-A')
                server.resume.set()
                self.until(lambda: len(server.questions) == 2, 'queued message was lost')
                payload = str(server.questions[-1]['input'])
                self.assertIn('queued-A', payload)
                self.assertNotIn('unsent-B', payload)

    def test_rewind_keeps_files_from_discarded_branch(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['done'], snapshots=app == 'freehand') as probe:
                _, keys, wait, server, cfg, _ = probe
                cwd = cfg.parent / 'project'
                server.commands = {1: 'echo keep > a.txt', 3: 'echo remove > b.txt'}
                server.resume.set()
                keys('create A', 'Enter')
                wait('Worked for')
                rewind(app, keys, wait, 'create A', changed=True)
                self.assertTrue((cwd / 'a.txt').is_file())
                keys('C-c')
                wait('Ask anything')
                keys('create B', 'Enter')
                wait('Worked for', 'create B')
                self.assertTrue((cwd / 'b.txt').is_file())
                rewind(app, keys, wait, 'create B', files=app == 'freehand')
                self.assertEqual((cwd / 'a.txt').read_text(), 'keep\n')
                self.assertEqual((cwd / 'b.txt').exists(), app == 'frabhand')

    def test_continue_after_full_rewind(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['mock reply']) as probe:
                mux, keys, wait, server, cfg, command = probe
                server.resume.set()
                keys('older project', 'Enter')
                wait('Worked for')
                older, = (cfg / 'sessions').iterdir()
                keys('/new', 'Enter')
                wait('Ask anything', absent=('older project',))
                keys('second project', 'Enter')
                wait('Worked for', 'second project')
                newer, = set((cfg / 'sessions').iterdir()) - {older}
                rewind(app, keys, wait, 'second project')
                keys('C-c')
                wait('Ask anything')
                mux('set-option', '-t', 'probe', 'remain-on-exit', 'on')
                keys('C-d')
                self.until(lambda: mux('display-message', '-p', '-t', 'probe', '#{pane_dead}').strip() == '1',
                           'terminal did not exit')
                if app == 'frabhand':
                    wait('frabhand -c resumes it here')
                mux('respawn-pane', '-t', 'probe', *command, '-c')
                wait('Ask anything', absent=('older project',))
                keys('continued project', 'Enter')
                wait('Worked for', 'continued project')
                transcript, = newer.rglob('transcript.json')
                self.assertIn('continued project', transcript.read_text())
                self.assertNotIn('older project', str(server.questions[-1]['input']))

    def test_first_question_context(self):
        for app in ('freehand', 'frabhand'):
            for shell in (False, True):
                session = terminal(app, RUST, sample=['main answer'], titles='auto' if shell else 'off')
                with self.subTest(app=app, shell=shell), session as probe:
                    _, keys, wait, server, cfg, _ = probe
                    (cfg.parent / 'project/AGENTS.md').write_text('project-instruction-marker')
                    server.resume.set()
                    server.title_ready.set()
                    if shell:
                        keys('!printf shell-%s before', 'Enter')
                        wait('shell-before', 'Ask anything')
                    keys('first question', 'Enter')
                    wait('main answer', 'Worked for')
                    if shell:
                        self.until(lambda: server.titles, 'title missing after shell command')
                        self.assertIn('shell-before', str(server.questions[0]['input']))
                    else:
                        rewind(app, keys, wait, 'first question')
                        keys('Enter')
                        wait('main answer', 'Worked for')
                    keys('next question', 'Enter')
                    self.until(lambda: len(server.questions) == (2 if shell else 3), 'missing follow-up')
                    for payload in server.questions:
                        content = str(payload['input'])
                        self.assertEqual(content.count('<environment>'), 1)
                        self.assertEqual(content.count('project-instruction-marker'), 1)

    def test_literal_history_does_not_turn_into_a_shell_command(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=['regular reply']) as probe:
                mux, keys, wait, server, _, _ = probe
                server.resume.set()
                keys(' !printf example-%s history', 'Enter')
                wait('Worked for')
                keys('Up')
                wait('›  !printf example-%s history')
                keys('Enter')
                deadline = time.monotonic() + 5
                while len(server.images) < 2:
                    self.assertLess(time.monotonic(), deadline, 'recalled message was not sent')
                    time.sleep(.05)
                self.assertNotIn('example-history', mux('capture-pane', '-p', '-t', 'probe'))

    def test_settings_picker_focus_wrap_and_hidden_input(self):
        with terminal('frabhand', RUST) as (mux, keys, wait, server, cfg, _):
            mux('resize-window', '-t', 'probe', '-x', '48', '-y', '16')
            keys('/effort', 'Enter')
            wait('❯ high · current', absent=('⌕', '─' * 48))
            self.assertEqual(mux('display-message', '-p', '-t', 'probe', '#{cursor_flag}').strip(), '0')
            mux('set-buffer', 'low')
            mux('paste-buffer', '-p', '-t', 'probe')
            keys('l', 'Enter')
            wait('Effort: high', 'Ask anything')
            self.assertEqual(mux('display-message', '-p', '-t', 'probe', '#{cursor_flag}').strip(), '1')
            keys('/theme', 'Enter')
            wait('❯ dark · current', absent=('⌕',))
            keys('Escape')
            wait('Ask anything')
            keys('/thinking', 'Enter')
            wait('❯ titles · current', '     conversation', absent=('⌕', 'con…'))
            mux('resize-window', '-t', 'probe', '-x', '96', '-y', '24')
            wait('Keep reasoning summaries in the conversation')
            keys('Down', 'Enter')
            wait('Thinking: full')
            keys('/thinking', 'Enter')
            wait('❯ full · current')
            self.assertEqual(json.loads((cfg / 'config.json').read_text())['reasoning_effort'], 'high')
            self.assertFalse(server.images)

    def test_new_project_trust_defaults_to_yes_but_not_on_eof(self):
        for keys, decision in [(('Enter',), 'trusted'), (('n', 'Enter'), 'untrusted'), (('C-d',), None)]:
            with self.subTest(keys=keys), terminal('frabhand', RUST, trust_answer=keys) as ctx:
                cfg = ctx[4]
                project = str((cfg.parent / 'project').resolve())
                settings = json.loads((cfg / 'config.json').read_text())
                self.assertEqual(settings['projects'].get(project), decision)
                session, = (cfg / 'sessions').glob('*/config.json')
                self.assertEqual(json.loads(session.read_text())['trusted'], decision == 'trusted')

    def test_conversation_find_preserves_match_and_draft_after_resize(self):
        sample = ['두 번째 AbC검색 · 세 번째 abc검색']
        with terminal('frabhand', RUST, sample=sample) as (mux, keys, wait, server, _, _):
            server.resume.set()
            keys('첫 번째 ABC검색', 'Enter')
            wait('세 번째', 'Ask anything')
            keys('unfinished draft', 'C-f', 'abc검색')
            wait('3/3 · Enter select')
            keys('Enter', 'n')
            wait('2/3 · Enter select')
            mux('resize-window', '-t', 'probe', '-x', '48', '-y', '18')
            wait('2/3 · Enter select')
            keys('N')
            wait('3/3 · Enter select')
            keys('Escape')
            wait('unfinished draft', absent=('Enter select',))

    def test_searchable_pickers_explain_empty_results(self):
        with terminal('frabhand', RUST) as (mux, keys, wait, server, _, _):
            mux('resize-window', '-t', 'probe', '-x', '48', '-y', '16')
            keys('/resume', 'Enter')
            wait('⌕', 'No earlier sessions.', 'Ctrl+R rename', 'Ctrl+D delete', 'Ctrl+T trash', 'Tab FreeHand')
            keys('Escape')
            wait('Ask anything')
            keys('/model', 'Enter')
            wait('⌕', 'No models listed', 'Ctrl+R refresh')
            keys('unlisted')
            wait('No matches', 'Enter uses the typed model ID')
            keys('Escape')
            wait('Ask anything')
            self.assertFalse(server.images)

    def test_menu_widths_and_languages(self):
        for width in (48, 80):
            for lang in ('en', 'ko'):
                with self.subTest(width=width, lang=lang), terminal(
                    'frabhand', RUST, sample=['demo\n\n```py\nprint(1)\n```\n\n```rs\nlet x = 1;\n```']
                ) as (mux, keys, wait, server, cfg, _):
                    mux('resize-window', '-t', 'probe', '-x', str(width), '-y', '20')
                    ko = lang == 'ko'
                    idle = '질문 입력' if ko else 'Ask anything'
                    keys('/language', 'Enter')
                    wait('English', '한국어')
                    if ko:
                        keys('Down')
                    keys('Enter')
                    wait(idle, absent=('English',))
                    folder = cfg.parent / 'project' / ('common' * 14)
                    folder.mkdir()
                    for name in ('fileA.rs', 'fileB.rs'):
                        (folder / name).touch()
                    keys('@file')
                    wait('fileA.rs', 'fileB.rs')
                    keys('C-u')
                    keys('C-f', 'nomatch')
                    wait('검색 결과 없음' if ko else 'No matches')
                    keys('Escape')
                    wait(idle)
                    keys('/login', 'Enter')
                    wait('ChatGPT로 계속' if ko else 'Continue with ChatGPT')
                    keys('Escape')
                    wait(idle)
                    server.resume.set()
                    keys('question', 'Enter')
                    wait('print(1)', idle)
                    keys('/copy code', 'Enter')
                    wait('#1', 'py', '#2', 'rs', 'print(1)')
                    keys('Escape')
                    wait(idle)
                    keys('/rewind', 'Enter')
                    wait('❯ question')
                    keys('Enter')
                    wait('대화 복원' if ko else 'Restore conversation')
                    keys('Escape')
                    wait(idle)
                    keys('/new', 'Enter')
                    wait('New session')
                    keys('/resume', 'Enter')
                    wait('Ctrl+T', 'question')
                    keys('C-d')
                    wait('y', 'project', 'question')
                    keys('Escape')
                    self.assertEqual(len(server.images), 1)

    def test_prevent_sleep_picker(self):
        with terminal('frabhand', RUST) as (_, keys, wait, server, cfg, _):
            keys('/prevent-sleep', 'Enter')
            wait('❯ off', 'Only during tasks', 'While frabhand is open')
            keys('Down', 'Enter')
            wait('Prevent sleep: working')
            self.assertEqual(json.loads((cfg / 'config.json').read_text())['prevent_sleep'], 'working')
            keys('/prevent-sleep status', 'Enter')
            wait('working · inactive')
            keys('/prevent-sleep', 'Enter')
            wait('❯ working')
            keys('Escape')
            wait('Ask anything')
            keys('/prevent-sleep off', 'Enter')
            wait('Prevent sleep: off')
            self.assertEqual(json.loads((cfg / 'config.json').read_text())['prevent_sleep'], 'off')
            self.assertFalse(server.images)

    def test_modified_enter(self):
        with terminal('frabhand', RUST) as (mux, keys, wait, server, _, _):
            keys('first line')
            # CSI-u Shift+Enter as sent by a terminal with disambiguation enabled.
            mux('send-keys', '-t', 'probe', '-H', '1b', '5b', '31', '33', '3b', '32', '75')
            keys('second line', 'C-j', 'third line')
            lines = wait('first line', 'second line', 'third line').splitlines()
            row = next(i for i, line in enumerate(lines) if 'first line' in line)
            self.assertIn('second line', lines[row + 1])
            self.assertIn('third line', lines[row + 2])
            self.assertFalse(server.images)

    def test_trash_picker(self):
        with terminal('frabhand', RUST) as (_, keys, wait, server, cfg, _):
            initial, = (cfg / 'sessions').iterdir()
            keys('/new', 'Enter')
            wait('New session', 'Ask anything')
            keys('/resume', 'Enter')
            wait('Ctrl+T trash')
            keys('C-t')
            wait('1/1 · Trash', '(empty session)')
            keys('C-d')
            wait('Delete permanently? Press y')
            keys('Escape')
            wait('1/1 · Trash')
            keys('Enter')
            wait('Session restored', 'Trash is empty')
            self.assertTrue(initial.exists())
            keys('C-t')
            wait('Ctrl+T trash')
            keys('Escape')
            wait('Ask anything')
            keys('/new', 'Enter', '/trash', 'Enter')
            wait('1/1 · Trash')
            keys('C-d', 'C-y', 'Enter')
            wait('1/1 · Trash')
            keys('C-d', 'y')
            wait('Session permanently deleted', 'Trash is empty')
            self.assertFalse(list((cfg / 'trash').iterdir()))
            self.assertTrue(initial.exists())
            self.assertFalse(server.images)

    def test_empty_terminal_sessions(self):
        with terminal('frabhand', RUST) as (mux, keys, wait, server, cfg, _):
            mux('set-option', '-t', 'probe', 'remain-on-exit', 'on')
            initial, = (cfg / 'sessions').iterdir()
            keys('/new', 'Enter')
            wait('New session', 'Ask anything')
            self.assertTrue((cfg / 'trash' / initial.name / 'session.json').exists())
            keys('/status', 'Enter')
            wait('This session')
            keys('C-d')
            deadline = time.monotonic() + 5
            while mux('display-message', '-p', '-t', 'probe', '#{pane_dead}').strip() != '1':
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.05)
            self.assertNotIn('Session saved', mux('capture-pane', '-p', '-t', 'probe'))
            self.assertFalse(list((cfg / 'sessions').iterdir()))
            self.assertEqual(len(list((cfg / 'trash').iterdir())), 2)
            self.assertFalse(server.images)

    def test_late_titles_follow_the_original_session(self):
        for app in ('freehand', 'frabhand'):
            session = terminal(app, RUST, sample=['reply'], titles='auto')
            with self.subTest(app=app), session as probe:
                _, keys, wait, server, cfg, _ = probe
                server.resume.set()
                keys('first topic', 'Enter')
                wait('Worked for')
                self.until(lambda: server.titles, 'first title did not start')
                first, = (cfg / 'sessions').glob('*/session.json')
                keys('/new', 'Enter')
                wait('Ask anything', absent=('first topic',))
                second, = set((cfg / 'sessions').glob('*/session.json')) - {first}
                server.title_ready.set()
                self.until(lambda: json.loads(first.read_text()).get('title') == '자동 생성 제목',
                           'title lost on session switch')
                self.assertNotEqual(json.loads(second.read_text()).get('title'), '자동 생성 제목')

    def test_frabhand_title_retries_after_resume_only_on_successful_work(self):
        with terminal('frabhand', RUST, sample=['first reply'], titles='auto') as probe:
            mux, keys, wait, server, cfg, command = probe
            server.title_text = '   '
            server.title_ready.set()
            server.resume.set()
            keys('original request', 'Enter')
            wait('first reply', 'Worked for')
            meta, = (cfg / 'sessions').glob('*/session.json')
            self.until(lambda: (meta.parent / 'auxiliary-usage.jsonl').exists(), 'no title attempt')
            server.sample = ['another reply']
            keys('another turn', 'Enter')
            wait('another reply', 'Ask anything')
            self.assertEqual(len(server.titles), 1)
            self.assertNotIn('title_source', json.loads(meta.read_text()))
            mux('set-option', '-t', 'probe', 'remain-on-exit', 'on')
            keys('C-d')
            self.until(lambda: mux('display-message', '-p', '-t', 'probe', '#{pane_dead}').strip() == '1',
                       'terminal did not exit')
            server.title_text = '재개한 대화'
            mux('respawn-pane', '-t', 'probe', *command, '-c')
            wait('another reply', 'Ask anything')
            keys('/status', 'Enter')
            wait('This session')
            self.assertEqual(len(server.titles), 1)
            server.sample = ['resumed reply']
            keys('work after resume', 'Enter')
            wait('resumed reply')
            self.until(lambda: json.loads(meta.read_text()).get('title_source') == 'generated',
                       'title not retried on resumed session')
            self.assertEqual(json.loads(meta.read_text())['title'], '재개한 대화')
            self.assertEqual(len(server.titles), 2)
            self.assertEqual(server.titles[1]['input'], server.titles[0]['input'])
            self.assertNotIn('work after resume', str(server.titles[1]['input']))

    def test_frabhand_picker_resume_triggers_missing_title_without_replacing_manual_title(self):
        with terminal('frabhand', RUST, sample=['untitled response']) as probe:
            _, keys, wait, server, cfg, _ = probe
            server.resume.set()
            server.title_ready.set()
            keys('old question', 'Enter')
            wait('untitled response', 'Worked for')
            meta, = (cfg / 'sessions').glob('*/session.json')
            keys('/new', 'Enter')
            wait('Ask anything', absent=('old question',))
            path = cfg / 'config.json'
            settings = json.loads(path.read_text())
            settings['session_titles'] = 'auto'
            path.write_text(json.dumps(settings))
            keys('/resume ' + meta.parent.name, 'Enter')
            wait('untitled response', 'Ask anything')
            self.assertFalse(server.titles)
            server.sample = ['continued response']
            keys('continue it', 'Enter')
            wait('continued response')
            self.until(lambda: json.loads(meta.read_text()).get('title_source') == 'generated',
                       'title missing after interactive resume')
            keys('/rename manual', 'Enter')
            wait('Renamed to manual')
            keys('/new', 'Enter')
            wait('Ask anything', absent=('continued response',))
            keys('/resume ' + meta.parent.name, 'Enter')
            wait('continued response')
            server.sample = ['manual response']
            keys('continue again', 'Enter')
            wait('manual response', 'Ask anything')
            self.assertEqual(json.loads(meta.read_text())['title'], 'manual')
            self.assertEqual(len(server.titles), 1)

    def test_frabhand_concurrent_titles(self):
        with terminal('frabhand', RUST, sample=['reply'], titles='auto') as probe:
            _, keys, wait, server, cfg, _ = probe
            server.resume.set()
            keys('first topic', 'Enter')
            wait('Worked for')
            self.until(lambda: server.titles, 'first title did not start')
            first, = (cfg / 'sessions').glob('*/session.json')
            keys('/new', 'Enter')
            wait('Ask anything', absent=('first topic',))
            keys('second topic', 'Enter')
            wait('Worked for', 'second topic')
            self.until(lambda: len(server.titles) == 2, 'second title did not start')
            second, = set((cfg / 'sessions').glob('*/session.json')) - {first}
            server.title_ready.set()
            for meta, title in [(first, '자동 생성 제목'), (second, '두 번째 제목')]:
                self.until(lambda: json.loads(meta.read_text()).get('title') == title,
                           f'wrong or missing title: {title}')

    def test_frabhand_title(self):
        for rename in (False, True):
            session = terminal('frabhand', RUST, sample=['first reply'], titles='auto')
            with self.subTest(rename=rename), session as probe:
                _, keys, wait, server, cfg, _ = probe
                server.resume.set()
                keys('question one', 'Enter')
                wait('first reply', 'Worked for')
                meta, = (cfg / 'sessions').glob('*/session.json')
                deadline = time.monotonic() + 5
                while not server.titles:
                    self.assertLess(time.monotonic(), deadline, 'title request missing')
                    time.sleep(.025)
                payload, = server.titles
                self.assertEqual(payload['tools'], [])
                self.assertEqual(payload['input'][0]['content'][0]['text'],
                                 'The person wrote:\nquestion one\n\nThe reply began:\nfirst reply')
                if rename:
                    keys('/rename manual', 'Enter')
                    wait('Renamed to manual')
                server.title_ready.set()
                expected = 'manual' if rename else '자동 생성 제목'
                while True:
                    data = json.loads(meta.read_text())
                    if data['title'] == expected and (meta.parent / 'auxiliary-usage.jsonl').exists():
                        break
                    self.assertLess(time.monotonic(), deadline, 'title not saved')
                    time.sleep(.025)
                self.assertEqual(data.get('title_source'), None if rename else 'generated')
                keys('question two', 'Enter')
                wait('question two', 'Ask anything')
                self.assertEqual(json.loads(meta.read_text())['title'], expected)
                self.assertEqual(len(server.images), 3)
                self.assertNotIn('자동 생성 제목', (meta.parent / 'transcript.json').read_text())

    def test_pasted_tabs_and_control_sequences(self):
        source = 'if ready:\n\tstart()\n\tif nested:\n\t\tfinish()'
        sample = ['\x1b[3', '1mRED\x1b[0m done\n\n', f'```python\n{source}\n```']
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST, sample=sample) as probe:
                mux, keys, wait, server, cfg, _ = probe
                copied = cfg.parent / 'copied'
                clipboard = cfg.parent / 'wl-copy'
                clipboard.write_text('#!/bin/sh\ncat > "$HOME/copied"\n')
                clipboard.chmod(0o700)
                server.interval = .08
                server.resume.set()
                draft = 'PLAN\n\tpartA\n\t\tpartB'
                mux('set-buffer', draft)
                mux('paste-buffer', '-p', '-t', 'probe')
                wait('^IpartA', '^I^IpartB')
                keys('Enter')
                wait('RED done', ' │      start()', ' │          finish()', 'Worked for', absent=('[31mRED',))
                user = next(i['content'] for i in server.questions[-1]['input'] if i.get('role') == 'user')
                body = user if isinstance(user, str) else ''.join(block.get('text', '') for block in user)
                self.assertIn(draft, body)
                lines = mux('capture-pane', '-p', '-t', 'probe').splitlines()
                first = next(i for i, line in enumerate(lines, 1) if 'if ready:' in line)
                last = next(i for i, line in enumerate(lines, 1) if 'finish()' in line)
                for event in (f'0;5;{first}M', f'32;72;{last}M', f'0;72;{last}m'):
                    keys('-l', '\033[<' + event)
                    time.sleep(.08)
                self.until(lambda: copied.exists() and copied.read_text() == source.expandtabs(4), 'drag indent')
                keys('/copy code', 'Enter')
                self.until(lambda: copied.read_text().rstrip() == source, 'code lost original tabs')

    def test_frabhand_joined_emoji_keeps_every_word_after_resize(self):
        family = '👨‍👩‍👧‍👦'
        sample = f'Flag 🇰🇷 ZWJ {family} 🧑🏾‍💻 ♥️ ✅ OK and something longer to wrap at different widths. 끝'
        with terminal('frabhand', RUST, sample=[sample]) as (mux, keys, wait, server, _, _):
            server.resume.set()
            keys('sample', 'Enter')
            wait('Worked for')
            for width in (36, 48, 64, 80, 120):
                mux('resize-window', '-t', 'probe', '-x', str(width), '-y', '36')
                pane = wait('─' * width, family, '끝', 'Worked for')
                # tmux can leave padding after an emoji variation selector. Check content,
                # not the byte offset of the wrap or the terminal's choice of padding.
                reply = ''.join(line[4:] for line in pane.splitlines() if line.startswith((' ╭─ ', ' │  ')))
                self.assertIn(''.join(sample.split()), ''.join(reply.split()), width)

    def test_frabhand_wheel_burst(self):
        lines = ''.join(f'row {i:04} 한글\n' for i in range(1000))
        sample = [f'```text\n{lines}```\n\nscroll ready']
        with terminal('frabhand', RUST, sample=sample) as (_, keys, wait, server, _, _):
            server.resume.set()
            keys('scroll', 'Enter')
            wait('scroll ready', 'Worked for')
            up, down, hover = (f'\033[<{code};10;10M' for code in (64, 65, 35))
            keys('-l', (hover + up) * 40 + 'x')
            wait('120 newer lines', '› x', absent=('scroll ready',))
            keys('-l', down * 10 + 'y')
            wait('90 newer lines', '› xy')
            # Clamp at the bottom before reversing direction, not after summing both deltas.
            keys('-l', down * 40 + up + 'z')
            wait('3 newer lines', '› xyz')
            keys('-l', down)
            wait('scroll ready', '› xyz', absent=('newer lines',))
            self.assertEqual(len(server.images), 1)

    def test_frabhand_editor(self):
        with terminal('frabhand', RUST) as (_, keys, wait, server, _, _):
            keys('red blue', 'C-w')
            wait('› red', absent=('blue',))
            keys('C-z')
            wait('› red blue')
            keys('C-y')
            wait('› red', absent=('blue',))
            keys('C-c', '/vim on', 'Enter')
            wait('Vim keys on', 'Ask anything')
            keys('abc', 'Escape')
            wait('› abc')
            keys('0', 'x')
            wait('› bc')
            keys('u')
            wait('› abc')
            keys('C-r', 'A', '!')
            wait('› bc!')
            self.assertFalse(server.images)

    def test_conversation(self):
        for app in ('freehand', 'frabhand'):
            with self.subTest(app=app), terminal(app, RUST) as probe:
                self.exercise(app, *probe)

    def exercise(self, app, mux, keys, wait, server, cfg, command):
        def wait_code():
            code = 'const retries: number = 42; // checked'
            wait(code)
            deadline = time.monotonic() + 4
            while time.monotonic() < deadline:
                pane = mux('capture-pane', '-e', '-p', '-t', 'probe')
                for row in pane.splitlines():
                    if 'retries' not in row or 'checked' not in row:
                        continue
                    # Rich may use 256-colour indices while frabhand emits RGB. Compare roles.
                    colors = {word: color for color, word in re.findall(
                        r'\x1b\[(38;[0-9;]+)m(const|number|42|// checked)', row)}
                    if len(colors) == 4:
                        self.assertEqual(colors['const'], colors['number'])
                        self.assertEqual(len(set(colors.values())), 3)
                        return
                time.sleep(.05)
            self.fail(f'{app}: syntax colours missing')

        keys('?')
        wait('search history')
        keys('Escape')
        wait('Ask anything', absent=('search history',))
        keys('/status', 'Enter')
        wait('This session', 'Credentials', 'Context', absent=('"reasoning_effort"',))
        keys('/usage', 'Enter')
        wait('This session: 0 model calls')
        mux('set-buffer', 'Z' * 1700)
        mux('paste-buffer', '-p', '-t', 'probe')
        wait('[Pasted text #', absent=('Z' * 40,))
        keys('C-c')
        wait('Ask anything', absent=('[Pasted text #',))
        keys('draft', 'C-v')
        wait('[Image #1]')
        keys('C-c')
        wait('Ask anything', absent=('[Image #1]', 'draft'))
        keys('unrelated', 'Enter')
        wait('burst complete', 'abcdabcd', 'Worked for', absent=('**burst complete**',))
        self.assertEqual(server.images, [0])
        keys('long', 'Enter')
        wait('long answer complete', 'Worked for')
        keys('tool', 'Enter')
        if app == 'frabhand':
            wait('Retrying', absent=('Ran 1 shell command', 'tool-marker'))
        else:
            wait('Ran 1 shell command', 'Retrying')
        wait('recovered after retry')
        wait_code()
        keys('stop', 'Enter')
        wait('partial answer')
        keys('Escape')
        if app == 'frabhand':
            wait('Press Esc again to stop', 'partial answer', absent=('Interrupted',))
            keys('Escape')
        wait('Interrupted', 'partial answer')
        self.assertEqual(len(server.images), 6)
        transcript, = (cfg / 'sessions').rglob('transcript.json')
        for text in ('burst complete', 'long answer complete', 'tool-marker', 'partial answer'):
            self.assertIn(text, transcript.read_text())
        mux('set-option', '-t', 'probe', 'remain-on-exit', 'on')
        keys('C-d')
        deadline = time.monotonic() + 5
        while mux('display-message', '-p', '-t', 'probe', '#{pane_dead}').strip() != '1':
            self.assertLess(time.monotonic(), deadline, 'terminal did not exit')
            time.sleep(.05)
        mux('respawn-pane', '-t', 'probe', *command, '--continue')
        wait('recovered after retry', 'partial answer', 'Interrupted')
        wait_code()
        if app == 'frabhand':
            keys('/status', 'Enter')
            wait('Context', '1,000 tokens')
            keys('/rewind', 'Enter')
            wait('Rewind to before which message?', '❯ stop')
            keys('tool')
            wait('❯ tool', absent=('❯ stop',))
            keys('Enter')
            wait('Rewind conversation to before', '❯ Never mind')
            keys('Enter')
            wait('Rewind cancelled.', 'partial answer')
            self.assertEqual(len(server.images), 6)


if __name__ == '__main__':
    if len(sys.argv) > 1:
        RUST = Path(sys.argv[1]).absolute()
    unittest.main(argv=[sys.argv[0]], verbosity=2)
