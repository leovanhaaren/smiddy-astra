"""Real PTY, loopback provider, offline replay. No installed daemon or credentials."""
import hashlib
import json
import os
import sqlite3
import subprocess
import time
import unittest
from fixture import BIN, Terminal, lab, until

OPEN = '\x0f'
DOWN = '\x1b[B'
UP = '\x1b[A'
END = '\x1b[F'


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, ensure_ascii=False,
                                     separators=(',', ':')).encode()).hexdigest()


def replay(l, speed, *seq, ok=True):
    r = subprocess.run([BIN, 'replay', str(speed), *map(str, seq)], cwd=l.home,
                       env={'SMIDDY_HOME': str(l.home)}, capture_output=True, timeout=10)
    if ok:
        assert not r.returncode, r.stderr
        return json.loads(r.stdout)
    assert r.returncode and not r.stdout


class Inspector(unittest.TestCase):
    def test_live(self):
        with lab() as l:
            t = Terminal(l)
            t.wait('Ready')
            t.key('hold\r')
            t.wait('Hello café')
            seq, body = l.query("select seq,body from events where kind='stream.frame'")[0]
            item = json.loads(body)[0]
            title = f"Chunk #{seq}:0  +{item['us']} us"

            def drill():
                t.key('draft' + OPEN)
                t.wait('Turn #1:0')
                t.key('\r')
                t.wait('Step 1 / Attempt')
                t.key('\r' + DOWN * 2 + '\r')
                t.wait('Event JSON')
                t.wait(title)
                t.wait('Hello café')
                # A PTY read can stop halfway through the expanded event.
                t.wait('\n} ')
                return t.screen.display.copy()

            live = drill()
            time.sleep(.35)  # A visible stall, retained in the next fragment's offset.
            t.key(END)
            t.wait('following')
            l.release.set()
            t.wait('complete  following')
            t.key(UP)
            t.wait('"done": true')
            t.key(OPEN)
            t.wait('> draft')
            t.close()
            l.stop()
            t = Terminal(l)
            t.wait('from first')
            self.assertEqual(live, drill())
            print('Live and reopened:', title, item['text'])
            t.close()
            l.stop()
            rows = l.query('select * from events order by seq')
            pieces = [p for b, in l.query("select body from events where kind='stream.frame' order by seq") for p in json.loads(b)]
            for speed in [1, 10]:
                start = time.monotonic()
                result = replay(l, speed, 1)
                elapsed = time.monotonic() - start
                self.assertGreaterEqual(elapsed, pieces[-1]['us'] / (1e6 * speed) - .005)
                if speed == 1:
                    original = elapsed
                else:
                    self.assertLess(elapsed, original)
                self.assertEqual(result, dict(request_sha256=digest(l.requests[0]), stream_sha256=digest(pieces),
                                              fragments=len(pieces), terminal='complete', failure_after=None))
                print(speed, result)
            self.assertEqual(rows, l.query('select * from events order by seq'))
            self.assertEqual(len(l.requests), 1)
            self.assertFalse(os.path.exists(l.sock))
            with sqlite3.connect(l.db) as db:
                db.execute('delete from events where seq>?', (seq,))
            db.close()
            for speed in [1, 10]:
                result = replay(l, speed)
                self.assertEqual(result['terminal'], 'interrupted')
                self.assertEqual(result['failure_after'], 1)
                self.assertEqual(result['stream_sha256'], digest([item]))
                print('Truncated', speed, result)

    def test_navigation(self):
        with lab() as l:
            t = Terminal(l)
            t.wait('Ready')
            t.key('one\r')
            t.wait('from first')
            t.key('two\r')
            until(lambda: len(l.requests) == 2 and l.last() == 'complete')
            t.key(OPEN)
            t.wait('"two"')
            t.key(UP)
            t.wait('Turn #1:0')
            t.key('\r\r' + DOWN * 4 + '\r')
            t.wait('Event JSON')
            t.wait('"finish": "stop"')
            seq, body = l.query("select seq,body from events where kind='stream.frame' order by seq limit 1 offset 1")[0]
            if len(json.loads(body)) > 1:
                t.wait(f'Chunk #{seq}:1')
            t.key('\x1b[D' * 4)
            t.wait('Ctrl+O inspect')
            self.assertEqual(len(l.requests), 2)
            result = replay(l, 10)
            self.assertEqual(result['request_sha256'], digest(l.requests[1]))

    def test_failure(self):
        with lab() as l:
            t = Terminal(l)
            t.wait('Ready')
            t.key('control\r')
            t.wait('from first')
            t.key(OPEN + END + UP * 6 + '\r')
            t.wait('forbidden')
            self.assertNotIn(b'\x1b]52;', t.raw)
            t.key(OPEN)
            t.wait('Ready')
            t.key('eof\r')
            t.wait('Request failed')
            self.assertEqual(replay(l, 10)['terminal'], 'failed')
            t.key('secret\r')
            until(lambda: l.last() == 'failed' and len(l.requests) == 3)
            replay(l, 10, ok=False)
            t.close()
            l.stop()
            with sqlite3.connect(l.db) as db:
                db.execute("update events set version=2 where seq=1")
            db.close()
            replay(l, 10, 1, ok=False)


if __name__ == '__main__':
    import sys
    unittest.main(argv=[sys.argv[0], '-v', *sys.argv[2:]])
