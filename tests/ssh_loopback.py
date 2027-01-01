"""Optional OpenSSH exec smoke test, Linux non-root, temporary keys on loopback."""
import os
import shlex
import socket
import subprocess
import time
import tempfile
from pathlib import Path

from client import BIN, RUNNER, Host, Client, server_command


def key(path):
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', path], check=True)
    return Path(str(path)+'.pub').read_text().strip()


def smoke(host):
    tmp = Path(host.tmp.name)
    host_key = key(tmp/'server')
    key(tmp/'client')
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        port = s.getsockname()[1]
    (tmp/'known').write_text(f'[127.0.0.1]:{port} {host_key}\n')
    forced = shlex.join(['env', 'HOME='+str(tmp), 'SHELL=/bin/sh',
                         'TERMVIAI_SERVER_INSTANCE='+host.instance,
                         'TERMVIAI_SERVER_IDLE_SECONDS=2', *map(str, server_command('bridge'))])
    config = tmp/'sshd.conf'
    config.write_text(f"""ListenAddress 127.0.0.1
Port {port}
HostKey {tmp}/server
PidFile {tmp}/pid
AuthorizedKeysFile {tmp}/client.pub
PasswordAuthentication no
KbdInteractiveAuthentication no
AuthenticationMethods publickey
UsePAM no
DisableForwarding yes
PermitTTY no
ForceCommand {forced}
""")
    sshd = subprocess.Popen(['/usr/sbin/sshd', '-D', '-e', '-f', config])
    try:
        for _ in range(100):
            if (tmp/'pid').exists():
                break
            assert sshd.poll() is None, 'sshd startup failed'
            time.sleep(.02)
        host.command = ['ssh', '-F', '/dev/null', '-T', '-p', str(port),
                        '-o', 'IdentitiesOnly=yes', '-o', 'BatchMode=yes',
                        '-o', 'UserKnownHostsFile='+str(tmp/'known'),
                        '-o', 'StrictHostKeyChecking=yes', '-i', str(tmp/'client'),
                        '127.0.0.1', 'termviai-server bridge']
        first = Client(host)
        sid = first.create()
        first.input(b'stty -echo; session=$$; sleep 1; echo remote-ready\n')
        offset = first.offset
        first.proc.kill()
        first.close()
        time.sleep(1.2)
        second = Client(host)
        assert second.attach(sid, offset, True).startswith(b'J')
        second.until(b'remote-ready\r\n')
        second.input(b'test "$session" = "$$" && echo same-shell\n')
        second.until(b'same-shell\r\n')
        second.end()
        print('PASS: two OpenSSH exec connections, original PTY and shell survived')
    finally:
        sshd.terminate()
        sshd.wait(5)


if __name__ == '__main__':
    if os.geteuid() == 0:
        raise SystemExit('use a non-root account for this test')
    # Keep the ephemeral public key under a user-owned ancestor for StrictModes.
    tempfile.tempdir = str(BIN.parent)
    # An explicit user-mode emulator cannot intercept a guest self-exec.
    with Host(start=bool(RUNNER)) as host:
        smoke(host)
