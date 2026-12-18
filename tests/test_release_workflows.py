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

    @unittest.skipIf(os.name == "nt", "POSIX installer")
    def test_intel_mac_is_rejected_before_downloading(self):
        with tempfile.TemporaryDirectory() as tmp:
            uname = Path(tmp) / "uname"
            uname.write_text('#!/bin/sh\ncase "$1" in -s) echo Darwin;; -m) echo x86_64;; esac\n')
            uname.chmod(0o755)
            result = subprocess.run(["/bin/sh", ROOT / "scripts/install-frabhand.sh"],
                                    env={"HOME": tmp, "PATH": tmp}, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Apple Silicon", result.stderr)

    @unittest.skipIf(os.name == "nt", "Bash release step")
    def test_manual_ci_lookup_falls_back_without_a_matching_success(self):
        import textwrap

        version = job((WORKFLOWS / "rust-release.yml").read_text(), "version")
        lookup = version.split("id: ci", 1)[1]
        self.assertIn("github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'", lookup)
        self.assertIn("event=push&branch=main&head_sha=$GITHUB_SHA", lookup)
        self.assertIn('select(.conclusion == "success")', lookup)
        script = textwrap.dedent(lookup.split("run: |\n", 1)[1])
        for result in ("same", "other", "", "failure"):
            with self.subTest(result=result), tempfile.TemporaryDirectory() as folder:
                output = Path(folder) / "output"
                output.touch()
                mock = 'gh() { [[ "$RESULT" != failure ]] || return 1; echo "$RESULT"; }\n'
                subprocess.run(["bash", "-eo", "pipefail", "-c", mock + script], check=True, capture_output=True,
                               env=dict(RESULT=result, GITHUB_REPOSITORY="owner/repo", GITHUB_SHA="same",
                                        GITHUB_OUTPUT=str(output)))
                self.assertEqual(output.read_text().strip(), "tested_sha=same" if result == "same" else "")

    def test_frabhand_publish_requires_tag_checks_and_the_complete_bundle(self):
        source = (WORKFLOWS / 'rust-release.yml').read_text()
        assert "tags: ['frabhand-v*']" in source
        assert '"$GITHUB_REF_NAME" != "frabhand-v$version"' in job(source, 'version')
        assert 'uses: ./.github/workflows/rust-ci.yml' in job(source, 'checks')
        checks = job(source, 'checks')
        assert "github.event_name != 'workflow_dispatch' || needs.version.outputs.tested_sha != github.sha" in checks
        bundle = job(source, 'bundle')
        assert 'needs: [version, checks, package]' in bundle
        assert "needs.version.result == 'success' && needs.package.result == 'success'" in bundle
        assert "needs.checks.result == 'success'" in bundle
        assert "needs.checks.result == 'skipped' && github.event_name == 'workflow_dispatch'" in bundle
        assert 'needs.version.outputs.tested_sha == github.sha' in bundle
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
        self.assertCountEqual(platforms, ['linux-x86_64', 'linux-aarch64', 'macos-aarch64', 'windows-x86_64'])
        assert sorted(platforms) == sorted(release['PLATFORMS'])
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        dist = Path(folder.name)
        replace = patch.dict(release["archive"].__globals__, DIST=dist)
        replace.start()
        self.addCleanup(replace.stop)
        expected = []
        for platform in platforms:
            with self.assertRaisesRegex(SystemExit, '4 nonempty'):
                release['checksums']()
            name = release['archive'](platform).name
            data = platform.encode()
            (dist / name).write_bytes(data)
            expected.append(f'{hashlib.sha256(data).hexdigest()}  {name}')
        release['checksums']()
        assert sorted((dist / 'SHA256SUMS').read_text().splitlines()) == sorted(expected)
