"""Exercise daemon-scoped observers with a scripted provider and real tools."""
import json
import os
import subprocess
import time
import unittest

from fixture import BIN, lab, until
from inspector import END, OPEN, UP, replay
from repair import enable, results
from tools import answer, call, plan, start
from workspace import LIST


SCRIPT = '''#!/usr/bin/python3
import json, os, sys, time
assert not os.getenv('SMIDDY_HOME') and not os.getenv('NOT_FOR_TOOLS')
hello = json.loads(input())
assert hello['version'] == 1 and hello['kinds'] == ['bash.exit']
with open('starts', 'a') as f:
    print(os.getpid(), file=f)
print(json.dumps(dict(version=1, subscribe=['bash.exit'])), flush=True)
for line in sys.stdin:
    e = json.loads(line)
    assert set(e) == {'kind','session','seq','exit'} and e['kind'] == 'bash.exit'
    with open('traffic', 'a') as f:
        f.write(line)
    print(json.dumps(dict(session=e['session'], seq=e['seq'],
                          outcome='fail' if e['exit'] else 'pass')), flush=True)
'''


def observer(l, mode, ok=True):
    p = subprocess.run([BIN, 'observer', mode], env=l.env, cwd=l.home, capture_output=True, timeout=5)
    assert (p.returncode == 0) == ok, p.stderr


def install(l, script=SCRIPT):
    path = l.home / 'check'
    path.write_text(script)
    path.chmod(0o700)
    return path


def gone(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    return False


def notes(l, kind='annotation'):
    return [json.loads(body) for body, in l.query(f"select body from events where kind='observer.{kind}' order by seq")]


def respond(req, send):
    last = req['messages'][-1]
    if last['role'] == 'tool':
        return answer(send)
    if last['content'].startswith('Write'):
        fixture = ('chmod +x check && printf \'%s\\n\' \'{"version":1,"kinds":["bash.exit"]}\' '
                   '\'{"kind":"bash.exit","session":3,"seq":4,"exit":1}\' | env -i ./check')
        return plan(send, call(0, 'write', path='check', content=SCRIPT, sha256='absent'),
                    call(1, 'bash', command=fixture))
    if last['content'] == 'burst':
        return plan(send, *(call(i, 'bash', command='true') for i in range(12)))
    plan(send, call(0, 'bash', command='test 1 = ' + ('2' if last['content'] == 'fail' else '1')))


def run_test(l, prompt='pass', session=1):
    before = len(l.query("select seq from events where kind='complete'"))
    now = time.monotonic()
    assert l.call('submit', text=prompt, session=session) == 'accepted'
    until(lambda: len(l.query("select seq from events where kind='complete'")) == before + 1)
    return round((time.monotonic() - now) * 1000, 1)


class Observer(unittest.TestCase):
    def test_journey(self):
        with lab() as l:
            enable(l)
            t = start(l)
            l.respond = respond
            observer(l, 'builtin')
            builtin = run_test(l)
            self.assertEqual(notes(l)[0]['observer'], 'builtin.test')
            self.assertEqual(notes(l)[0]['outcome'], 'pass')
            replay(l, 10)
            terminal = l.query("select seq from events where kind='complete'")[0][0]
            trace = subprocess.check_output([BIN, 'trace', str(terminal)], env=l.env, cwd=l.home)
            self.assertNotIn(b'observer.annotation', trace)
            steps = l.query("""select sum(case when kind='stream.frame' then json_array_length(body) else 1 end)
                             from events where seq>(select seq from events where kind='observer.annotation')""")[0][0]
            t.wait('Loop passed.')
            t.key('draft' + OPEN + END + UP * steps + '\r')
            t.wait('observer.annotation')
            t.wait('"outcome": "pass"')
            t.key(OPEN)
            t.wait('> draft')
            t.key('\x7f' * 5)
            observer(l, 'off')
            t.key('Write an equivalent check observer and test it on a failing fixture.\r')
            t.wait('failing fixture.')
            until(lambda: len(l.requests) == 4)
            until(lambda: l.last() == 'complete')
            result = results(l.requests[-1])[-1]
            self.assertEqual(result['exit'], 0, result)
            self.assertEqual(json.loads(result['output'].splitlines()[1]), dict(seq=4, session=3, outcome='fail'))
            print('Built-in pass. Smiddy wrote check and ran fixture:', result['output'].strip())
            starts, traffic = l.home / 'starts', l.home / 'traffic'
            starts.unlink()
            traffic.unlink()
            off = run_test(l)
            self.assertFalse(starts.exists() or traffic.exists())
            self.assertEqual(len(notes(l)), 1)
            observer(l, l.home / 'check')
            external = run_test(l)
            until(lambda: len(notes(l)) == 2)
            t.key(LIST + 'n')
            t.wait('Added #2')
            install(l, SCRIPT.replace("subscribe=['bash.exit']", "subscribe=['prompt']").replace("'starts'", "'bad'"))
            observer(l, l.home / 'check', ok=False)
            run_test(l, 'fail', session=2)
            until(lambda: len(notes(l)) == 3)
            self.assertEqual([(n['observer'], n['outcome']) for n in notes(l)[1:]],
                             [('external.test', 'pass'), ('external.test', 'fail')])
            received = [json.loads(line) for line in traffic.read_text().splitlines()]
            self.assertEqual([(e['session'], e['seq']) for e in received],
                             [(1, notes(l)[1]['source']), (2, notes(l)[2]['source'])])
            self.assertEqual(len(starts.read_text().splitlines()), 1)
            self.assertTrue((l.home / 'bad').exists())
            self.assertFalse(notes(l, 'gap'))
            rows = l.query("""select count(*),sum(length(a.body)) from events a join events s
                            on s.seq=json_extract(a.body,'$.source') and s.kind='tool.result'
                            and (s.session,s.turn,s.attempt,s.step)=(a.session,a.turn,a.attempt,a.step)
                            where a.kind='observer.annotation'""")[0]
            self.assertEqual(rows[0], 3)
            print('Explicit enable: one child, two sessions, two deliveries; failed reload kept old child.')
            print('Single turn ms off/builtin/external:', off, builtin, external, 'annotation bytes:', rows[1])
            observer(l, 'off')
            until(lambda: gone(int(starts.read_text())))
            run_test(l)
            self.assertEqual(len(traffic.read_text().splitlines()), 2)
            self.assertNotIn('external.test', json.dumps(l.requests))
            l.stop()
            start(l)
            run_test(l)
            self.assertEqual(len(notes(l)), 3)

    def test_late_reply(self):
        with lab() as l:
            enable(l)
            start(l)
            l.respond = respond
            path = install(l, SCRIPT.replace('    e =', '    while not os.path.exists("release"): time.sleep(.005)\n    e ='))
            observer(l, path)
            run_test(l)
            self.assertFalse(notes(l))
            (l.home / 'release').touch()
            until(lambda: l.last() == 'observer.annotation')
            replay(l, 10)
            l.stop()
            start(l)
            run_test(l)
            self.assertEqual(len(notes(l)), 1)
            self.assertEqual(len(l.requests), 4)

    def test_faults(self):
        for fault in ['time.sleep(30)', 'sys.exit(1)', "print('x'*1000000, flush=True)",
                      "print('{}', flush=True)", "print(line, flush=True)"]:
            with self.subTest(fault=fault), lab() as l:
                enable(l)
                start(l)
                l.respond = respond
                path = install(l, SCRIPT.split('    print(json.dumps(dict(session')[0] + '    ' + fault + '\n')
                observer(l, path)
                elapsed = run_test(l)
                if 'sleep' in fault:
                    self.assertFalse(notes(l, 'gap'), elapsed)
                until(lambda: notes(l, 'gap'))
                run_test(l)
                self.assertFalse(notes(l))
                self.assertEqual(len(notes(l, 'gap')), 1)
                self.assertEqual(len((l.home / 'traffic').read_text().splitlines()), 1)
                self.assertEqual(len((l.home / 'starts').read_text().splitlines()), 1)
                print(fault, 'chat ms:', elapsed)

    def test_overflow(self):
        with lab() as l:
            enable(l)
            start(l)
            l.respond = respond
            observer(l, install(l, SCRIPT.replace('    e =', '    time.sleep(30)\n    e =')))
            run_test(l, 'burst')
            self.assertEqual(len(notes(l, 'gap')), 9)
            self.assertFalse(notes(l))
            run_test(l)


if __name__ == '__main__':
    unittest.main(argv=['observer'])
