"""Publishing must validate the release ref, not rely on an unrelated green main build."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"


def job(source, name):
    match = re.search(rf"(?ms)^  {re.escape(name)}:\n(.*?)(?=^  [\w-]+:\n|\Z)", source)
    assert match, f"Missing workflow job: {name}"
    return match.group(1)


class Release(unittest.TestCase):
    @unittest.skipIf(os.name == "nt", "POSIX helper")
    def test_upstream_comparison_keeps_the_pinned_checkout(self):
        submodule = ROOT / "FreeHand"
        pin = subprocess.check_output(["git", "rev-parse", "HEAD:FreeHand"], cwd=ROOT, text=True).strip()
        head = ["git", "-C", submodule, "rev-parse", "HEAD"]
        original = subprocess.check_output(head)
        with tempfile.TemporaryDirectory() as folder:
            report = subprocess.check_output(
                ["sh", ROOT / "scripts/upstream-status.sh", "--ref", pin], cwd=folder, text=True
            )
        self.assertIn("No upstream changes.", report)
        self.assertIn(pin, report)
        self.assertEqual(subprocess.check_output(head), original)

    def test_checkout(self):
        for workflow, name in (("rust-ci.yml", "native"), ("rust-release.yml", "package")):
            source = (WORKFLOWS / workflow).read_text()
            checkout = job(source, name).split("- uses: actions/checkout@", 1)[1].split("\n      - ", 1)[0]
            self.assertIn("submodules: true", checkout)
            self.assertNotIn("working-directory: rust", source)
        self.assertIn("branches: [main]", (WORKFLOWS / "rust-ci.yml").read_text())

    def test_native_dependency_caches_are_scoped_to_platform_and_written_only_on_main(self):
        for workflow, name, key in (("rust-ci.yml", "native", "ci-${{ matrix.os }}"),
                                    ("rust-release.yml", "package", "release-${{ matrix.target }}")):
            source = job((WORKFLOWS / workflow).read_text(), name)
            self.assertRegex(source, r"uses: Swatinem/rust-cache@[a-f0-9]{40}\b")
            self.assertIn("key: " + key, source)
            self.assertIn("cache-bin: false", source)
            self.assertIn("save-if: ${{ github.ref == 'refs/heads/main' }}", source)

    def test_documented_installers_exist(self):
        guide = (ROOT / "docs/rust.md").read_text()
        for extension in ("sh", "ps1"):
            installer = f"scripts/install-frabhand.{extension}"
            with self.subTest(installer=installer):
                self.assertIn(f"(../{installer})", guide)
                self.assertTrue((ROOT / installer).is_file())

    def test_frabhand_publish_requires_tag_checks_and_the_complete_bundle(self):
        source = (WORKFLOWS / 'rust-release.yml').read_text()
        assert "tags: ['frabhand-v*']" in source
        assert '"$GITHUB_REF_NAME" != "frabhand-v$version"' in job(source, 'version')
        assert 'uses: ./.github/workflows/rust-ci.yml' in job(source, 'checks')
        assert 'needs: [checks, package]' in job(source, 'bundle')
        publish = job(source, 'publish')
        assert 'needs: bundle' in publish
        assert "github.event_name == 'push' && github.ref_type == 'tag'" in publish
        assert 'contents: write' in publish and source.count('contents: write') == 1
        assert 'actions/checkout' not in publish and '--verify-tag' in publish
        assert publish.index('sha256sum --check') < publish.index('gh release create')


    def test_frabhand_packages_require_every_platform_and_hash_exact_bytes(self):
        import hashlib
        import runpy

        release = runpy.run_path(str(ROOT / '.github/scripts/frabhand_release.py'))
        workflow = (WORKFLOWS / 'rust-release.yml').read_text()
        platforms = re.findall(r'(?m)^ +platform: (\S+)$', job(workflow, 'package'))
        assert sorted(platforms) == sorted(release['PLATFORMS'])
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        dist = Path(folder.name)
        replace = patch.dict(release["archive"].__globals__, DIST=dist)
        replace.start()
        self.addCleanup(replace.stop)
        expected = []
        for platform in platforms:
            with self.assertRaisesRegex(SystemExit, 'five nonempty'):
                release['checksums']()
            name = release['archive'](platform).name
            data = platform.encode()
            (dist / name).write_bytes(data)
            expected.append(f'{hashlib.sha256(data).hexdigest()}  {name}')
        release['checksums']()
        assert sorted((dist / 'SHA256SUMS').read_text().splitlines()) == sorted(expected)
