"""Compare storage on one recorded stream; measure the production first page separately."""
import contextlib
import hashlib
import json
import math
from pathlib import Path
import sqlite3
import statistics
import sys
import time

from fixture import BIN, Terminal, lab, clock, until


def emit(**fields):
    print(json.dumps(fields), flush=True)


def summary(values):
    return [statistics.median(values), sorted(values)[math.ceil(.95 * len(values))-1], max(values)]


def groups(pieces, interval):
    pending, size, visible = [], 0, False
    for p in pieces:
        length = len(json.dumps(p, separators=(',', ':')).encode())
        if pending and (p['us'] - pending[0]['us'] >= interval * 1000 or size + length > 65536):
            yield pending, min(p['us'], pending[0]['us'] + interval * 1000)
            pending, size = [], 0
        pending.append(p)
        size += length
        if (p.get('text') and not visible) or p.get('finish') or p.get('done') or not interval:
            yield pending, p['us']
            pending, size = [], 0
        visible |= bool(p.get('text'))
    assert not pending


def compare(l):
    schema = l.query('select sql from sqlite_master where sql is not null order by type desc')
    rows = l.query('select * from events order by seq')
    pieces = [p for r in rows if r[-2] == 'stream.frame' for p in json.loads(r[-1])]
    assert len(pieces) == 1005 and rows[-1][-2] == 'complete'
    emit(recording=pieces, sqlite=sqlite3.sqlite_version)
    for interval in [None, 0, 16, 40, 100]:
        path = l.home / f'{interval}.db'
        frames = [] if interval is None else list(groups(pieces, interval))
        stalls = []
        with contextlib.closing(sqlite3.connect(path, isolation_level=None)) as db:
            assert db.execute('pragma journal_mode=WAL').fetchone()[0] == 'wal'
            db.execute('pragma synchronous=FULL')
            for sql, in schema:
                db.execute(sql)
            db.executemany('insert into revisions values(?,?)', l.query('select * from revisions'))

            def append(row):
                start = clock()
                db.execute('insert into events values(null,?,?,?,?,?,?,?,?,?)', row[1:])
                stalls.append((clock() - start) / 1e6)

            for row in rows[:2]:
                append(row)
            cpu = time.process_time()
            for frame, at in frames:
                append((*rows[2][:-3], at, 'stream.frame', json.dumps(frame, separators=(',', ':'))))
            append(rows[-1])
            elapsed = time.process_time() - cpu
            footprint = path.stat().st_size + Path(str(path) + '-wal').stat().st_size
            assert db.execute('pragma wal_checkpoint(truncate)').fetchone()[0] == 0
            emit(interval_ms=interval, frames=len(frames), db_bytes=path.stat().st_size,
                 db_wal_bytes=footprint, writer_cpu_s=elapsed, insert_ms=summary(stalls),
                 modeled_wait_ms=summary([(at-p['us'])/1000 for frame, at in frames for p in frame]) if frames else None)


if __name__ == '__main__':
    emit(binary=hashlib.sha256(BIN.read_bytes()).hexdigest(),
         workload=hashlib.sha256(Path(__file__).read_bytes() + Path(__file__).with_name('fixture.py').read_bytes()).hexdigest())
    samples = []
    for run in range(1 if '--smoke' in sys.argv else 3):
        with lab() as l:
            t = Terminal(l)
            t.wait('Ready')
            t.key('bench\r')
            t.wait('Fragment')
            for _ in range(2 if '--smoke' in sys.argv else 50):
                start = clock()
                t.key('\x0f')
                end = t.wait('Turn #1:0')
                samples.append((end-start)/1e6)
                emit(run=run, open_ns=start, visible_ns=end, first_ms=samples[-1], state=l.last())
                t.key('\x0f')
                t.wait('Ctrl+O inspect')
            t.wait('from first')
            until(lambda: l.last() == 'complete')
            t.close()
            l.stop()
            if not run:
                compare(l)
    emit(first_ms=summary(samples))
