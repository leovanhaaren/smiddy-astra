"""Exercise the OpenCode Go profile without a subscription or network access."""
import json
import time
import unittest

from fixture import Terminal, delta, lab, until
from inspector import DOWN, replay
from tools import parts, start
from workspace import LIST


def configure(l, **changes):
    config = dict(model='mimo-v2.6-flash', provider='opencode-go', enabled=True,
                  tools=True, max_tokens=1024)
    (l.home / 'config.json').write_text(json.dumps({**config, **changes}))


def respond(req, send):
    if req['messages'][-1]['content'] == 'What color is in note? Use read.':
        send(dict(choices=[dict(index=0, delta=dict(reasoning='Check note.'))]))
        send(parts(dict(index=0, id='read1', type='function',
                        function=dict(name='read', arguments='{"path":'))))
        send(parts(dict(index=0, function=dict(arguments='"note"}'))))
        send(delta(None, 'tool_calls'))
    else:
        send(delta('It is '))
        send(delta('blue.', 'stop'))
    send('[DONE]')


class OpenCodeGo(unittest.TestCase):
    def test_conversation(self):
        with lab() as l:
            l.go_sessions = []
            configure(l)
            (l.home / 'note').write_text('blue')
            l.respond = respond
            t = start(l)
            begin = time.monotonic()
            t.key('What color is in note? Use read.\r')
            t.wait('It is blue.')
            elapsed = time.monotonic() - begin
            before, after = l.requests
            self.assertEqual(before['model'], 'mimo-v2.6-flash')
            self.assertTrue(before['stream'])
            plan, result = after['messages'][2:]
            self.assertEqual(plan['reasoning_content'], 'Check note.')
            self.assertEqual(plan['tool_calls'][0]['id'], 'read1')
            self.assertEqual((result['role'], result['tool_call_id']), ('tool', 'read1'))
            self.assertEqual(json.loads(result['content'])['output'], 'blue')
            self.assertNotIn(b'Check note.', t.raw)
            size = l.query('select sum(length(cast(body as blob))) from events')[0][0]
            print('read note -> It is blue. %.2f ms to visible answer, %d event body bytes' %
                  (elapsed * 1000, size))
            t.close()
            l.stop()
            self.assertEqual(replay(l, 10)['terminal'], 'complete')
            t = Terminal(l)
            t.wait('It is blue.')
            t.key('Again?\r')
            until(lambda: len(l.requests) == 3 and l.last() == 'complete')
            self.assertEqual(l.requests[2]['messages'][:-1], after['messages'] + [
                dict(role='assistant', content='It is blue.')])
            t.key(LIST + 'n')
            t.wait('Added #2')
            t.key(DOWN + '\r\rdenied\r')
            t.wait('OpenCode Go 403. Check key and plan access.')
            self.assertEqual(l.last(), 'failed')
            t.close()
            l.stop()
            first, step, resumed, other = l.go_sessions
            self.assertRegex(first, r'^[0-9a-f]{64}$')
            self.assertRegex(other, r'^[0-9a-f]{64}$')
            self.assertEqual((step, resumed), (first, first))
            self.assertNotEqual(first, other)
            self.assertEqual(len(l.requests), 4)
            self.assertEqual(l.query("select kind from events where session=2 order by seq"),
                             [('admitted',), ('intent',), ('failed',)])
            for body, in l.query('select body from events'):
                for forbidden in ('fixture-credential', 'fixture-go', first, other):
                    self.assertNotIn(forbidden, body)
            self.assertNotIn(b'fixture-credential', t.raw)
            print('identity stable across read and restart; new session: one 403, no retry')

    def test_profile(self):
        with lab() as l:
            l.go_sessions = []
            configure(l)
            start(l)
            configure(l, model='unsupported')
            self.assertEqual(l.call('submit', text='test'), 'invalid input')
            configure(l, shell_env={'/': ['OPENCODE_API_KEY']})
            self.assertEqual(l.call('submit', text='test'), 'Check shell_env names')
            self.assertFalse(l.requests)


if __name__ == '__main__':
    unittest.main(argv=['opencode-go'])
