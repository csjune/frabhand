"""Linux-only local measurements; never run on a real transcript or compare against a hard CI time limit."""
import argparse
import json
import os
from pathlib import Path
import statistics
import time

from compare import terminal


def process(mux):
    pid = mux('display-message', '-p', '-t', 'probe', '#{pane_pid}').strip()
    return Path('/proc') / pid


def cpu_ms(proc):
    fields = (proc / 'stat').read_text().rsplit(')', 1)[1].split()
    return 1000 * (int(fields[11]) + int(fields[12])) / os.sysconf('SC_CLK_TCK')


def measure(binary):
    # A long paragraph already in the viewport while a short line is still streaming.
    first = '**Heading**\n\n' + 'hello 한글 world ' * 2000 + '\n\n'
    pieces = [first] + ['abc ' for _ in range(90)] + ['\n\nstream complete']
    with terminal('frabhand', binary, sample=pieces) as (mux, keys, wait, server, cfg, command):
        server.interval = 0.031
        proc = process(mux)
        pipe = cfg.parent / 'output'
        mux('pipe-pane', '-t', 'probe', 'cat > "$HOME/output"')
        start = cpu_ms(proc)
        keys('measure', 'Enter')
        server.resume.set()
        wait('stream complete', 'Worked for')
        cpu = cpu_ms(proc) - start
        time.sleep(.1)
        size = pipe.stat().st_size
        for cols in [48, 120, 80, 96] * 2:
            mux('resize-window', '-t', 'probe', '-x', str(cols), '-y', '36')
            wait('stream complete', '─' * cols, absent=('─' * (cols + 1),))
        resize = cpu_ms(proc) - start - cpu
        mux('set-option', '-t', 'probe', 'remain-on-exit', 'on')
        keys('C-d')
        deadline = time.monotonic() + 5
        while mux('display-message', '-p', '-t', 'probe', '#{pane_dead}').strip() != '1':
            if time.monotonic() > deadline:
                raise TimeoutError('terminal did not exit')
            time.sleep(.03)
        session, = (cfg / 'sessions').iterdir()
        meta = session / 'session.json'
        info = json.loads(meta.read_text())
        info.pop('transcript_hash', None)
        meta.write_text(json.dumps(info))
        items = []
        for i in range(4000):
            items.extend([dict(role='user', content=f'question {i}'),
                          dict(role='assistant', content='example ' * 500 + f'\n\nanswer {i}')])
        (session / 'transcript.json').write_text(json.dumps(dict(items=items)))
        start = time.monotonic()
        mux('respawn-pane', '-t', 'probe', *command, '--continue')
        wait('answer 3999', 'Resumed')
        latency = round((time.monotonic() - start) * 1000)
        proc = process(mux)
        rss = {row.split(':')[0]: int(row.split()[1]) for row in (proc / 'status').read_text().splitlines()
               if row.startswith(('VmRSS:', 'VmHWM:'))}
        return dict(stream_cpu_ms=cpu, stream_bytes=size, resize_cpu_ms=resize,
                    resume_ms=latency, resume_rss_kib=rss['VmRSS'],
                    resume_peak_kib=rss['VmHWM'], binary_bytes=binary.stat().st_size)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binaries', type=Path, nargs='+')
    parser.add_argument('--runs', type=int, default=3)
    args = parser.parse_args()
    results = {path.resolve(): [] for path in args.binaries}
    for index in range(args.runs):
        for path in (reversed(results) if index % 2 else results):
            sample = measure(path)
            results[path].append(sample)
            print(path.name, sample, flush=True)
    for path, rows in results.items():
        print(path.name, 'median', {k: statistics.median(row[k] for row in rows) for k in rows[0]})
