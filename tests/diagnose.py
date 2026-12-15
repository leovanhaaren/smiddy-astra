"""A closed trace through real Bash, then replay without a running daemon."""
import contextlib
import json
import sqlite3
import subprocess
import time
import unittest

from fixture import BIN, delta, lab, until
from inspector import digest, replay
from tools import call, configure, plan, start


def trace(l, *args, ok=True, inspect='1'):
    r = subprocess.run([BIN, 'trace', *map(str, args)], cwd=l.home,
                       env=dict(SMIDDY_HOME=str(l.home), SMIDDY_INSPECT=inspect),
                       capture_output=True, timeout=5)
    if not ok:
        assert r.returncode and not r.stdout
        return
    assert not r.returncode and len(r.stdout) <= 50000, r.stderr
    assert all(32 <= b < 127 for b in r.stdout[:-1])
    return json.loads(r.stdout)


class Diagnosis(unittest.TestCase):
    def test_failure(self):
        with lab() as l:
            configure(l)
            t = start(l)
            marker = l.home / 'dispatches'

            def respond(req, send):
                match len(l.requests):
                    case 1:
                        plan(send, call(0, 'bash', command='printf x >>dispatches; printf checked'))
                    case 2:
                        send(delta('Connection lost'))  # EOF without settlement
                    case 3:
                        plan(send, call(0, 'bash', command='"$SMIDDY_BIN" trace "$SMIDDY_PREVIOUS"'))
                    case 4:
                        tool = json.loads(req['messages'][-1]['content'])
                        events = json.loads(tool['output'])['events']
                        if (events[-1]['kind'] == 'failed' and 'incomplete' in events[-1]['preview']
                                and any('checked' in e.get('preview', '') for e in events)):
                            send(delta('Shell finished; the second stream was incomplete.', 'stop'))
                            send('[DONE]')

            l.respond = respond
            t.key('Check once.\r')
            until(lambda: l.requests and l.last() == 'failed')
            end = l.query('SELECT max(seq) FROM events')[0][0]
            closed = trace(l, end)
            assert closed['through'] == end == closed['events'][-1]['seq']
            for args in [(), (0,), (1,), (end - 1,), (end, end)]:
                trace(l, *args, ok=False)
            trace(l, end, ok=False, inspect='0')
            t.key('Explain the previous failure using the closed trace via bash.\r')
            t.wait('Shell finished; the second stream was incomplete.')
            assert json.loads(json.loads(l.requests[-1]['messages'][-1]['content'])['output']) == closed
            t.close()
            l.stop()
            before = l.query('SELECT * FROM events ORDER BY seq')
            assert trace(l, end) == closed
            assert replay(l, 10)['terminal'] == 'complete'
            pieces = [p for body, in l.query(f"SELECT body FROM events WHERE seq<={end} AND kind='stream.frame' ORDER BY seq")
                      for p in json.loads(body)]
            assert pieces[-1]['text'] == 'Connection lost'
            for speed in [1, 10]:
                now = time.monotonic()
                r = replay(l, speed, 1)
                assert r['requests'] == list(map(digest, l.requests[:2]))
                assert r['stream_sha256'] == digest(pieces)
                assert r['failure_request'] == 2 and r['failure_after'] == len(pieces)
                assert r['terminal'] == 'failed' and r['simulated_results'] == 1
                print('%dx: failed request 2 after %d fragments, replay %.2f ms' %
                      (speed, len(pieces), (time.monotonic() - now) * 1000))
            assert l.query('SELECT * FROM events ORDER BY seq') == before
            with contextlib.closing(sqlite3.connect(l.db)) as db, db:
                db.execute("UPDATE events SET body=replace(body,'checked','changed') WHERE kind='tool.result'")
            replay(l, 10, 1, ok=False)
            assert marker.read_text() == 'x' and len(l.requests) == 4
            assert not (l.home / 'agent.sock').exists()

    def test_between_requests(self):
        with lab() as l:
            configure(l)
            t = start(l)

            def respond(req, send):
                # Stop the loop after the already-authorized Bash result, before request 2.
                plan(send, call(0, 'bash', command="printf '{}' >config.json"))

            l.respond = respond
            t.key('Disable after the call.\r')
            until(lambda: l.requests and l.last() == 'failed')
            t.close()
            l.stop()
            seq, = l.query("SELECT seq FROM events WHERE kind='tool.result'")[0]
            assert len(l.requests) == 1
            r = replay(l, 10, 1)
            assert r['terminal'] == 'failed' and r['failure_request'] is None
            assert r['failure_after_event'] == seq and r['simulated_results'] == 1
            with contextlib.closing(sqlite3.connect(l.db)) as db, db:
                db.execute("DELETE FROM events WHERE seq>?", (seq,))
            r = replay(l, 10, 1)
            assert r['terminal'] == 'interrupted' and r['failure_request'] is None
            assert r['failure_after_event'] == seq

    def test_cancel_header(self):
        with lab() as l:
            configure(l)
            t = start(l)
            l.respond = lambda req, send: plan(send, call(0, 'bash', command='printf started; sleep 20'))
            t.key('wait\r')
            try:
                t.wait('Running tools')
                until(lambda: l.last() == 'tool.output')
                t.key('\x03')
                t.wait('Tool outcome unknown. Check workspace')
                t.key('draft')
                t.wait('> draft')
                assert 'Tool outcome unknown' in t.screen.display[0], t.screen.display
                assert 'Tool outcome unknown. Check workspace' in '\n'.join(t.screen.display[1:])
                assert l.last() == 'unknown'
            finally:
                t.close()

    def test_bounds(self):
        with lab() as l:
            configure(l)
            t = start(l)
            t.close()
            l.stop()
            with contextlib.closing(sqlite3.connect(l.db)) as db, db:
                db.executemany('INSERT INTO events(turn,attempt,wall_us,offset_us,kind,body) VALUES(1,1,0,0,?,?)',
                               [('tool.result', json.dumps({'content': '\u202e\x9b\x7f' + '𐀀' * 5000}, ensure_ascii=False))] * 40
                               + [('failed', '{}')])
            result = trace(l, 41)
            assert result['truncated'] and len(result['events']) == 32
            assert result['events'][0]['clipped'] and result['events'][0]['seq'] == 10


if __name__ == '__main__':
    unittest.main(argv=['diagnose'])
