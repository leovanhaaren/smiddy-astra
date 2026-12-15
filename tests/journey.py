import fcntl
import json
from pathlib import Path
import os
import signal
import socket
import subprocess
import time
import unittest
import uuid

from fixture import BIN, Terminal, lab, until


class Journey(unittest.TestCase):
    def test_detach(self):
        with lab() as l:
            with (l.home / 'daemon.lock').open('w') as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                t = Terminal(l)
                t.wait('Connecting')
                t.key('holX\x7fd')
                t.wait('> hold')
                self.assertFalse(l.requests)
            t.wait('Ready')
            t.key('\r')
            t.wait('Hello café')
            t.close()
            self.assertEqual(l.last(), 'stream.frame')
            l.prompt.write_text('second')
            l.release.set()
            until(lambda: l.last() == 'complete')
            t = Terminal(l)
            t.wait('from first')
            t.key('control\r')
            t.wait('from second')
            self.assertNotIn(b'\x1b]52;', t.raw)
            self.assertEqual([m['content'] for m in l.requests[-1]['messages']],
                             ['second', 'hold', 'Hello café from first', 'control'])
            print('Typed before connection; detached mid-answer; returned and changed system prompt.')
            print('\n'.join(x.rstrip() for x in t.screen.display if x.strip()))
            self.assertEqual(len(l.query('select * from revisions')), 2)
            frames = l.query("select body from events where kind='stream.frame' order by seq")
            pieces = [p for (body,) in frames for p in json.loads(body)]
            self.assertEqual(sum(p.get('done', False) for p in pieces), 2)
            self.assertEqual(sum(p.get('finish') == 'stop' for p in pieces), 4)
            self.assertEqual(sum(p.get('usage', {}).get('total_tokens', 0) for p in pieces), 34)
            self.assertTrue(all('us' in p for p in pieces))

    def test_race_and_lost_ack(self):
        with lab() as l:
            clients = [Terminal(l) for _ in range(10)]
            pids = set()
            for t in clients:
                t.wait('Ready')
                pids.add(l.call('hello'))
            self.assertEqual(len(pids), 1)
            for path in (l.db, Path(l.sock), Path(str(l.db) + '-wal')):
                self.assertFalse(path.stat().st_mode & 0o077)
            key = str(uuid.uuid4())
            l.call('submit', lose=True, id=key, text='hold')
            until(lambda: l.call(id=key) == 'accepted')
            self.assertEqual(l.call('submit', id=key, text='hold'), 'accepted')
            self.assertEqual(l.call('submit', id=key, text='changed'), 'conflict')
            self.assertEqual(l.call('submit', text='second'), 'busy')
            clients[1].key('draft\r')
            clients[1].wait('busy')
            self.assertIn('> draft', clients[1].screen.display[-2])
            l.release.set()
            for t in clients:
                t.wait('from first')
            self.assertEqual(len(l.requests), 1)
            self.assertEqual(len(l.query("select * from events where kind='admitted'")), 1)

    def test_cancel(self):
        with lab() as l:
            t = Terminal(l)
            t.wait('Ready')
            t.key('hold\r')
            t.wait('Hello café')
            t.key('draft\x03')
            t.wait('restore draft')
            self.assertEqual(l.last(), 'stream.frame')
            t.key('\x03')
            t.wait('[cancelled]')
            l.release.set()
            t.key('\x15')
            t.wait('> draft')
            t.key('\r')
            t.wait('from first')
            self.assertEqual(len(l.requests[-1]['messages']), 2)
            self.assertEqual(len(l.query("select * from events where kind='cancelled'")), 1)

    def test_kill_and_retry(self):
        with lab() as l:
            t = Terminal(l)
            t.wait('Ready')
            t.key('hold\r')
            t.wait('Hello café')
            t.close()
            rows = l.query('select * from events order by seq')
            os.kill(l.call('hello'), signal.SIGKILL)
            l.prompt.write_text('changed')
            (l.home / 'config.json').write_text(json.dumps(dict(enabled=True, model='changed', max_tokens=50)))
            t = Terminal(l)
            t.wait('Interrupted')
            self.assertEqual(l.last(), 'interrupted')
            self.assertEqual(rows, l.query('select * from events order by seq')[:-1])
            self.assertEqual(len(l.requests), 1)
            l.release.set()
            t.key('\x12')
            t.wait('from first')
            self.assertEqual(len(l.requests), 2)
            self.assertEqual(*l.requests)
            self.assertEqual(len(l.query('select distinct turn from events')), 1)
            self.assertEqual(len(l.query('select distinct attempt from events')), 2)

    def test_storage_fault(self):
        with lab() as l:
            t = Terminal(l)
            t.wait('Ready')
            l.query("CREATE TRIGGER full BEFORE INSERT ON events WHEN NEW.kind='stream.frame' BEGIN SELECT RAISE(FAIL,'full'); END")
            t.key('hello\r')
            t.wait('storage fault')
            self.assertEqual(l.last(), 'intent')
            self.assertEqual(l.call('submit', text='next'), 'storage fault')
            self.assertNotIn(b'Hello', t.raw)
            self.assertEqual(len(l.requests), 1)
            t.close()
            l.stop()
            l.query('DROP TRIGGER full')
            Terminal(l).wait('Interrupted')
            self.assertEqual(len(l.requests), 1)

    def test_bad_streams(self):
        with lab() as l:
            Terminal(l).wait('Ready')
            for mode in ('denied', 'secret', 'eof', 'missing', 'error'):
                self.assertEqual(l.call('submit', text=mode), 'accepted')
                until(lambda: l.last() == 'failed')
            self.assertEqual(len(l.requests), 5)
            self.assertNotEqual(l.call('submit', text='fixture-credential'), 'accepted')
            for path in l.home.glob('events.db*'):
                self.assertNotIn(b'fixture-credential', path.read_bytes())
            self.assertNotIn('fixture-', str(l.query("SELECT body FROM events WHERE kind='stream.frame'")))

    def test_unsafe(self):
        with lab() as l:
            path = Path(l.sock)
            path.write_text('preserve')
            for mode in (0o700, 0o755):
                l.home.chmod(mode)
                result = subprocess.run([BIN, 'daemon'], env=l.env, cwd=l.home, capture_output=True, timeout=3)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(path.read_text(), 'preserve')
            l.home.chmod(0o700)
            path.unlink()
            with socket.socket(socket.AF_UNIX) as s:
                s.bind(l.sock)
                path.chmod(0o777)
                result = subprocess.run([BIN, 'daemon'], env=l.env, cwd=l.home, capture_output=True, timeout=3)
                self.assertNotEqual(result.returncode, 0)
            path.unlink()


if __name__ == '__main__':
    import sys
    unittest.main(argv=[sys.argv[0], '-v', *sys.argv[2:]])
