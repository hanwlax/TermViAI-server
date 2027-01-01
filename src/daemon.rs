use crate::protocol::{FRAME, Id, Peer};
use crate::terminal::{Terminal, size};
use crate::{address, check_uid, poll, watch};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

// Reserve 8 MiB for the daemon and 1 MiB per session. Budget 0.6 MiB
// for each bridge, including eight slots for authentication and reattach.
// This is admission control, not an OS limit on the user's shell.
const EXTRA_PEERS: usize = 8;
const MAX_SESSIONS: usize = 32;
fn capacity(budget_mib: usize) -> usize {
    (1..=MAX_SESSIONS)
        .rev()
        .find(|&n| 5 * (8 + n) + 3 * (n + EXTRA_PEERS) <= 5 * budget_mib)
        .unwrap_or(0)
}

struct Server {
    terminals: BTreeMap<Id, Terminal>,
    peers: BTreeMap<u64, Peer>,
    next: u64,
    limit: usize,
}

fn setting(name: &str, default: usize, max: usize) -> io::Result<usize> {
    let Some(val) = std::env::var_os(name) else {
        return Ok(default);
    };
    val.to_str()
        .and_then(|s| s.parse().ok())
        .filter(|v| (1..=max).contains(v))
        .ok_or_else(|| io::Error::other(format!("invalid {name}")))
}

impl Server {
    fn command(&mut self, num: u64, p: &mut Peer, msg: &[u8]) {
        let (code, data) = (msg[0], &msg[1..]);
        let Some(key) = p.key else {
            if code != b'A' || !p.authenticate(data) {
                p.error(b"AUTH");
                p.finish();
            }
            return;
        };
        if let Some(id) = p.session {
            let Some(t) = self.terminals.get_mut(&id) else {
                p.finish();
                return;
            };
            if t.owner != key || t.controller != Some(num) {
                p.finish();
                return;
            }
            match code {
                b'I' if !data.is_empty() => {
                    if t.enqueue(data) {
                        if t.flush().is_err() {
                            p.error(b"PTY");
                            return;
                        }
                        p.send(b'K', &[b"I"])
                    } else {
                        p.error(b"INPUT_FULL")
                    }
                }
                b'R' if size(data).is_some() => {
                    if t.resize(size(data).unwrap()).is_ok() {
                        p.send(b'K', &[b"R"])
                    } else {
                        p.error(b"RESIZE")
                    }
                }
                b'D' | b'T' if data.is_empty() => {
                    if code == b'T' {
                        // Close only this PTY. No scanning or signalling other jobs.
                        self.terminals.remove(&id);
                    } else {
                        t.bind(None)
                    }
                    p.session = None;
                    p.send(b'K', &[&[code]]);
                    p.finish();
                }
                _ => p.error(b"INVALID"),
            }
            return;
        }
        match code {
            b'L' if data.is_empty() => {
                let mut items = Vec::new();
                for t in self.terminals.values().filter(|t| t.owner == key) {
                    items.extend_from_slice(&t.id);
                    items.push(t.controller.is_some() as u8);
                    items.extend_from_slice(&t.ring.end.to_be_bytes());
                }
                p.send(b'L', &[&items]);
            }
            b'C' if data.len() == 20 => {
                let id: Id = data[..16].try_into().unwrap();
                let Some(ws) = size(&data[16..]) else {
                    p.error(b"SIZE");
                    return;
                };
                if self.terminals.contains_key(&id) {
                    p.error(b"EXISTS");
                    return;
                }
                if self.terminals.len() >= self.limit {
                    p.error(b"LIMIT");
                    return;
                }
                let Ok(t) = Terminal::open(id, key, ws) else {
                    p.error(b"PTY");
                    return;
                };
                self.terminals.insert(id, t);
                self.attach(num, p, id, 0, false);
            }
            b'J' if data.len() == 25 && data[24] <= 1 => {
                let id = data[..16].try_into().unwrap();
                let offset = u64::from_be_bytes(data[16..24].try_into().unwrap());
                self.attach(num, p, id, offset, data[24] == 1);
            }
            _ => p.error(b"INVALID"),
        }
    }

    fn attach(&mut self, num: u64, p: &mut Peer, id: Id, offset: u64, takeover: bool) {
        let Some(t) = self
            .terminals
            .get_mut(&id)
            .filter(|t| Some(t.owner) == p.key)
        else {
            p.error(b"NOT_FOUND");
            return;
        };
        if let Some(old) = t.controller {
            if !takeover {
                p.error(b"BUSY");
                return;
            }
            self.peers.remove(&old);
        }
        t.bind(Some(num));
        p.session = Some(id);
        p.deadline = None;
        p.offset = offset;
        p.send(
            b'J',
            &[
                &num.to_be_bytes(),
                &t.ring.start().to_be_bytes(),
                &t.ring.end.to_be_bytes(),
            ],
        );
    }

    fn output(&self, peer: &mut Peer) {
        if peer.pending() || peer.closing {
            return;
        }
        let Some(t) = peer.session.and_then(|id| self.terminals.get(&id)) else {
            return;
        };
        if let Some(data) = t.ring.chunk(peer.offset) {
            if !data.is_empty() {
                let len = data.len().min(FRAME - 9);
                peer.send(b'O', &[&peer.offset.to_be_bytes(), &data[..len]]);
                peer.offset += len as u64;
            }
        } else {
            // Never replay the middle of a stale escape sequence.
            peer.offset = t.ring.end;
            peer.send(b'G', &[&peer.offset.to_be_bytes()]);
        }
    }

    fn handle(&mut self, num: u64, peer: &mut Peer, events: i16) -> io::Result<bool> {
        if events & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
            || peer.deadline.is_some_and(|d| Instant::now() >= d)
        {
            return Ok(false);
        }
        let had_output = peer.pending();
        if !peer.closing
            && events & libc::POLLIN != 0
            && let Some(msg) = peer.receive()?
        {
            self.command(num, peer, &msg);
        }
        self.output(peer);
        if peer.pending() && (!had_output || events & libc::POLLOUT != 0) {
            peer.flush()?;
        }
        Ok(!peer.closing || peer.pending())
    }

    fn close_terminal(&mut self, id: Id) {
        if let Some(t) = self.terminals.remove(&id)
            && let Some(num) = t.controller
            && let Some(p) = self.peers.get_mut(&num)
        {
            // Best effort final bytes. Never keep an exited shell alive for a slow peer.
            while let Some(data) = t.ring.chunk(p.offset) {
                if data.is_empty() || p.closing {
                    break;
                }
                let n = data.len().min(FRAME - 9);
                p.send(b'O', &[&p.offset.to_be_bytes(), &data[..n]]);
                p.offset += n as u64;
            }
            p.send(b'X', &[&t.ring.end.to_be_bytes()]);
            p.session = None;
            p.finish();
        }
    }

    fn reap(&mut self) {
        loop {
            // This single-threaded daemon only spawns the PTY shells.
            let pid = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
            if pid <= 0 {
                break;
            }
            if let Some(t) = self.terminals.values_mut().find(|t| t.pid == pid as u32) {
                let id = t.id;
                let _ = t.drain();
                self.close_terminal(id);
            }
        }
    }

    fn turn(
        &mut self,
        listener: &UnixListener,
        signals: &mut UnixStream,
        mut deadline: Option<Instant>,
    ) -> io::Result<()> {
        let mut storage = [watch(-1, 0); 2 + 2 * MAX_SESSIONS + EXTRA_PEERS];
        let first_peer = 2 + self.terminals.len();
        let fds = &mut storage[..first_peer + self.peers.len()];
        fds[0] = watch(listener.as_raw_fd(), libc::POLLIN);
        fds[1] = watch(signals.as_raw_fd(), libc::POLLIN);
        for (f, t) in fds[2..].iter_mut().zip(self.terminals.values()) {
            let events = if t.pending() {
                libc::POLLIN | libc::POLLOUT
            } else {
                libc::POLLIN
            };
            *f = watch(t.master.as_raw_fd(), events);
        }
        let mut connections = [0; MAX_SESSIONS + EXTRA_PEERS];
        for (slot, (f, (&num, p))) in fds[first_peer..]
            .iter_mut()
            .zip(self.peers.iter())
            .enumerate()
        {
            let mut events = if p.closing { 0 } else { libc::POLLIN };
            if p.pending()
                || p.session
                    .and_then(|id| self.terminals.get(&id))
                    .is_some_and(|t| t.ring.end != p.offset)
            {
                events |= libc::POLLOUT;
            }
            if let Some(d) = p.deadline {
                deadline = Some(deadline.map_or(d, |old| old.min(d)))
            }
            *f = watch(p.socket.as_raw_fd(), events);
            connections[slot] = num;
        }
        poll(fds, deadline)?;
        let mut ended = vec![];
        for (t, f) in self.terminals.values_mut().zip(&fds[2..]) {
            let flags = f.revents;
            if (flags & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 && t.drain().is_err())
                || (flags & libc::POLLOUT != 0 && t.flush().is_err())
            {
                ended.push(t.id);
            }
        }
        for id in ended {
            self.close_terminal(id);
        }
        if fds[1].revents != 0 {
            let _ = signals.read(&mut [0; 512]);
            self.reap();
        }
        // Connection numbers survive fd reuse. An earlier takeover in this
        // turn may already have invalidated a later entry in the snapshot.
        for (num, f) in connections.into_iter().zip(&fds[first_peer..]) {
            let events = f.revents;
            if events == 0 {
                let Some(p) = self.peers.get(&num) else {
                    continue;
                };
                let fresh = !p.pending()
                    && p.session
                        .and_then(|id| self.terminals.get(&id))
                        .is_some_and(|t| t.ring.end != p.offset);
                if !fresh && !p.deadline.is_some_and(|d| Instant::now() >= d) {
                    continue;
                }
            }
            let Some(mut p) = self.peers.remove(&num) else {
                continue;
            };
            if self.handle(num, &mut p, events).unwrap_or(false) {
                self.peers.insert(num, p);
            } else if let Some(t) = p.session.and_then(|id| self.terminals.get_mut(&id))
                && t.controller == Some(num)
            {
                t.bind(None);
            }
        }
        if fds[0].revents != 0
            && let Ok((s, _)) = listener.accept()
            && self.peers.len() < self.limit + EXTRA_PEERS
            && check_uid(&s).is_ok()
            && let Ok(peer) = Peer::new(s)
        {
            self.next += 1;
            self.peers.insert(self.next, peer);
        }
        Ok(())
    }
}

pub fn run() -> io::Result<()> {
    let budget = setting("TERMVIAI_SERVER_BUDGET_MIB", 64, 64)?;
    let limit =
        setting("TERMVIAI_SERVER_SESSIONS", MAX_SESSIONS, MAX_SESSIONS)?.min(capacity(budget));
    if limit == 0 {
        return Err(io::Error::other("server budget too small"));
    }
    let idle = Duration::from_secs(setting("TERMVIAI_SERVER_IDLE_SECONDS", 60, 86400)? as u64);
    let listener = UnixListener::bind_addr(&address()?)?;
    listener.set_nonblocking(true)?;
    let (mut signals, writer) = UnixStream::pair()?;
    signals.set_nonblocking(true)?;
    signal_hook::low_level::pipe::register(libc::SIGCHLD, writer)?;
    let mut server = Server {
        terminals: BTreeMap::new(),
        peers: BTreeMap::new(),
        next: 0,
        limit,
    };
    let mut deadline = None;
    loop {
        if server.terminals.is_empty() && server.peers.is_empty() {
            let until = deadline.get_or_insert_with(|| Instant::now() + idle);
            if Instant::now() >= *until {
                return Ok(());
            }
        } else {
            deadline = None;
        }
        server.turn(&listener, &mut signals, deadline)?;
    }
}

#[test]
fn memory_reservations() {
    assert_eq!(capacity(64), 32);
    assert_eq!(capacity(32), 12);
    assert_eq!(capacity(16), 2);
    assert_eq!(capacity(8), 0);
}
