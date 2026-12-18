"""The optional Herdr patch must run on the standalone adapter, not the developer's local config."""
import json
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PATCH = Path(__file__).resolve().parents[1] / 'scripts/herdr-agent-titles.patch'

ADAPTER = '''import json
from pathlib import Path
HAND = {'crabhand': 'CrabHand', 'freehand': 'Freehand'}
clean = str.strip
valid = lambda sid: sid.isalnum()

def freehand_dir(sid):
    return Path(__file__).parent / 'sessions' / sid

def metadata(folder):
    try:
        return json.loads((folder / 'session.json').read_text())
    except (ValueError, OSError):
        return {}


def hand_title(app, folder, data):
    # A plain CrabHand title may be the first line of private input, not a name.
    named = app == 'freehand' or data.get('title_set_by_user') is True
    if app == 'crabhand' and not named:
        named = data.get('title_source') in ('generated', 'imported')
        if not named and data.get('title') and folder.name.startswith('freehand-'):
            # Legacy imports have no source marker. Verify the name against the
            # original metadata, never the first message or terminal contents.
            source = folder.name[len('freehand-'):]
            named = valid(source) and metadata(freehand_dir(source)).get('title') == data['title']
    text = clean(data.get('title')) if named else ''
    return HAND[app] + ' · ' + (text or '새 세션 ' + folder.name[-6:])
'''


@unittest.skipUnless(sys.platform.startswith('linux') and shutil.which('patch'), 'requires the Linux Herdr adapter')
class HerdrTitles(unittest.TestCase):
    def test_metadata_only_live_then_trash(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            bridge = home / 'herdr-agent'
            bridge.write_text(ADAPTER, encoding='utf-8')
            subprocess.run(['patch', '-s', '-F', '0', str(bridge)], input=PATCH.read_bytes(), cwd=home, check=True)
            title = runpy.run_path(str(bridge))['hand_title']
            folder = home / 'freehand-123456'
            data = dict(id=folder.name, cwd=tmp, title='old name')
            original = dict(data, id='123456')
            fallback = 'CrabHand · 새 세션 123456'
            public = 'CrabHand · old name'
            self.assertEqual(title('crabhand', folder, data), fallback)
            for marker in (dict(title_set_by_user=True), dict(title_source='generated'), dict(title_source='imported')):
                self.assertEqual(title('crabhand', folder, dict(data, **marker)), public)
            live, trash = [home / kind / '123456' for kind in ('sessions', 'trash')]
            live.mkdir(parents=True)
            (live / 'session.json').write_text(json.dumps(original))
            self.assertEqual(title('crabhand', folder, data), public)
            trash.parent.mkdir()
            live.rename(trash)
            self.assertEqual(title('crabhand', folder, data), public)
            for change in (dict(title='first prompt'), dict(id='wrong'), dict(cwd='/different')):
                self.assertEqual(title('crabhand', folder, dict(data, **change)), fallback)
            live.mkdir()
            (live / 'session.json').write_text('{')
            self.assertEqual(title('crabhand', folder, data), fallback)
            (live / 'session.json').unlink()
            (live / 'session.json').symlink_to(trash / 'session.json')
            self.assertEqual(title('crabhand', folder, data), fallback)
            (live / 'session.json').unlink()
            live.rmdir()
            live.symlink_to(trash, target_is_directory=True)
            self.assertEqual(title('crabhand', folder, data), fallback)
