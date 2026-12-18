"""Package native frabhand executables and require a complete release before generating checksums."""
import argparse
import hashlib
from pathlib import Path
import subprocess
import tarfile
import tempfile
import zipfile


PLATFORMS = ('linux-x86_64', 'linux-aarch64', 'macos-x86_64', 'macos-aarch64', 'windows-x86_64')
DIST = Path('dist')


def archive(platform):
    ext = 'zip' if platform.startswith('windows-') else 'tar.gz'
    return DIST / f'frabhand-{platform}.{ext}'


def package(platform, target, version):
    output = archive(platform)
    windows = output.suffix == '.zip'
    binary = 'frabhand.exe' if windows else 'frabhand'
    files = [Path('target') / target / 'release' / binary, Path('LICENSE'), Path('THIRD_PARTY_NOTICES.md')]
    DIST.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        if windows:
            with zipfile.ZipFile(output, 'w', zipfile.ZIP_DEFLATED) as writer:
                for path in files:
                    writer.write(path, path.name)
            with zipfile.ZipFile(output) as reader:
                reader.extract(binary, tmp)
        else:
            with tarfile.open(output, 'w:gz') as writer:
                for path in files:
                    writer.add(path, path.name, recursive=False)
            with tarfile.open(output) as reader:
                reader.extract(binary, tmp, filter='data')
        actual = subprocess.check_output([str(Path(tmp) / binary), '--version'], text=True, timeout=30).strip()
        if actual != f'frabhand {version} [CUSTOM]':
            raise SystemExit(f'Unexpected executable version: {actual}')


def checksums():
    expected = {archive(platform) for platform in PLATFORMS}
    if set(DIST.iterdir()) != expected or any(not path.is_file() or not path.stat().st_size for path in expected):
        raise SystemExit('Expected exactly five nonempty frabhand release archives')
    lines = [f'{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n' for path in sorted(expected)]
    (DIST / 'SHA256SUMS').write_text(''.join(lines), encoding='ascii')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    build = commands.add_parser('package')
    build.add_argument('platform', choices=PLATFORMS)
    build.add_argument('target')
    build.add_argument('version')
    commands.add_parser('checksums')
    args = parser.parse_args()
    if args.command == 'package':
        package(args.platform, args.target, args.version)
    else:
        checksums()
