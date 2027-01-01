"""Linux component benchmark. Excludes client, sshd, shells and workload children."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import time
from pathlib import Path
from client import RUNNER, Client, Host

MiB = 1024**2


def values(path):
    return {line.split(':')[0]: int(line.split()[1]) for line in path.read_text().splitlines()
            if ':' in line and line.split(':')[0] in
            ('Pss', 'Rss', 'Threads', 'VmHWM', 'write_bytes')}


def sample(host):
    # schedstat is per thread. Both serve and bridge are single threaded.
    ids = [host.process.pid] + [c.pid for c in host.clients if c.pid]
    totals = dict(pss=0, rss=0, cpu=0, fds=0, threads=0, disk=0)
    for pid in ids:
        path = Path(f'/proc/{pid}')
        mem = values(path/'smaps_rollup')
        status = values(path/'status')
        totals['pss'] += mem['Pss']
        totals['rss'] += mem['Rss']
        totals['disk'] += values(path/'io')['write_bytes']
        totals['cpu'] += int((path/'schedstat').read_text().split()[0])
        totals['fds'] += len(list((path/'fd').iterdir()))
        totals['threads'] += status['Threads']
        assert status['Threads'] == 1
        if pid == host.process.pid:
            totals.update(daemon_pss=mem['Pss'], daemon_hwm=status['VmHWM'])
    totals['files'] = sum(p.stat().st_size for p in Path(host.tmp.name).rglob('*') if p.is_file())
    totals['time'] = time.monotonic()
    return totals


def report(n, phase, before, after, **extra):
    elapsed = after['time'] - before['time']
    cpu = (after['cpu'] - before['cpu']) / 1e9
    print(json.dumps(dict(n=n, phase=phase, seconds=round(elapsed, 3),
                          cpu_pct=round(cpu/elapsed*100, 3),
                          disk_delta=after['disk']-before['disk'],
                          **{k:v for k,v in after.items() if k not in ('time','cpu')},
                          **extra)), flush=True)
    assert after['disk'] == after['files'] == 0, 'unexpected disk writes'
    assert after['pss'] < 64*1024, 'memory target exceeded'


def load(host, n, size, seconds):
    clients = []
    for _ in range(n):
        c = Client(host)
        c.create()
        c.input(b'stty -echo; echo init-ok\n')
        c.until(b'init-ok\r\n')
        clients.append(c)
    time.sleep(.15)
    a = sample(host)
    time.sleep(seconds)
    b = sample(host)
    report(n, 'idle', a, b)
    # A person typing in one pane, with the rest left open.
    for _ in range(round(10*seconds)):
        deadline = time.monotonic()+.1
        clients[0].input(b'echo tick\n')
        clients[0].until(b'tick\r\n')
        time.sleep(max(0, deadline-time.monotonic()))
    c = sample(host)
    report(n, 'one_active', b, c)
    b = c
    # Ten input round trips per second per active terminal.
    for _ in range(round(10*seconds)):
        deadline = time.monotonic()+.1
        for c in clients:
            c.input(b'echo tick\n')
        for c in clients:
            c.until(b'tick\r\n')
        time.sleep(max(0, deadline-time.monotonic()))
    report(n, 'interactive', b, sample(host))
    command = f'head -c {size} /dev/zero; echo done\n'.encode()
    # Do not consume ANY frames while the producing processes run.
    probe = Client(host, direct=True)
    probe.send(b'L')
    records = probe.frame()[1:]
    expected = {records[i:i+16]: int.from_bytes(records[i+17:i+25],'big') + size
                for i in range(0,len(records),25)}
    a = sample(host)
    for c in clients:
        c.input(command)
    while True:
        time.sleep(.01)
        probe.send(b'L')
        records = probe.frame()[1:]
        assert len(records) == 25*n
        if all(int.from_bytes(records[i+17:i+25],'big')>=expected[records[i:i+16]]
               for i in range(0,len(records),25)):
            break
        assert time.monotonic()-a['time'] < 60, 'PTY stalled'
    report(n,'slow_reader',a,sample(host),MiB=n*size/MiB)
    probe.close()
    for c in clients:
        c.close()
    time.sleep(.1)
    a = sample(host)
    time.sleep(.5)
    report(n,'detached',a,sample(host))
    # Pace active producers. An unthrottled flood is covered by slow_reader.
    live = []
    for c in clients:
        d = Client(host)
        assert d.attach(c.sid, 2**64-1, True)[:1] == b'J'
        d.expect(b'G')
        live.append(d)
    a = sample(host)
    def read_stream(d):
        d.input(f"""python3 -c 'import os,time
for i in range({size//8192}):
 os.write(1,bytes(8192));time.sleep(.0078125)'; echo done\n""".encode())
        d.until(b'done\r\n')

    with ThreadPoolExecutor(n) as pool:
        list(pool.map(read_stream, live))
    report(n,'stream',a,sample(host),MiB=n*size/MiB)
    for d in live:
        d.end()


def churn(count):
    with Host() as host:
        c = Client(host)
        sid = c.create()
        offset = c.offset
        c.end(b'D')
        time.sleep(.1)
        a = sample(host)
        for i in range(1,count+1):
            c = Client(host)
            assert c.attach(sid, offset)[:1] == b'J'
            c.end(b'D')
            if i in (1,100,1000,count):
                time.sleep(.05)
                b = sample(host)
                report(1,'churn_daemon_only',a,b,cycles=i)
                assert a['fds'] == b['fds'] and a['threads'] == b['threads']
        assert b['pss'] <= a['pss'] + 1024
        c = Client(host)
        assert c.attach(sid, offset)[:1] == b'J'
        c.end()


def soak(seconds):
    # Each independent producer emits about 1 MiB/s. No log files.
    with Host() as host:
        sessions = []
        for _ in range(4):
            c = Client(host)
            sessions.append(c.create())
            c.input(f"""python3 -c 'import os,time
for i in range({(seconds+30)*64}):
 os.write(1,bytes(16384));time.sleep(.015625)'\n""".encode())
            c.end(b'D')
        time.sleep(.5)
        a = sample(host)
        until = a['time'] + seconds
        while time.monotonic() < until:
            time.sleep(max(0,min(10,until-time.monotonic())))
            b = sample(host)
            report(4,'offline_soak',a,b)
            assert b['fds'] == a['fds'] and b['pss'] <= a['pss']+1024
        for sid in sessions:
            c = Client(host)
            ack = c.attach(sid, 2**64-1)
            assert ack[:1] == b'J' and int.from_bytes(ack[-8:],'big') > seconds*MiB*.65
            c.expect(b'G')
            c.end()


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--cycles', type=int, default=0)
    parser.add_argument('--soak', type=int, default=0, help='seconds of detached output')
    parser.add_argument('--matrix', action='store_true')
    args = parser.parse_args()
    if RUNNER:
        parser.error('resource measurements require native execution without an emulator')
    if args.matrix:
        for n in (1,4,16,32):
            with Host() as host:
                load(host, n, 4*MiB, 2)
    if args.cycles:
        churn(args.cycles)
    if args.soak:
        soak(args.soak)
