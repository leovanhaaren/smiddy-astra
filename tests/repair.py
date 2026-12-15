"""Repair the real stream fixture in a disposable checkout, with a scripted TLS peer."""
import contextlib
import difflib
import hashlib
import json
import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import sys
import time
import unittest
import uuid

from fixture import Terminal, lab, until
from tools import answer, call, configure, plan, start


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def enable(l):
    configure(l)
    config = l.home / 'config.json'
    config.write_text(json.dumps(dict(json.loads(config.read_text()), mutations=True)))


def results(req):
    return [json.loads(m['content']) for m in req['messages'] if m['role'] == 'tool']


class Repair(unittest.TestCase):
    def test_repair(self):
        with lab() as l:
            enable(l)
            repo = l.home / 'checkout'
            root = Path(__file__).resolve().parents[1]
            subprocess.run(['git', 'clone', '-q', '--local', '--no-hardlinks', str(root), str(repo)],
                           check=True, env=l.env)
            target = repo / 'tests/fixture.py'
            original = target.read_text()
            good = "'finish_reason': finish"
            bad = "'finish_reason': None"
            self.assertEqual(original.count(good), 1)
            broken = original.replace(good, bad)
            target.write_text(broken)
            target.chmod(0o751)
            check = "from fixture import delta\nassert delta('done', 'stop')['choices'][0]['finish_reason'] == 'stop'\n"

            def test():
                return subprocess.run([sys.executable, '-B', 'tests/check_delta.py', 'unused'],
                                      capture_output=True, cwd=repo, env=l.env)

            def respond(req, send):
                prior = results(req)
                if not prior:
                    plan(send, call(0, 'write', path='checkout/tests/check_delta.py', sha256='absent', content=check),
                         call(1, 'read', path='checkout/tests/fixture.py', limit=40))
                elif len(prior) == 2:
                    l.failure = test()
                    plan(send, call(0, 'edit', path='checkout/tests/fixture.py', sha256=prior[-1]['sha256'],
                                    edits=[dict(old=bad, new=good)]))
                else:
                    answer(send)

            l.respond = respond
            t = start(l)
            now = time.monotonic()
            t.key('Add a regression test and repair the missing finish reason in checkout.\r')
            t.wait('Loop passed.')
            elapsed = time.monotonic() - now
            self.assertIn(b'AssertionError', l.failure.stderr)
            fixed = test()
            self.assertEqual(fixed.returncode, 0, fixed.stderr)
            self.assertEqual(target.read_text(), original)
            self.assertEqual(target.stat().st_mode & 0o777, 0o751)
            self.assertEqual((repo / 'tests/check_delta.py').read_text(), check)
            self.assertEqual(subprocess.check_output(['git', 'status', '--porcelain'], cwd=repo, env=l.env).splitlines(),
                             [b' M tests/fixture.py', b'?? tests/check_delta.py'])
            write, read, edit = results(l.requests[-1])
            self.assertEqual(write['observed'], digest(check))
            self.assertEqual(read['sha256'], digest(broken))
            self.assertEqual(edit, dict(expected=digest(broken), prior=digest(broken), intended=digest(original), observed=digest(original)))
            self.assertEqual(l.requests[0]['tools'], l.requests[-1]['tools'])
            t.close()
            l.stop()
            reopened = Terminal(l)
            reopened.wait('Loop passed.')
            size = l.query('select sum(length(cast(body as blob))) from events')[0][0]
            reopened.key('Check the last repair.\r')
            until(lambda: len(l.requests) == 4)
            self.assertEqual(results(l.requests[-1]), [write, read, edit])
            print(''.join(difflib.unified_diff(broken.splitlines(True), original.splitlines(True), 'broken', 'repaired', n=1)))
            print('Assertion failed before, passed after. Reopened results match. %.3fs, %d event body bytes' %
                  (elapsed, size))

    def test_refusals(self):
        with lab() as l:
            enable(l)
            start(l)
            target = l.home / 'original'
            target.write_text('aaa bc')
            (l.home / 'link').symlink_to(target)
            (l.home / 'parent').symlink_to(l.home)
            sha = digest('aaa bc')
            l.respond = lambda req, send: plan(send,
                call(0, 'edit', path='original', sha256=sha, edits=[dict(old='aa', new='x')]),
                call(1, 'edit', path='original', sha256=sha, edits=[dict(old='bc', new='x'), dict(old='c', new='y')]),
                call(2, 'edit', path='original', sha256=digest('bc'), edits=[dict(old='bc', new='x')]),
                call(3, 'write', path='original', sha256='absent', content='x'),
                call(4, 'write', path='link', sha256=sha, content='x'),
                call(5, 'write', path='parent/original', sha256=sha, content='x'),
                call(6, 'write', path='prompts', sha256='absent', content='x'),
                call(7, 'write', path='original', sha256=digest('bc'), content='x')) if not results(req) else answer(send)
            l.call('submit', text='refuse')
            until(lambda: l.last() == 'complete')
            self.assertEqual(len([r for r in results(l.requests[-1]) if 'error' in r]), 8)
            self.assertEqual(target.read_text(), 'aaa bc')
            self.assertTrue((l.home / 'link').is_symlink())

    def test_disabled_or_malformed_plan(self):
        for enabled in (False, True):
            with self.subTest(enabled=enabled), lab() as l:
                (enable if enabled else configure)(l)
                start(l)
                l.respond = lambda req, send: plan(send, call(0, 'bash', command='touch marker'),
                    call(1, 'write', path='../escape' if enabled else 'file', sha256='absent', content='x'))
                l.call('submit', text='invalid')
                until(lambda: l.last() == 'failed')
                self.assertFalse((l.home / 'marker').exists())
                self.assertFalse(l.query("select seq from events where kind='plan'"))

    def test_interrupted(self):
        with lab() as l:
            enable(l)
            start(l).close()
            with contextlib.closing(sqlite3.connect(l.db)) as db:
                db.execute("""create trigger cut before insert on events when new.kind='tool.result'
                              begin select raise(abort,'cut'); end""")
            l.respond = lambda req, send: plan(send, call(0, 'write', path='marker', sha256='absent', content='x'))
            key = str(uuid.uuid4())
            l.call('submit', id=key, text='cut')
            until(lambda: l.call() == 'storage fault')
            self.assertEqual(l.last(), 'tool.intent')
            info = json.loads(l.query('select body from events order by seq desc limit 1')[0][0])['change']
            self.assertEqual(info, dict(expected='absent', prior='absent', intended=digest('x')))
            marker = l.home / 'marker'
            self.assertEqual(marker.read_text(), 'x')
            os.kill(l.call('hello'), signal.SIGKILL)
            marker.write_text('external change')
            with contextlib.closing(sqlite3.connect(l.db)) as db:
                db.execute('drop trigger cut')
            Terminal(l).wait('Tool outcome unknown')
            self.assertEqual(l.call('retry', target=key), 'Unresolved tool. Start a new session.')
            self.assertEqual(len(l.requests), 1)
            self.assertEqual(marker.read_text(), 'external change')


if __name__ == '__main__':
    unittest.main(argv=['repair'])
