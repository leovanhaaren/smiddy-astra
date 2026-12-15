"""Real daemon, local TLS and a disposable project. Never contact a provider."""
import contextlib
import json
import os
import signal
import sqlite3
import time
import unittest
import uuid

from fixture import Terminal, delta, lab, until


def call(index, name, **args):
    return dict(index=index, id=f'c{index}', type='function',
                function=dict(name=name, arguments=json.dumps(args)))


def parts(*calls):
    return dict(choices=[dict(index=0, delta=dict(tool_calls=calls))])


def plan(send, *calls):
    send(parts(*calls))
    send(delta(None, 'tool_calls'))
    send(delta('', 'tool_calls'))
    send(dict(choices=[], usage=dict(total_tokens=5)))
    send('[DONE]')


def answer(send):
    send(delta('Loop passed.', 'stop'))
    send('[DONE]')


def configure(l, enabled=True):
    (l.home / 'config.json').write_text(json.dumps(dict(model='fixture', enabled=True,
                                                        tools=enabled, max_tokens=1024,
                                                        shell_env={str(l.home.resolve()): ['RUSTUP_HOME']})))
    l.env['RUSTUP_HOME'] = os.environ.get('RUSTUP_HOME', os.path.expanduser('~/.rustup'))
    l.env.update(HOME=str(l.home), PATH=os.environ['PATH'], NOT_FOR_TOOLS='private-test')


def start(l):
    t = Terminal(l)
    t.wait('Ready')
    return t


class Tools(unittest.TestCase):
    def test_loop(self):
        with lab() as l:
            configure(l)
            (l.home / 'src').mkdir()
            (l.home / 'src/main.rs').write_text('fn main() {}\n#[test] fn loop_test() {}\n')
            (l.home / 'Cargo.toml').write_text('[package]\nname="loop-test"\nversion="0.1.0"\nedition="2021"\n')
            t = start(l)
            desc = l.home / 'prompts/tools/read.md'
            desc.write_text('Read version one')
            command = ('test -z "$NOT_FOR_TOOLS" && command -v git >/dev/null && '
                       'command -v ssh-keygen >/dev/null && test -z "$SSH_AUTH_SOCK" && '
                       'cargo build --offline && cargo test --offline && printf x >>marker')

            def respond(req, send):
                if len(l.requests) != 1:
                    return answer(send)
                desc.write_text('Read version two')
                l.prompt.write_text('second')
                send(parts(dict(index=1, function=dict(arguments='')), dict(index=0, function=dict(arguments='{"pa'))))
                first = call(0, 'read')
                first['function']['arguments'] = 'th":"src/main.rs","offset":2}'
                plan(send, first, call(1, 'bash', command=command), call(2, 'read', path='marker'))

            l.respond = respond
            now = time.monotonic()
            t.key('Read the loop and run its test.\r')
            t.wait('Running tools')
            until(lambda: l.last() == 'complete', 45)
            t.wait('Loop passed.')
            elapsed = time.monotonic() - now
            self.assertEqual(len(l.requests), 2)
            before, after = l.requests
            self.assertEqual(before['tools'], after['tools'])
            self.assertEqual(after['tools'][0]['function']['description'], 'Read version one')
            history = after['messages']
            self.assertEqual([m['role'] for m in history], ['system', 'user', 'assistant', 'tool', 'tool', 'tool'])
            self.assertEqual(history[0]['content'], 'first')
            self.assertEqual([c['id'] for c in history[2]['tool_calls']], ['c0', 'c1', 'c2'])
            self.assertEqual([m['tool_call_id'] for m in history[3:]], ['c0', 'c1', 'c2'])
            read, build, marker = [json.loads(m['content']) for m in history[3:]]
            self.assertEqual(read['output'], '#[test] fn loop_test() {}\n')
            self.assertEqual(build['exit'], 0, build)
            self.assertEqual(marker['output'], 'x')
            self.assertEqual(l.query("select step from events where kind='intent'"), [(1,), (2,)])
            print('read -> restricted build/test -> read -> answer: %.3fs, %d event body bytes' %
                  (elapsed, l.query('select sum(length(cast(body as blob))) from events')[0][0]))
            t.key('again\r')
            until(lambda: len(l.requests) == 3)
            current = l.requests[-1]
            self.assertEqual(current['tools'][0]['function']['description'], 'Read version two')
            self.assertEqual(current['messages'][1:-2], history[1:])

    def test_bounds_and_redaction(self):
        with lab() as l:
            configure(l)
            start(l).close()
            (l.home / 'large').write_text('x' * 60000)
            (l.home / 'sensitive').write_text('fixture-credential')
            l.respond = lambda req, send: (plan(send, call(0, 'read', path='large'),
                                               call(1, 'bash', command="for ((i=0;i<2001;i++)); do echo $i; done; exit 7"),
                                               call(2, 'read', path='sensitive'),
                                               call(3, 'bash', command='printf fixture-; printf credential'))
                                           if len(req['messages']) == 2 else answer(send))
            self.assertEqual(l.call('submit', text='limits'), 'accepted')
            until(lambda: l.last() == 'complete')
            a, b, c, d = [json.loads(m['content']) for m in l.requests[1]['messages'][-4:]]
            self.assertEqual(a, dict(output='x' * 50000, truncated=True))
            self.assertTrue(b['truncated'])
            self.assertEqual(b['exit'], 7)
            self.assertEqual(b['output'].splitlines(), list(map(str, range(1, 2001))))
            self.assertTrue(c['omitted'] and d['omitted'])
            self.assertFalse(l.query("select seq from events where instr(body, 'fixture-credential')>0"))

    def test_invalid(self):
        with lab() as l:
            configure(l)
            start(l).close()
            action = call(0, 'bash', command='touch marker')
            finish = delta(None, 'tool_calls')
            for values in ([parts(action), finish, delta('', 'stop')], [parts(action), finish, dict(error={})],
                           [parts(action), finish], [parts(action)], [parts(action), delta('', 'length')],
                           [parts(action), parts(dict(index=0, id='other')), finish],
                           [parts(action, call(1, 'read', path='x', unexpected=True)), finish],
                           [parts(action, call(2, 'read', path='x')), finish],
                           [parts(action), finish, parts(action)], [parts(action), delta('', 'stop')]):
                with self.subTest(values=values):
                    def respond(req, send, records=values):
                        for value in records:
                            send(value)
                        if records != [parts(action), finish]:
                            send('[DONE]')
                    l.respond = respond
                    self.assertEqual(l.call('submit', text='invalid'), 'accepted')
                    until(lambda: l.last() == 'failed')
            self.assertFalse((l.home / 'marker').exists())
            self.assertEqual(l.query("select seq from events where kind='plan'"), [])

    def test_committed_prefix(self):
        # Fail the next append before killing the daemon. This forces even sub-ms cuts.
        for kind, step, last in [('intent', 1, 'admitted'), ('plan', 1, 'stream.frame'),
                                 ('tool.intent', 1, 'plan'), ('tool.spawn', 1, 'tool.intent'),
                                 ('tool.result', 1, 'tool.spawn'),
                                 ('intent', 2, 'tool.result'), ('complete', 2, 'stream.frame')]:
            with self.subTest(last=last, step=step), lab() as l:
                configure(l)
                t = start(l)
                t.close()
                with contextlib.closing(sqlite3.connect(l.db)) as db:
                    db.execute(f"""create trigger cut before insert on events when new.kind='{kind}' and new.step={step}
                                   begin select raise(abort,'cut'); end""")
                marker = l.home / 'marker'
                l.respond = lambda req, send: (plan(send, call(0, 'bash', command='printf x >>marker'))
                                                if len(req['messages']) == 2 else answer(send))
                key = str(uuid.uuid4())
                l.call('submit', id=key, text='cut')
                until(lambda: l.call() == 'storage fault')
                self.assertEqual(l.last(), last)
                os.kill(l.call('hello'), signal.SIGKILL)
                with contextlib.closing(sqlite3.connect(l.db)) as db:
                    db.execute('drop trigger cut')
                t = Terminal(l)
                if last in ('tool.intent', 'tool.spawn'):
                    t.wait('Tool outcome unknown')
                    self.assertEqual(l.call('retry', target=key), 'Unresolved tool. Start a new session.')
                else:
                    if last == 'stream.frame':
                        t.wait('Interrupted')
                        prior, pos = l.requests[-1], len(l.requests)
                        self.assertEqual(l.call('retry', target=key), 'accepted')
                        until(lambda: l.last() == 'complete')
                        self.assertEqual(l.requests[pos], prior)
                    t.wait('Loop passed.')
                if last == 'tool.intent':
                    self.assertIn(marker.read_text() if marker.exists() else '', ('', 'x'))
                    self.assertEqual(len(l.requests), 1)
                else:
                    self.assertEqual(marker.read_text(), 'x')

    def test_live_effect(self):
        for cut in ['before', 'after', 'cancel']:
            with self.subTest(cut=cut), lab() as l:
                configure(l)
                t = start(l)
                marker = l.home / 'marker'
                cmd = 'printf progress; '
                if cut != 'before':
                    cmd += 'printf x >>marker; '
                cmd += 'for ((i=0;i<500;i++)); do test -f release && break; sleep .02; done; touch ended'
                l.respond = lambda req, send: plan(send, call(0, 'bash', command=cmd), call(1, 'bash', command='printf y >>marker'))
                key = str(uuid.uuid4())
                l.call('submit', id=key, text='cut')
                try:
                    until(lambda: l.last() == 'tool.output')
                    if cut != 'before':
                        until(marker.exists)
                    if cut == 'cancel':
                        self.assertEqual(l.call('cancel', target=key), 'cancelled')
                    else:
                        t.close()
                        os.kill(l.call('hello'), signal.SIGKILL)
                        t = Terminal(l)
                    t.wait('Tool outcome unknown')
                    self.assertEqual(l.last(), 'unknown')
                    self.assertEqual(l.call('submit', text='again'), 'Unresolved tool. Start a new session.')
                    self.assertEqual(len(l.requests), 1)
                    self.assertEqual(marker.read_text() if marker.exists() else '', '' if cut == 'before' else 'x')
                finally:
                    (l.home / 'release').touch()
                    if cut != 'cancel':
                        until((l.home / 'ended').exists)


if __name__ == '__main__':
    unittest.main(argv=['tools'])
