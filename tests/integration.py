import concurrent.futures
import os
import struct
import resource
import subprocess
import time
import unittest
import uuid

from client import RUNNER, Client, Device, Host, server_command


class Sessions(unittest.TestCase):
    def test_auth(self):
        with Host() as host:
            a = Client(host, auth=False)
            proof = host.device.sign(a.hello)
            a.send(b'A'+proof)
            self.assertEqual(a.frame(), b'KA')
            b = Client(host, auth=False)
            b.send(b'A'+proof)
            self.assertEqual(b.frame(), b'EAUTH')
            sid = a.create()
            other = Client(host, Device())
            other.send(b'L')
            self.assertEqual(other.frame(), b'L')
            self.assertEqual(other.attach(sid, takeover=True), b'ENOT_FOUND')
            self.assertEqual(other.attach(uuid.uuid4().bytes), b'ENOT_FOUND')
            a.end()

    def test_multiple_and_quota(self):
        with Host(limit=3) as host:
            sessions = []
            for i in range(3):
                c = Client(host)
                sid = c.create()
                c.input(f"stty -echo; v={i}; echo ready-$$\n".encode())
                c.until(b'ready-')
                c.end(b'D')
                sessions.append(sid)
            c = Client(host)
            c.send(b'C'+sessions[0]+struct.pack('>HH', 20, 80))
            self.assertEqual(c.frame(), b'EEXISTS')
            c.send(b'C'+uuid.uuid4().bytes+struct.pack('>HH', 20, 80))
            self.assertEqual(c.frame(), b'ELIMIT')
            c.send(b'L')
            self.assertEqual(len(c.frame()), 1+3*25)
            for i in (2, 0, 1):
                d = Client(host)
                self.assertEqual(d.attach(sessions[i])[:1], b'J')
                d.send(b'R'+struct.pack('>HH', 33, 99))
                d.expect(b'KR')
                d.input(b'echo "$v"; stty size\n')
                self.assertIn(f"{i}\r\n33 99".encode(), d.until(b'33 99'))
                d.end()
            c.send(b'L')
            self.assertEqual(c.frame(), b'L')

    def test_abrupt_disconnect_and_takeover(self):
        with Host() as host:
            a = Client(host)
            sid = a.create()
            a.input(b'stty -echo; sleep .15; echo reconnect-ok\n')
            pos = a.offset
            a.close()
            b = Client(host)
            self.assertEqual(b.attach(sid, pos, True)[:1], b'J')
            b.until(b'reconnect-ok\r\n')
            c = Client(host)
            self.assertEqual(c.attach(sid), b'EBUSY')
            self.assertEqual(c.attach(sid, b.offset, True)[:1], b'J')
            b.close()
            c.input(b'echo alive\n')
            c.until(b'alive\r\n')
            c.input(b'exit\n')
            c.expect(b'X')
            self.assertEqual(Client(host).attach(sid), b'ENOT_FOUND')

    def test_gap_and_slow_reader(self):
        with Host() as host:
            a = Client(host)
            sid = a.create()
            a.input(b'head -c 4194304 /dev/zero; echo fin\n')
            other = Client(host)
            other.create()
            other.input(b'echo ok\n')
            other.until(b'ok\r\n')
            other.end()
            b = Client(host)
            for _ in range(200):
                b.send(b'L')
                if int.from_bytes(b.frame()[-8:], 'big') >= 4194304:
                    break
                time.sleep(.01)
            else:
                self.fail('slow reader stalled PTY')
            self.assertEqual(b.attach(sid, 0, True)[:1], b'J')
            b.expect(b'G')
            b.input(b'echo recovered\n')
            b.until(b'recovered\r\n')
            b.end()

    def test_bad_length_and_split_header(self):
        with Host() as host:
            a = Client(host, direct=True)
            os.write(a.writer, b'\xff'*4)
            with self.assertRaises(EOFError):
                a.frame()
            b = Client(host, direct=True)
            for part in [b'\0', b'\0\0', b'\x01', b'L']:
                os.write(b.writer, part)
                time.sleep(.01)
            self.assertEqual(b.frame(), b'L')

    def test_budget_and_expired_offsets(self):
        with Host(budget=16) as host:
            a, b, c = (Client(host) for _ in range(3))
            sid = a.create()
            b.create()
            a.end(b'D')
            c.send(b'C' + uuid.uuid4().bytes + struct.pack('>HH', 24, 80))
            self.assertEqual(c.frame(), b'ELIMIT')
            self.assertEqual(c.attach(sid, 2**64-1)[:1], b'J')
            c.expect(b'G')
            c.end()
            d = Client(host)
            d.create()
            d.end()
            b.end()

    def test_singleton_and_idle(self):
        with Host(idle=1) as host:
            second = subprocess.run(server_command('serve'), env=host.env, capture_output=True)
            self.assertNotEqual(second.returncode, 0)
            a = Client(host)
            sid = a.create()
            a.end(b'D')
            time.sleep(1.2)
            self.assertIsNone(host.process.poll())
            b = Client(host)
            self.assertEqual(b.attach(sid)[:1], b'J')
            b.end()
            self.assertEqual(host.process.wait(3), 0)

    def test_no_disk_and_readonly_home(self):
        with Host() as host:
            # Test processes only. A write to a regular file would trigger
            # SIGXFSZ or fail. Do not fill the real filesystem.
            os.chmod(host.tmp.name, 0o500)
            try:
                resource.prlimit(host.process.pid, resource.RLIMIT_FSIZE, (0, 0))
                a = Client(host)
                resource.prlimit(a.pid, resource.RLIMIT_FSIZE, (0, 0))
                sid = a.create()
                a.input(b"stty -echo; echo initial-ok\n")
                a.until(b"initial-ok\r\n")
                a.end(b'D')
                b = Client(host)
                resource.prlimit(b.pid, resource.RLIMIT_FSIZE, (0, 0))
                self.assertEqual(b.attach(sid, a.offset)[:1], b'J')
                b.input(b'echo resumed\n')
                b.until(b'resumed\r\n')
                b.end()
                self.assertEqual(os.listdir(host.tmp.name), [])
            finally:
                os.chmod(host.tmp.name, 0o700)

    def test_input_queue_backpressure(self):
        with Host() as host:
            c = Client(host)
            c.create()
            c.input(b"stty raw -echo; echo blocked; sleep 3\n")
            c.until(b'blocked\n')
            for _ in range(12):
                c.send(b'I' + b'x'*16000)
                response = c.frame()
                if response == b'EINPUT_FULL':
                    break
                self.assertEqual(response, b'KI')
            else:
                self.fail('expected a bounded input queue')
            c.end()

    @unittest.skipIf(RUNNER, 'self-exec requires a native host or binfmt_misc')
    def test_autostart(self):
        with Host(idle=1, start=False) as host:
            with concurrent.futures.ThreadPoolExecutor(6) as pool:
                clients = list(pool.map(lambda _: Client(host), range(6)))
            for c in clients:
                c.create()
            observer = Client(host)
            observer.send(b'L')
            self.assertEqual(len(observer.frame()), 1+6*25)
            for c in clients:
                c.end()
            observer.close()
            time.sleep(1.3)
            with self.assertRaises(ConnectionRefusedError):
                host.connect()


if __name__ == '__main__':
    unittest.main(verbosity=2)
