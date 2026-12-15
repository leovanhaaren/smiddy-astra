"""Switch mid-stream, revisit an anchored event and keep both drafts."""
import os
import select
import signal
import sys
import unittest
from fixture import Terminal, lab, until
from inspector import OPEN, UP, DOWN, END, replay

LIST = '\x10'
BACK = '\x1b[D'


def settled_grid(t):
    # The footer can survive from an earlier frame while JSON is still arriving.
    t.wait('Ctrl+O back')
    while select.select([t.fd], [], [], .05)[0]:
        data = os.read(t.fd, 65536)
        assert data
        t.stream.feed(data)
    return t.screen.display.copy()


def journey(cols, rows):
    with lab() as l:
        t = Terminal(l, cols, rows)
        t.wait('Ready')
        t.key('hold\r')
        t.wait('Hello café')
        t.key('café' + LIST + 'n')
        t.wait('Added #2')
        t.key(DOWN + '\r\rhold\r')
        # The wide list already previews #1's identical greeting. Do not step
        # past intent until #2 has a committed chunk for the Inspector to select.
        t.wait('Replying  #2 ')
        t.wait('Hello café')
        frame = until(lambda: l.query(
            "select seq from events where session=2 and kind='stream.frame' order by seq limit 1"))
        until(lambda: len(l.requests) == 2)
        assert l.call('submit', text='busy', session=2) == 'busy'
        t.key('typing' + OPEN + '\r\r' + DOWN * 2 + '\r')
        t.wait('Event JSON')
        t.wait(f'Chunk #{frame[0][0]}:0')
        t.wait('Hello café')
        anchor = settled_grid(t)
        t.key(OPEN + ' while switching' + LIST + UP + '\r\r!')
        t.wait('> café!')
        l.release.set()
        t.wait('from first')
        t.wait('1 unread')
        t.key(LIST + '/2\r')
        t.wait('> #2  unread draft')
        t.wait('Ctrl+P back')
        print(cols, rows, ' | '.join(line.strip() for line in t.screen.display if line.strip()))
        t.key(OPEN)
        t.wait('Event JSON')
        restored = settled_grid(t)
        assert restored == anchor, [(a, b) for a, b in zip(anchor, restored) if a != b]
        t.key(END)
        t.wait('complete  following')
        t.key(OPEN + '\r')
        t.wait('Workspace / Detail')
        t.wait('0 unread')
        t.key(OPEN)
        t.wait('complete  following')
        t.key(OPEN + '\r!')
        t.wait('> typing while switching!')
        t.key('\x03denied\r')
        t.wait('Request failed')
        t.wait('1 needs you')
        t.key(LIST + '\x1b')
        t.wait('#2 needs you')
        t.key(UP + '\r\r?')
        t.wait('> café!?')
        t.key('\r')
        until(lambda: len(l.requests) == 4 and l.last() == 'complete')
        assert [m['content'] for m in l.requests[-1]['messages']] == ['first', 'hold', 'Hello café from first', 'café!?']
        assert replay(l, 10)['terminal'] == 'complete'
        until(lambda: l.query('select count(*) from sessions where seen>0') == [(2,)])
        t.close()
        l.stop()
        t = Terminal(l, cols, rows)
        t.wait('1 needs you')
        t.key(LIST + DOWN + '\r')
        t.wait('Request failed')
        t.wait('0 unread  1 needs you')


class Workspace(unittest.TestCase):
    def test_close_with_unread_output(self):
        with lab() as l:
            t = Terminal(l)
            t.wait('Ready')
            t.key(LIST * 256)
            t.close()
            self.assertEqual(t.process.returncode, 0)

    def test_narrow(self):
        journey(80, 24)

    def test_wide(self):
        journey(120, 40)

    def test_history_does_not_follow(self):
        with lab() as l:
            t = Terminal(l)
            t.wait('Ready')
            for i in range(8):
                self.assertEqual(l.call('submit', text=f'message-{i}'), 'accepted')
                until(lambda: l.last() == 'complete')
            t.wait('message-7')
            t.key('\x1b[5~' * 4 + 'pinned')
            t.wait('> pinned')
            t.wait('message-0')
            page = t.screen.display[1:-2]
            self.assertEqual(l.call('submit', text='newer'), 'accepted')
            t.wait('1 unread')
            self.assertEqual(page, t.screen.display[1:-2])
            t.key(LIST + OPEN)
            t.wait('Turn #1:0')
            t.key(OPEN + LIST + '!')
            t.wait('> pinned!')
            self.assertEqual(page, t.screen.display[1:-2])
            t.key(END)
            t.wait('newer')
            t.wait('0 unread')

    def test_wide_history_keeps_wrap_grid(self):
        with lab() as l:
            t = Terminal(l, 120, 40)
            t.wait('Ready')
            lines = '\n'.join(f'{i:03d} ' + 'x' * 100 for i in range(60))
            self.assertEqual(l.call('submit', text=lines), 'accepted')
            t.wait('from first')
            t.key(LIST + '\r\x1b[5~')
            t.wait('history')
            t.wait('Enter chat')
            top = t.screen.display[1][32:].strip()
            self.assertTrue(top)
            t.key('\rtyped')
            t.wait('> typed')
            self.assertEqual(t.screen.display[1].strip(), top)

    def test_recover_both(self):
        with lab() as l:
            t = Terminal(l)
            t.wait('Ready')
            t.key(LIST + 'n')
            t.wait('Added #2')
            for session in (1, 2):
                self.assertEqual(l.call('submit', text='hold', session=session), 'accepted')
            until(lambda: l.query("select count(distinct session) from events where kind='stream.frame'") == [(2,)])
            t.close()
            os.kill(l.call('hello'), signal.SIGKILL)
            t = Terminal(l)
            t.wait('2 needs you')
            self.assertEqual(len(l.requests), 2)
            l.release.set()
            t.key(LIST + DOWN + '\r\r\x12')
            t.wait('from first')
            t.wait('1 needs you')
            self.assertEqual(len(l.requests), 3)
            self.assertEqual(l.query("select session from events where kind='complete'"), [(2,)])


if __name__ == '__main__':
    unittest.main(argv=[sys.argv[0], '-v', *sys.argv[2:]])
