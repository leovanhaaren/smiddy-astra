"""Offline PTY load ladder. Full protocol by default; --short is exploratory only."""
import contextlib
import hashlib
import json
import math
from pathlib import Path
import queue
import sqlite3
import sys
import time
import threading

import psutil

from baseline import emit, sample, ms
from fixture import BIN, Terminal, lab, clock, delta, until
from inspector import OPEN, DOWN, UP, END
from workspace import LIST

SHORT = '--short' in sys.argv
SECONDS = 2 if SHORT else 300
RUNS = 1 if SHORT else 3


def seed(l, dormant, size, streams):
    # Projection-only synthetic history. Never use these rows for request replay.
    t = Terminal(l)
    t.wait('Ready')
    t.close()
    l.stop()
    with contextlib.closing(sqlite3.connect(l.db)) as db:
        db.executemany('insert into sessions(id) values(?)', [(s,) for s in range(2, streams + dormant + 2)])
        def append(session, kind, body):
            db.execute('insert into events(version,session,turn,attempt,kind,wall_us,offset_us,body) values(2,?,?,?,?,0,0,?)',
                       (session, str(session), str(session), kind, json.dumps(body)))
        for s in range(streams + 2, streams + dormant + 2):
            append(s, 'admitted', {'text': 'dormant'})
            append(s, 'cancelled', {})
        append(2, 'admitted', {'text': 'history'})
        while size:
            n = min(size, 32000)
            append(2, 'stream.frame', [{'text': ('h' * 63 + '\n') * (n // 64) + 'h' * (n % 64)}])
            size -= n
        append(2, 'stream.frame', [{'text': '\nhistory tail'}])
        append(2, 'cancelled', {})
        db.commit()


def percentile(seq, p=95):
    return sorted(seq)[math.ceil(len(seq) * p / 100) - 1]


def measure(l, streams):
    t = Terminal(l)
    t.wait('Ready')
    t.key(LIST)
    t.wait('#2 ')
    t.key(DOWN + '\r\r')
    t.wait('history tail')
    t.key(LIST + UP + '\r\r')
    t.wait('Ready  #1 ')
    slow = Terminal(l)
    slow.wait('Ready')  # Leave this PTY unread during the run.
    ps = [psutil.Process(pid) for pid in (l.call('hello'), t.process.pid, slow.process.pid)]
    before = sample(ps)
    stamps = []
    stop = threading.Event()
    finished = queue.SimpleQueue()
    def produce(mode, send):
        for i in range(20 if SHORT else 4000):  # Rotate before the transport deadline.
            if stop.is_set():
                break
            if not i % 20:
                for _ in range(8):
                    send(delta('burst\n'))
            if mode == 'capacity:1':
                stamps.append(clock())
                send(delta(f'line-{len(stamps):07d}\n'))
            else:
                send(delta('background\n'))
            stop.wait(.05)
        if not stop.is_set():
            finished.put(int(mode.split(':')[1]))
    l.produce = produce
    active = [1, *range(3, streams + 2)]
    def submit(s):
        assert l.call('submit', session=s, text=f'capacity:{s}') == 'accepted'
    def next_marker(n):
        # The foreground request can finish between picking a marker and waiting
        # for it. Renew settled streams before waiting for that marker on the PTY.
        while not finished.empty():
            s = finished.get_nowait()
            def settled():
                state = l.query(f'select kind from events where session={s} order by seq desc limit 1')[0][0]
                assert state in ('intent', 'admitted', 'stream.frame', 'complete'), state
                return state == 'complete'
            until(settled)
            submit(s)
        return len(stamps) >= n
    metrics = {k: [] for k in ('echo', 'switch', 'inspect', 'visible', 'checkpoint')}
    samples = []
    draft = ''
    def timed(key, text, metric):
        start = clock()
        t.key(key)
        metrics[metric].append(ms(start, t.wait(text)))
    try:
        for s in active:
            submit(s)
        until(lambda: l.query("select count(distinct session) from events where kind='intent'") == [(streams,)])
        start = clock()
        while clock() - start < SECONDS * 1e9:
            if len(draft) >= 30:
                marker = ':' if draft.startswith('.') else '.'
                t.key('\x7f' * len(draft) + marker)
                t.wait('> ' + marker)
                draft = marker
            draft += chr(97 + len(draft) % 26)
            timed(draft[-1], '> ' + draft, 'echo')
            timed(LIST + DOWN + '\r\r', 'history tail', 'switch')
            timed(LIST + UP + '\r\r', '> ' + draft, 'switch')
            timed(OPEN, 'Turn #' if not metrics['inspect'] else 'following', 'inspect')
            t.key(END)
            t.wait('following')
            t.key(OPEN)
            t.wait('> ' + draft)
            n = len(stamps) + 1
            until(lambda: next_marker(n))
            visible = t.wait(f'line-{n:07d}')
            metrics['visible'].append(ms(stamps[n-1], visible))
            if not samples or clock() - samples[-1][0] > 1e9:
                sizes = sum(p.stat().st_size for p in l.home.glob('events.db*') if not p.name.endswith('-shm'))
                now = clock()
                progress = l.query('pragma wal_checkpoint(passive)')
                metrics['checkpoint'].append(ms(now, clock()))
                samples.append((clock(), sample(ps), sizes, progress, psutil.virtual_memory().available))
                assert samples[-1][-1] > 512 * 1024**2, 'memory pressure'
        duration = (clock()-start)/1e9
        after = sample(ps)
    finally:
        stop.set()
        slow.close()
    t.close()
    l.stop()
    assert l.query('pragma wal_checkpoint(truncate)')[0][0] == 0
    p95 = {k: percentile(v) for k,v in metrics.items()}
    passed = all(p95[k] <= budget for k,budget in dict(echo=32, switch=100, inspect=100, visible=50).items())
    passed &= percentile(metrics['echo'], 99) <= 75 and metrics['inspect'][0] <= 100
    emit(duration=duration, requests=len(l.requests), before=before, after=after, samples=samples, ms=metrics, p95=p95,
         frames=l.query("select count(*) from events where session!=2 and kind='stream.frame'")[0][0],
         checkpointed=l.db.stat().st_size, passed=passed, first_trace_ms=metrics['inspect'][0])
    return passed


def sweep(dormant, size):
    def point(streams):
        passes = []
        for run in range(RUNS):
            emit(dormant=dormant, history=size, active=streams, run=run)
            with lab() as l:
                seed(l, dormant, size, streams)
                try:
                    passes.append(measure(l, streams))
                except TimeoutError:
                    emit(passed=False, error='timeout')
                    passes.append(False)
        return all(passes)
    lo, hi = 0, 1
    while hi <= (4 if SHORT else 64):
        if not point(hi):
            while hi-lo > 1:
                mid = (lo+hi)//2
                if point(mid):
                    lo = mid
                else:
                    hi = mid
            emit(last_pass=lo, first_fail=hi)
            return
        lo, hi = hi, hi*2
    emit(lower_bound=lo)


if __name__ == '__main__':
    emit(binary=hashlib.sha256(BIN.read_bytes()).hexdigest(), seconds=SECONDS, runs=RUNS,
         workload=hashlib.sha256(b''.join(p.read_bytes() for p in sorted(Path(__file__).parent.glob('*.py')))).hexdigest())
    for dormant in (0, 100, 1000):
        for history in (658000, 4200000, 24700000):
            sweep(dormant, history)
