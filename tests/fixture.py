"""Local TLS peer and real terminal driver. Run with Python 3.11+ and OpenSSL 3."""
import contextlib
import errno
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import select
import socket
import sqlite3
import ssl
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import uuid

import pyte

BIN = Path(sys.argv[1]).resolve()
clock = time.monotonic_ns


def until(fn, timeout=6):
    start = clock()
    while not (value := fn()):
        if clock() - start > timeout * 1e9:
            raise TimeoutError(fn)
        time.sleep(.005)
    return value


def delta(text=None, finish=None):
    return {'choices': [{'index': 0, 'delta': {'content': text}, 'finish_reason': finish}]}


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        lab = self.server.lab
        if hasattr(lab, 'go_sessions'):
            assert self.path == '/inference/go/openai/v1/chat/completions'
            assert self.headers['Authorization'] == 'Bearer fixture-go'
            assert self.headers['User-Agent'].startswith('smiddy/')
            lab.go_sessions.append(self.headers['x-opencode-session'])
        elif getattr(lab, 'explabs', False):
            assert self.path == '/v1/chat/completions'
            assert self.headers['Authorization'] == 'Bearer fixture-explabs'
        else:
            assert self.path == '/api/v1/chat/completions'
            assert self.headers['Authorization'] == 'Bearer fixture-credential'
        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if not hasattr(lab, 'go_sessions'):
            assert 'x-opencode-session' not in self.headers
        lab.requests.append(req)
        mode = req['messages'][-1]['content']
        if mode == 'denied':
            self.send_error(403, 'fixture-credential')
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()

        def send(value):
            data = json.dumps(value, ensure_ascii=False).encode() if value != '[DONE]' else b'[DONE]'
            self.wfile.write(b'data: ' + data + b'\r\n\r\n')

        try:
            self.wfile.write(b': connected\n\n')
            lab.data = clock()
            if hasattr(lab, 'respond'):
                return lab.respond(req, send)
            if mode.startswith('capacity:') and hasattr(lab, 'produce'):
                lab.produce(mode, send)
            elif mode == 'secret':
                send(delta('fixture-'))
                send(delta('credential'))
            elif mode == 'long':
                for _ in range(100):
                    send(delta('0123456789abcdef' * 256))
            elif mode == 'bench':
                for i in range(1000):
                    send(delta('Fragment' if not i else '12345678'))
                    time.sleep(.002)
            else:
                raw = json.dumps(delta('Hello café'), ensure_ascii=False).replace('{', '{\ndata: ', 1).encode()
                first, second = raw.split(b'\xc3')
                self.wfile.write(b'data: ' + first + b'\xc3')
                time.sleep(.002)
                self.wfile.write(second + b'\n\n')
            if mode == 'hold':
                lab.release.wait(15)
            if lab.interactive:
                time.sleep(2)
            if mode == 'control':
                send(delta('\x1b]52;c;forbidden\x07'))
            if mode == 'error':
                send({'error': {'message': 'fixture-credential'}})
            send(delta(' from ' + req['messages'][0]['content'].strip()))
            if mode != 'missing':
                send(delta('', 'stop'))
                send(delta(None, 'stop'))
            send({'choices': [], 'usage': {'total_tokens': 17}})
            if mode != 'eof':
                send('[DONE]')
        except (BrokenPipeError, ConnectionResetError, ssl.SSLError):
            pass


class Terminal:
    def __init__(self, lab, cols=80, rows=24):
        self.fd, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
        self.screen = pyte.Screen(cols, rows)
        self.stream = pyte.ByteStream(self.screen)
        self.raw = bytearray()
        self.start = clock()
        self.process = subprocess.Popen([BIN], stdin=slave, stdout=slave, stderr=slave,
                                        env=lab.env, cwd=lab.home, start_new_session=True)
        lab.clients.append(self)
        os.close(slave)

    def key(self, data):
        os.write(self.fd, data.encode())

    def wait(self, needle):
        if needle in '\n'.join(self.screen.display):
            return clock()
        end = clock() + 8e9
        while True:
            if clock() > end or not select.select([self.fd], [], [], 8)[0]:
                raise TimeoutError(needle, self.screen.display)
            data = os.read(self.fd, 65536)
            assert data, self.raw[-200:]
            self.raw.extend(data)
            self.stream.feed(data)
            if needle in '\n'.join(self.screen.display):
                return clock()

    def close(self):
        if self.process.poll() is None:
            self.key('\x11')
            # Drain unread draws so a full PTY cannot block the writer before Ctrl+Q.
            def exited():
                if self.process.poll() is not None:
                    return True
                if select.select([self.fd], [], [], .01)[0]:
                    try:
                        os.read(self.fd, 65536)
                    except OSError as exc:
                        if exc.errno != errno.EIO:  # Linux closes the slave with EIO.
                            raise
                return False

            try:
                until(exited, 3)
                assert self.process.returncode == 0
            except TimeoutError:
                self.process.kill()
                self.process.wait()
                raise
        if self.fd >= 0:
            os.close(self.fd)
            self.fd = -1


class Lab:
    def __init__(self, home):
        self.home = home
        self.requests = []
        self.clients = []
        self.release = threading.Event()
        self.interactive = False
        self.sock = str(home / 'agent.sock')
        self.db = home / 'events.db'
        (home / 'prompts').mkdir()
        self.prompt = home / 'prompts/system.md'
        self.prompt.write_text('first')
        (home / 'config.json').write_text(json.dumps(dict(model='fixture', enabled=True, max_tokens=1024)))
        subprocess.run(['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
                        '-nodes', '-days', '1', '-subj', '/CN=localhost', '-addext', 'subjectAltName=IP:127.0.0.1',
                        '-addext', 'basicConstraints=critical,CA:false', '-keyout', 'key.pem', '-out', 'loopback.pem'],
                       cwd=home, check=True, stderr=subprocess.DEVNULL)
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(home / 'loopback.pem', home / 'key.pem')
        self.server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.server.lab = self
        self.server.socket = ctx.wrap_socket(self.server.socket, server_side=True)
        threading.Thread(target=self.server.serve_forever, args=(.02,), daemon=True).start()
        self.env = dict(TERM='xterm-256color', SMIDDY_HOME=str(home),
                        SMIDDY_LOOPBACK_PORT=str(self.server.server_port))

    def call(self, op='status', lose=False, **kw):
        if op in ('status', 'submit', 'retry'):
            kw.setdefault('id', str(uuid.uuid4()))
        if op == 'submit':
            kw['workspace'] = str(self.home)
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(4)
            s.connect(self.sock)
            with s.makefile('rb') as f:
                hello = json.loads(f.readline())
                assert hello['protocol'] == 1
                if op == 'hello':
                    return hello['pid']
                s.sendall(json.dumps(dict(protocol=1, command=dict(op=op, **kw))).encode() + b'\n')
                if not lose:
                    return json.loads(f.readline())['status']

    def query(self, sql):
        with contextlib.closing(sqlite3.connect(self.db)) as db:
            return db.execute(sql).fetchall()

    def last(self):
        return self.query('SELECT kind FROM events ORDER BY seq DESC LIMIT 1')[0][0]

    def stop(self):
        if Path(self.sock).is_socket():
            try:
                self.call('stop')
            except ConnectionRefusedError:
                return
            until(lambda: not Path(self.sock).exists())


@contextlib.contextmanager
def lab():
    with tempfile.TemporaryDirectory(dir='/tmp', prefix='sm-') as name:
        l = Lab(Path(name))
        try:
            yield l
        finally:
            l.release.set()
            for client in l.clients:
                client.close()
            l.stop()
            l.server.shutdown()
            l.server.server_close()


if __name__ == '__main__':
    with lab() as l:
        l.interactive = True
        for i in range(3):
            if i == 1:
                l.prompt.write_text('second')
            subprocess.run([BIN], env=l.env, cwd=l.home, check=True)
