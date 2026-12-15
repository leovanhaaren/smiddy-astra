"""Exercise the real daemon and terminal with an isolated, stateful print CLI."""
import json
import os
import signal
import sys
import time
import unittest
import uuid

from fixture import Terminal, lab, until
from tools import start

CLI = r'''
from pathlib import Path
import json, os, sys, time

args = sys.argv[1:]
assert set(os.environ) <= {'PATH', 'HOME', 'DISABLE_AUTOUPDATER', 'LC_CTYPE', '__CF_USER_TEXT_ENCODING'}
assert Path.cwd() == Path.home()
mode = Path('mode').read_text()
if args == ['--version']:
    print('wrong' if mode == 'version' else '2.1.341 (Claude Code)')
    sys.exit()
if args == ['auth', 'status', '--json']:
    print(json.dumps(dict(loggedIn=True, authMethod='apiKey' if mode=='key' else 'claude.ai',
                          subscriptionType='max', apiProvider='firstParty', email='private-marker')))
    sys.exit()
assert args[:-2] == ['-p', '--model', 'haiku', '--verbose', '--output-format', 'stream-json',
                     '--include-partial-messages', '--permission-mode', 'dontAsk',
                     '--strict-mcp-config', '--mcp-config', '{"mcpServers":{}}', '--settings',
                     '{"disableAllHooks":true}']
flag, sid = args[-2:]
prompt = sys.stdin.read()
with open('calls', 'a') as log:
    print(json.dumps([flag, sid, prompt]), file=log)

def emit(kind, **kw):
    print(json.dumps(dict(type=kind, session_id=sid, **kw)), flush=True)

def block(role, **kw):
    emit(role, message=dict(content=[kw]))

if mode == 'foreign':
    sid = 'different'
emit('system', subtype='init', permissionMode='dontAsk', mcp_servers=[], model='haiku')
history = Path(sid)
denials = []
if flag == '--session-id':
    assert not history.exists()
    denied = mode == 'deny'
    tool = 'Write' if denied else 'Read'
    emit('stream_event', event=dict(type='content_block_delta', delta=dict(type='input_json_delta', partial_json='{}')))
    block('assistant', type='tool_use', name=tool, id='read1', input=dict(file_path='note'))
    if mode == 'hold':
        while Path('mode').exists() and Path('mode').read_text() == 'hold':
            time.sleep(.02)
        sys.exit()
    text = 'Blocked.' if denied else Path('note').read_text()
    if denied:
        denials.append(dict(tool_use_id='read1', tool_name=tool))
    block('user', type='tool_result', tool_use_id='other' if mode=='wrong' else 'read1', content=text, is_error=denied)
    history.write_text(text)
else:
    assert flag == '--resume'
    if not history.exists():
        emit('result', subtype='error_during_execution', is_error=True)
        sys.exit(1)
    text = 'Recall: ' + history.read_text()
if mode != 'whole':
    for chunk in (text[:2], text[2:]):
        emit('stream_event', event=dict(type='content_block_delta', delta=dict(type='text_delta', text=chunk)))
if mode == 'multi':
    emit('assistant', message=dict(content=[dict(type='text', text=s) for s in (text[:2], text[2:])]))
else:
    block('assistant', type='text', text=text)
emit('rate_limit_event', rate_limit_info=dict(isUsingOverage=mode=='overage'))
if mode != 'eof':
    emit('result', subtype='success', is_error=False, result=text, permission_denials=denials,
         usage=dict(output_tokens=9), total_cost_usd=0.01)
'''


def setup(l, mode='ok', **changes):
    exe = l.home / 'claude'
    exe.write_text(f'#!{sys.executable}\n' + CLI)
    exe.chmod(0o700)
    (l.home / 'note').write_text('orchid')
    (l.home / 'mode').write_text(mode)
    home = str(l.home.resolve())
    l.env = dict(TERM='xterm-256color', HOME=home, SMIDDY_HOME=home,
                 ANTHROPIC_API_KEY='fake-key', CLAUDE_CODE_USE_BEDROCK='1',
                 CLAUDE_CODE_OAUTH_TOKEN='fake-token', ANTHROPIC_BASE_URL='https://invalid')
    policy = dict(executable=str(exe), workspace=home, home=home, billing='subscription-overage-possible')
    config = dict(model='haiku', provider='claude', enabled=True, max_tokens=1024, claude={**policy, **changes})
    (l.home / 'config.json').write_text(json.dumps(config))


def events(l, kind):
    return [json.loads(body) for body, in l.query(f"select body from events where kind='{kind}' order by seq")]


class Claude(unittest.TestCase):
    def test_resume(self):
        with lab() as l:
            setup(l)
            t = start(l)
            for i, (prompt, answer) in enumerate([('Read note.', 'orchid'), ('What was it?', 'Recall: orchid')]):
                before = time.monotonic()
                t.key(prompt + '\r')
                t.wait(answer)
                elapsed = time.monotonic() - before
                until(lambda: l.last() == 'complete')
                self.assertEqual('\n'.join(t.screen.display).count(answer), 1)
                size = l.query('select sum(length(cast(body as blob))) from events')[0][0]
                print(f'{prompt} -> {answer}; {elapsed*1000:.1f} ms to visible answer; {size} cumulative event bytes')
                t.close()
                l.stop()
                if not i:
                    (l.home / 'note').unlink()
                    t = Terminal(l)
                    t.wait('orchid')
            first, second = map(json.loads, (l.home / 'calls').read_text().splitlines())
            sid = str(uuid.UUID(first[1]))
            self.assertEqual(first, ['--session-id', sid, 'Read note.'])
            self.assertEqual(second, ['--resume', sid, 'What was it?'])
            self.assertEqual(events(l, 'claude.use')[0]['id'], events(l, 'claude.output')[0]['tool_use_id'])
            self.assertEqual(events(l, 'claude.result')[1]['usage']['output_tokens'], 9)
            self.assertEqual([x['text'] for x in events(l, 'claude.frame')], ['or', 'chid', 'Re', 'call: orchid'])
            self.assertFalse(l.query("select seq from events where kind like 'tool.%' or kind in ('plan','intent') or body like '%private-marker%'"))
            (l.home / sid).unlink()
            t = Terminal(l)
            t.wait('Recall: orchid')
            t.key('Again\r')
            t.wait('Claude history unavailable')
            self.assertEqual(l.last(), 'unknown')
            self.assertNotEqual(l.call('submit', text='retry'), 'accepted')
            self.assertEqual(len((l.home / 'calls').read_text().splitlines()), 3)

    def test_outcomes(self):
        for mode, terminal in [('version','failed'), ('key','failed'), ('foreign','unknown'),
                               ('wrong','unknown'), ('eof','unknown'), ('overage','unknown'),
                               ('deny','complete'), ('whole','complete'), ('multi','complete')]:
            with self.subTest(mode=mode), lab() as l:
                setup(l, mode)
                t = start(l)
                self.assertEqual(l.call('submit', text='Read note.'), 'accepted')
                until(lambda: l.last() == terminal)
                if terminal == 'failed':
                    self.assertFalse((l.home / 'calls').exists())
                if mode == 'deny':
                    t.wait('Claude denied a tool request.')
                    self.assertTrue(events(l, 'claude.output')[0]['is_error'])
                if mode == 'overage':
                    t.wait('Claude reports overage.')
                if mode in ('whole', 'multi'):
                    t.wait('orchid')
                    self.assertEqual(events(l, 'complete')[0]['text'], 'orchid')

    def test_guards(self):
        with lab() as l:
            setup(l, billing='unlimited')
            start(l)
            self.assertEqual(l.call('submit', text='read'), 'Check Claude trust and billing')
            setup(l, workspace='/')
            self.assertEqual(l.call('submit', text='read'), 'Check Claude trust and billing')
            setup(l)
            settings = l.home / '.claude/settings.json'
            settings.parent.mkdir()
            settings.write_text('{"hooks":{}}')
            self.assertEqual(l.call('submit', text='read'), 'accepted')
            until(lambda: l.last() == 'failed')
            settings.write_text('{}')
            (l.home / '.mcp.json').write_text('{}')
            self.assertEqual(l.call('submit', text='read'), 'accepted')
            until(lambda: l.last() == 'failed')
            self.assertFalse((l.home / 'calls').exists())
            (l.home / '.mcp.json').unlink()
            self.assertEqual(l.call('submit', text='read'), 'accepted')
            until(lambda: l.last() == 'complete')

    def test_interruption(self):
        for crash in (True, False):
            with self.subTest(crash=crash), lab() as l:
                setup(l, 'hold')
                t = start(l)
                target = str(uuid.uuid4())
                self.assertEqual(l.call('submit', id=target, text='read'), 'accepted')
                until(lambda: l.last() == 'claude.use')
                self.assertEqual(l.call('submit', text='again'), 'busy')
                if crash:
                    t.close()
                    os.kill(l.call('hello'), signal.SIGKILL)
                    (l.home / 'mode').write_text('done')
                    Terminal(l).wait('Tool outcome unknown')
                else:
                    self.assertEqual(l.call('cancel', target=target), 'cancelled')
                self.assertEqual(l.last(), 'unknown')
                self.assertNotEqual(l.call('retry', target=target), 'accepted')
                self.assertEqual(len((l.home / 'calls').read_text().splitlines()), 1)


if __name__ == '__main__':
    unittest.main(argv=['claude'])
