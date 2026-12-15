"""Release PTY benchmark. JSONL on stdout; no provider credentials inherited."""
import hashlib
import json
import math
import os
import signal
import statistics
import sys
import threading
import time
from pathlib import Path

import psutil

from fixture import BIN, Terminal, clock, lab, until

SMOKE = '--smoke' in sys.argv


def emit(**fields):
    print(json.dumps(fields), flush=True)


def ms(start, end):
    return (end - start) / 1e6


def cpu(p):
    c = p.cpu_times()
    return c.user + c.system


def sample(ps):
    return [dict(cpu=cpu(p), rss=p.memory_info().rss) for p in ps]


def launch(l, case, run):
    t = Terminal(l)
    editable = t.wait('> ')
    key = clock()
    t.key('z')
    echo = t.wait('> z')
    ready = t.wait('Ready')
    tail = t.wait('from first') if case == 'long' else ready
    values = dict(editable=ms(t.start, editable), echo=ms(key, echo), ready=ms(t.start, ready), tail=ms(t.start, tail))
    daemon = psutil.Process(l.call('hello'))
    emit(case=case, run=run, exec_ns=t.start, **values, processes=sample([daemon, psutil.Process(t.process.pid)]))
    t.close()
    l.clients.clear()
    if case == 'stopped':
        l.stop()
    return values


def startup():
    for case in ('stopped', 'warm', 'long'):
        samples = []
        for run in range(1 if SMOKE else 3):
            with lab() as l:
                if case != 'stopped':
                    t = Terminal(l)
                    t.wait('Ready')
                    if case == 'long':
                        assert l.call('submit', text='long') == 'accepted'
                        until(lambda: l.last() == 'complete')
                        # Drain the setup PTY before asking its writer to quit.
                        t.wait('from first')
                    t.close()
                for _ in range(2 if SMOKE else 50):
                    samples.append(launch(l, case, run))
        summary = {}
        for metric in samples[0]:
            v = sorted(s[metric] for s in samples)
            summary[metric] = [statistics.median(v), v[math.ceil(.95 * len(v))-1], v[-1]]
        emit(summary=case, ms=summary)


def usage():
    with lab() as l:
        t = Terminal(l)
        t.wait('Ready')
        pid = l.call('hello')
        ps = [psutil.Process(pid), psutil.Process(t.process.pid)]
        begin = clock()
        before = sample(ps)
        time.sleep(1 if SMOKE else 60)
        idle = sample(ps)
        emit(idle_s=(clock()-begin)/1e9, before=before, after=idle)
        samples = []
        seen = {}
        done = threading.Event()

        def observe():
            while not done.is_set():
                rows = l.query('SELECT kind,max(seq) FROM events GROUP BY kind')
                for kind, _ in rows:
                    seen.setdefault(kind, clock())
                sizes = [p.stat().st_size for p in l.home.glob('events.db*') if not p.name.endswith('-shm')]
                samples.append((clock(), sample(ps), sum(sizes)))
                done.wait(.004)

        worker = threading.Thread(target=observe)
        worker.start()
        try:
            t.key('bench')
            t.wait('> bench')
            submit = clock()
            t.key('\r')
            visible = t.wait('Fragment')
            t.wait('from first')
            end = clock()
        finally:
            done.set()
            worker.join()
        after = sample(ps)
        assert l.last() == 'complete'
        emit(active_s=(end-submit)/1e9, before=idle, after=after, samples=samples,
             submit_ns=submit, first_seen_ns=seen, data_ns=l.data, visible_ns=visible,
             fragment_ms=ms(l.data, visible), peak_bytes=max(s[2] for s in samples))
        t.close()
        emit(post_close=sample(ps[:1]))
        assert l.call('submit', text='hold') == 'accepted'
        until(lambda: l.last() == 'stream.frame')
        os.kill(pid, signal.SIGKILL)
        t = Terminal(l)
        emit(recovered_ms=ms(t.start, t.wait('Interrupted')))
        t.close()
        l.stop()
        l.query('pragma wal_checkpoint(truncate)')
        emit(checkpoint_bytes=l.db.stat().st_size, rows=l.query('SELECT kind,count(*) FROM events GROUP BY kind'))


if __name__ == '__main__':
    emit(binary=hashlib.sha256(BIN.read_bytes()).hexdigest(),
         workload=hashlib.sha256(Path(__file__).read_bytes() + Path(__file__).with_name('fixture.py').read_bytes()).hexdigest())
    startup()
    usage()
