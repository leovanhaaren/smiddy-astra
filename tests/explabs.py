"""Exercise the explabs policy over local TLS with a disposable profile."""
import json
import time
import unittest

from fixture import Terminal, delta, lab, until
from inspector import replay
from tools import parts, start


def configure(l):
    l.explabs = True
    config = dict(model='mimo-v2.6-flash', provider='explabs', enabled=True,
                  tools=True, max_tokens=1024)
    (l.home / 'config.json').write_text(json.dumps(config))
    return config


def reason(text):
    return dict(choices=[dict(index=0, delta=dict(reasoning_content=text))])


def respond(req, send):
    if req['messages'][-1]['content'] == 'What color is in note? Use read.':
        send(reason('Look '))
        send(reason('inside.'))
        for fragment in ['', '', '{"path":', '"', 'no', 'te', '"}']:
            send(parts(dict(index=0, function=dict(arguments=fragment))))
        send(parts(dict(index=0, id='read1', type='function', function=dict(name='read'))))
        send(delta(None, 'tool_calls'))
    else:
        send(reason('Checked.'))
        send(delta('It is '))
        send(delta('blue.', 'stop'))
    send('[DONE]')


class Explabs(unittest.TestCase):
    def test_read(self):
        with lab() as l:
            configure(l)
            (l.home / 'note').write_text('blue')
            l.respond = respond
            t = start(l)
            begin = time.monotonic()
            t.key('What color is in note? Use read.\r')
            t.wait('It is blue.')
            until(lambda: l.last() == 'complete')
            elapsed = time.monotonic() - begin
            before, after = l.requests
            for req in l.requests:
                self.assertEqual(req['model'], 'mimo-v2.6-flash')
                self.assertTrue(req['stream'])
                self.assertNotIn('stream_options', req)
            self.assertEqual(before['tools'], after['tools'])
            plan, result = after['messages'][2:]
            self.assertEqual(plan, dict(role='assistant', content='', reasoning_content='Look inside.',
                                       tool_calls=[dict(id='read1', type='function', function=dict(
                                           name='read', arguments='{"path":"note"}'))]))
            self.assertEqual((result['role'], result['tool_call_id']), ('tool', 'read1'))
            self.assertEqual(json.loads(result['content'])['output'], 'blue')
            frames = [item for body, in l.query("select body from events where kind='stream.frame' order by seq")
                      for item in json.loads(body)]
            self.assertFalse(any('usage' in f for f in frames))
            self.assertEqual([f['reasoning'] for f in frames if 'reasoning' in f], ['Look ', 'inside.', 'Checked.'])
            self.assertNotIn(b'Look', t.raw)
            self.assertNotIn(b'Checked', t.raw)
            size = l.query('select sum(length(cast(body as blob))) from events')[0][0]
            print('read note -> It is blue. %.2f ms, %d fragments, %d event body bytes, usage unknown' %
                  (elapsed * 1000, len(frames), size))
            t.close()
            l.stop()
            self.assertEqual(replay(l, 10)['terminal'], 'complete')
            t = Terminal(l)
            t.wait('It is blue.')
            t.key('Again?\r')
            t.wait('Again?')
            until(lambda: len(l.requests) == 3 and l.last() == 'complete')
            self.assertEqual(l.requests[2]['messages'][:-1], after['messages'] + [
                dict(role='assistant', content='It is blue.', reasoning_content='Checked.')])
            self.assertEqual(l.query("select count(*) from events where kind='tool.intent'"), [(1,)])
            self.assertEqual(l.query("select count(*) from events where body like '%fixture-explabs%'"), [(0,)])

    def test_split_secret(self):
        with lab() as l:
            configure(l)
            l.respond = lambda req, send: (send(reason('fixture-')), send(reason('explabs')),
                                            send(delta('unsafe', 'stop')), send('[DONE]'))
            t = start(l)
            t.key('Test masking\r')
            t.wait('Request failed')
            self.assertEqual(l.last(), 'failed')
            self.assertEqual(len(l.requests), 1)
            for body, in l.query('select body from events'):
                self.assertNotIn('fixture-', body)
            self.assertNotIn(b'unsafe', t.raw)

    def test_switch_and_key(self):
        with lab() as l:
            config = configure(l)
            t = start(l)
            path = l.home / 'config.json'
            path.write_text(json.dumps(dict(config, shell_env={'/': ['EXPLABS_API_KEY']})))
            self.assertEqual(l.call('submit', text='test'), 'Check shell_env names')
            configure(l)
            l.respond = respond
            t.key('Hello\r')
            t.wait('It is blue.')
            until(lambda: l.last() == 'complete')
            path.write_text(json.dumps(dict(config, provider='openrouter')))
            for restart in [False, True]:
                if restart:
                    t.close()
                    l.stop()
                    l.explabs = False
                    t = Terminal(l)
                    t.wait('It is blue.')
                self.assertEqual(l.call('submit', text='test'), 'unsafe input or route changed')
            self.assertEqual(len(l.requests), 1)


if __name__ == '__main__':
    unittest.main(argv=['explabs'])
