"""Small protocol v1 driver. All device secrets live in this test process."""
import os
import select
import socket
import struct
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

BIN = Path(os.environ.get('TERMVIAI_TEST_SERVER',
                          Path(__file__).resolve().parents[1] / 'target/release/termviai-server')).resolve()
RUNNER = os.environ.get('TERMVIAI_TEST_RUNNER')


def server_command(mode):
    return ([RUNNER] if RUNNER else []) + [BIN, mode]


class Device:
    def __init__(self):
        self.key = Ed25519PrivateKey.generate()
        self.id = uuid.uuid4().bytes

    def sign(self, hello):
        assert len(hello) == 34 and hello[:2] == b'H\x01'
        sig = self.key.sign(b'TermViAI/device/v1\0' + hello[2:] + self.id)
        return self.id + self.key.public_key().public_bytes_raw() + sig


class Host:
    def __init__(self, limit=32, idle=60, start=True, budget=64):
        self.fixture = tempfile.TemporaryDirectory()
        self.tmp = tempfile.TemporaryDirectory(dir=self.fixture.name)
        # /bin/sh can be Bash. Keep shell history out of the service I/O
        # measurement without changing the production user's history policy.
        shell = Path(self.fixture.name) / 'sh'
        shell.write_text('#!/bin/sh\nexport HISTFILE=/dev/null\nexec /bin/sh "$@"\n')
        shell.chmod(0o700)
        self.instance = uuid.uuid4().hex
        self.env = dict(os.environ, TERMVIAI_SERVER_INSTANCE=self.instance,
                        TERMVIAI_SERVER_SESSIONS=str(limit),
                        TERMVIAI_SERVER_BUDGET_MIB=str(budget),
                        TERMVIAI_SERVER_IDLE_SECONDS=str(idle),
                        HOME=self.tmp.name, SHELL=str(shell))
        self.device = Device()
        self.clients = set()
        self.process = None
        self.command = server_command('bridge')
        if start:
            self.process = subprocess.Popen(server_command('serve'), env=self.env)
            for _ in range(200):
                try:
                    self.connect().close()
                    break
                except ConnectionRefusedError:
                    time.sleep(.01)
            else:
                self.close()
                raise TimeoutError('serve')

    def connect(self):
        sock = socket.socket(socket.AF_UNIX)
        try:
            sock.connect(f'\0termviai-server.{os.geteuid()}.{self.instance}')
        except BaseException:
            sock.close()
            raise
        return sock

    def close(self):
        for client in list(self.clients):
            client.close()
        if self.process:
            self.process.terminate()
            self.process.wait(5)
        self.tmp.cleanup()
        self.fixture.cleanup()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


class Client:
    def __init__(self, host, device=None, direct=False, auth=True):
        self.host = host
        host.clients.add(self)
        self.pid = None
        self.sock = None
        self.offset = 0
        if direct:
            self.sock = host.connect()
            self.reader = self.writer = self.sock.fileno()
        else:
            self.proc = subprocess.Popen(host.command, env=host.env, stdin=subprocess.PIPE,
                                         stdout=subprocess.PIPE, bufsize=0)
            self.pid = self.proc.pid
            self.reader, self.writer = self.proc.stdout.fileno(), self.proc.stdin.fileno()
        self.hello = self.frame()
        if auth:
            self.send(b'A' + (device or host.device).sign(self.hello))
            assert self.frame() == b'KA'

    def close(self):
        self.host.clients.discard(self)
        if self.sock:
            self.sock.close()
        else:
            self.proc.stdin.close()
            self.proc.stdout.close()
            self.proc.wait(5)

    def send(self, data):
        raw = struct.pack('>I', len(data)) + data
        while raw:
            raw = raw[os.write(self.writer, raw):]

    def read(self, n):
        buf = bytearray()
        while len(buf) < n:
            if not select.select([self.reader], [], [], 5)[0]:
                raise TimeoutError('frame')
            part = os.read(self.reader, n - len(buf))
            if not part:
                raise EOFError()
            buf.extend(part)
        return bytes(buf)

    def frame(self):
        size, = struct.unpack('>I', self.read(4))
        assert 1 <= size <= 16384
        frame = self.read(size)
        if frame[:1] == b'O':
            pos, = struct.unpack('>Q', frame[1:9])
            assert self.offset == pos, (self.offset, pos)
            self.offset += size - 9
        if frame[:1] == b'G':
            self.offset, = struct.unpack('>Q', frame[1:])
        return frame

    def expect(self, prefix):
        while True:
            data = self.frame()
            if data.startswith(prefix):
                return data
            assert data[:1] == b'O', data[:80]

    def create(self, sid=None):
        self.sid = sid or uuid.uuid4().bytes
        self.send(b'C' + self.sid + struct.pack('>HH', 40, 120))
        self.expect(b'J')
        self.expect(b'O')  # initial prompt
        return self.sid

    def attach(self, sid, offset=0, takeover=False):
        self.sid = sid
        self.offset = offset
        self.send(b'J' + sid + struct.pack('>QB', offset, takeover))
        return self.frame()

    def input(self, data):
        self.send(b'I' + data)
        self.expect(b'KI')

    def until(self, mark):
        tail = b''
        while mark not in tail:
            tail = (tail + self.expect(b'O')[9:])[-4096:]
        return tail

    def end(self, code=b'T'):
        self.send(code)
        self.expect(b'K' + code)
        self.close()
