"""Two independent builds, real PTY, SQLite and child processes; no live routes."""
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import signal
import socket
import sqlite3
import subprocess
import sys
import time
import unittest
import uuid

import claude
import observer
from fixture import BIN, Terminal, lab, until
from tools import answer, call, configure, plan, start

NEW = Path(sys.argv[2]).resolve()
DIGEST = hashlib.sha256(NEW.read_bytes()).hexdigest()
assert DIGEST != hashlib.sha256(BIN.read_bytes()).hexdigest()
NOTE = 'Review the marker'


def phase(l):
    p = l.home / 'handoff.json'
    return json.loads(p.read_bytes())['phase'] if p.exists() else None


def owner(l):
    try:
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(.3)
            s.connect(l.sock)
            return json.loads(s.makefile('rb').readline())
    except (OSError, ValueError):
        return {}


def schedule(l, target=NEW, ok=True):
    p = subprocess.run([BIN, 'handoff', target, NOTE], cwd=l.home, env=l.env,
                       capture_output=True, timeout=6)
    assert (p.returncode == 0) == ok, p.stderr


def trial(l):
    until(lambda: phase(l) == 'Trial' and owner(l).get('build') == DIGEST)
    return l.call('hello')


def launch(l, binary=BIN):
    return subprocess.Popen([binary, 'daemon'], cwd=l.home, env=l.env, stderr=subprocess.DEVNULL)


def revert(l, pid):
    os.kill(pid, signal.SIGKILL)
    until(lambda: not owner(l) or phase(l) == 'Reverted')
    until(lambda: phase(l) == 'Reverted' and owner(l))
    assert owner(l)['build'] == hashlib.sha256(BIN.read_bytes()).hexdigest()


class Handoff(unittest.TestCase):
    def test_self(self):
        with lab() as l:
            configure(l)
            l.env['SMIDDY_HANDOFF'] = '1'
            t = start(l)
            old = l.call('hello')
            (l.home / 'built').symlink_to(NEW)

            def respond(req, send):
                if len(l.requests) == 1:
                    command = 'printf x >> marker && "$SMIDDY_BIN" handoff ./built "Review the marker"'
                    return plan(send, call(0, 'bash', command=command))
                if len(l.requests) == 2:
                    l.release.wait(15)
                if len(l.requests) == 3:
                    return plan(send, call(0, 'bash', command='printf y >> marker'))
                answer(send)

            l.respond = respond
            t.key('Schedule from Bash\r')
            until(lambda: len(l.requests) == 2)
            self.assertEqual(phase(l), 'Draining')
            self.assertEqual(l.call('hello'), old)
            self.assertEqual(l.call('create'), 'busy')
            schedule(l, ok=False)
            now = time.monotonic()
            l.release.set()
            pid = trial(l)
            self.assertNotEqual(pid, old)
            record = json.loads((l.home / 'handoff.json').read_bytes())
            backup = l.home / record['backup']
            self.assertEqual(backup.stat().st_mode & 0o077, 0)
            with closing(sqlite3.connect(backup)) as db:
                self.assertEqual(db.execute('select max(seq) from events').fetchone()[0], record['mark'])
            status = subprocess.check_output([BIN, 'handoff'], env=l.env, cwd=l.home, text=True)
            self.assertEqual(status.strip(), f'Trial {DIGEST} "{NOTE}"')
            print(status.strip(), f'{(time.monotonic()-now)*1000:.1f} ms release to status, {backup.stat().st_size} backup bytes')
            t.wait('Loop passed.')
            t.wait('Ready')
            t.key(NOTE + '\r')
            until(lambda: len(l.requests) == 4 and l.last() == 'complete')
            self.assertEqual(l.requests[2]['messages'][-1]['content'], NOTE)
            self.assertEqual(l.requests[2]['messages'][-2]['content'], 'Loop passed.')
            for p in [launch(l) for _ in range(5)]:
                self.assertNotEqual(p.wait(5), 0)
            self.assertEqual(l.call('hello'), pid)
            revert(l, pid)
            self.assertEqual(len(l.query("select seq from events where kind='complete'")), 2)
            observer.run_test(l, 'Continue on predecessor')
            self.assertEqual(len(l.requests), 5)
            self.assertEqual((l.home / 'marker').read_text(), 'xy')

    def test_postpone(self):
        with lab() as l:
            l.env['SMIDDY_HANDOFF'] = '1'
            start(l)
            old = l.call('hello')
            self.assertEqual(l.call('submit', text='hold'), 'accepted')
            until(lambda: l.requests)
            schedule(l)
            until(lambda: phase(l) == 'Postponed', 13)
            l.release.set()
            until(lambda: l.last() == 'complete')
            self.assertEqual(l.call('hello'), old)
            observer.run_test(l, 'Still here')

    def test_incompatible_and_helper_death(self):
        for kill in (False, True):
            with lab() as l:
                l.env['SMIDDY_HANDOFF'] = '1'
                start(l)
                observer.run_test(l)
                fake = l.home / 'incompatible'
                fake.write_text(f'#!{sys.executable}\nimport os, time, socket, json\n'
                                's=socket.socket(fileno=0)\n'
                                + ('open("helper", "w").write(str(os.getppid()))\ns.recv(1)\n' if kill else
                                   's.sendall(json.dumps(dict(protocol=2,pid=os.getpid())).encode())\n'))
                fake.chmod(0o700)
                schedule(l, fake)
                if kill:
                    path = l.home / 'helper'
                    until(lambda: path.exists() and path.read_text())
                    for contender in [launch(l) for _ in range(3)]:
                        self.assertNotEqual(contender.wait(5), 0)
                    self.assertEqual(phase(l), 'Testing')
                    os.kill(int(path.read_text()), signal.SIGKILL)
                until(lambda: phase(l) == 'Reverted' and owner(l))
                observer.run_test(l, 'Continue')
                self.assertEqual(len(l.requests), 2)

    def test_stable_target(self):
        with lab() as l:
            l.env['SMIDDY_HANDOFF'] = '1'
            t = start(l)
            schedule(l)
            trial(l)
            t.close()
            l.stop()
            until(lambda: phase(l) == 'Active')
            start(l)
            self.assertEqual(owner(l)['build'], DIGEST)
            observer.run_test(l)

    def test_changed_prefix(self):
        with lab() as l:
            l.env['SMIDDY_HANDOFF'] = '1'
            t = start(l)
            observer.run_test(l)
            schedule(l)
            trial(l)
            t.close()
            l.stop()
            until(lambda: phase(l) == 'Active')
            with closing(sqlite3.connect(l.db)) as db:
                db.execute('update events set wall_us=0 where seq=1')
                db.commit()
            self.assertNotEqual(launch(l).wait(6), 0)
            self.assertFalse(owner(l))

    def test_resume_matrix(self):
        # Record with the candidate. Start the predecessor on a disposable
        # prefix ending at each kind, not just a set of terminal transcripts.
        seen = set()
        for external in (False, True):
            with lab() as l:
                if external:
                    claude.setup(l)
                else:
                    configure(l)
                p = launch(l, NEW)
                until(lambda: owner(l))
                if external:
                    observer.run_test(l, 'Read note.')
                    (l.home / json.loads((l.home / 'calls').read_text())[1]).unlink()
                    self.assertEqual(l.call('submit', text='Again'), 'accepted')
                    until(lambda: l.last() == 'unknown')
                else:
                    def respond(req, send):
                        if req['messages'][-1]['role'] == 'tool':
                            return answer(send)
                        plan(send, call(0, 'bash', command='echo ok'))

                    l.respond = respond
                    self.assertEqual(l.call('observer', mode='builtin'), 'ok')
                    observer.run_test(l)
                    fault = observer.SCRIPT.replace('    e =', '    sys.exit(1)\n    e =')
                    self.assertEqual(l.call('observer', mode=str(observer.install(l, fault))), 'ok')
                    observer.run_test(l)
                    until(lambda: observer.notes(l, 'gap'))
                    del l.respond
                    self.assertEqual(l.call('submit', text='denied'), 'accepted')
                    until(lambda: l.last() == 'failed')
                    target = str(uuid.uuid4())
                    self.assertEqual(l.call('submit', id=target, text='hold'), 'accepted')
                    until(lambda: l.last() == 'stream.frame')
                    self.assertEqual(l.call('cancel', target=target), 'cancelled')
                    self.assertEqual(l.call('submit', text='hold'), 'accepted')
                    until(lambda: l.last() == 'stream.frame')
                    p.kill()
                    p.wait(5)
                    p = launch(l, NEW)
                    until(lambda: owner(l) and l.last() == 'interrupted')
                    l.release.set()
                l.stop()
                self.assertEqual(p.wait(5), 0)
                source = l.db.read_bytes()
                for seq, kind in l.query('select min(seq),kind from events group by kind'):
                    if kind in seen:
                        continue
                    seen.add(kind)
                    l.db.write_bytes(source)
                    with sqlite3.connect(l.db) as db:
                        db.execute('delete from events where seq>?', (seq,))
                    db.close()
                    tail = l.query("select kind from events where kind not like 'observer.%' order by seq desc limit 1")[0][0]
                    p = launch(l)
                    until(lambda: owner(l))
                    expected = kind
                    if tail.startswith(('claude.', 'tool.')) and tail != 'tool.result':
                        expected = 'unknown'
                    elif tail in ('intent', 'stream.frame'):
                        expected = 'interrupted'
                    elif tail in ('admitted', 'plan', 'tool.result'):
                        expected = 'complete'
                    try:
                        until(lambda: l.last() == expected)
                    except TimeoutError:
                        self.fail((kind, tail, expected, l.last()))
                    if expected == 'unknown':
                        self.assertNotEqual(l.call('submit', text='do not replay'), 'accepted')
                    self.assertEqual(l.query("select kind from events where seq=" + str(seq)), [(kind,)])
                    l.stop()
                    self.assertEqual(p.wait(5), 0)
                if external:
                    self.assertEqual(len((l.home / 'calls').read_text().splitlines()), 2)
        self.assertEqual(seen, set('admitted intent stream.frame complete failed cancelled interrupted plan tool.intent tool.spawn tool.output tool.result unknown claude.intent claude.frame claude.event claude.use claude.output claude.result observer.annotation observer.gap'.split()))
        print('Predecessor resume:', ', '.join(sorted(seen)))

    def test_disabled(self):
        with lab() as l:
            start(l)
            schedule(l, ok=False)
            self.assertIsNone(phase(l))


if __name__ == '__main__':
    unittest.main(argv=['handoff', '-v', *sys.argv[3:]])
