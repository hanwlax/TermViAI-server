//! One length-prefixed command per frame. No allocation based on an unchecked length.
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

pub type Key = [u8; 32];
pub type Id = [u8; 16];
pub const FRAME: usize = 16384;
const QUEUE: usize = 128 * 1024;
const PURPOSE: &[u8] = b"TermViAI/device/v1\0";
const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Peer {
    pub socket: UnixStream,
    challenge: [u8; 32],
    pub key: Option<Key>,
    pub session: Option<Id>,
    pub offset: u64,
    pub deadline: Option<Instant>,
    pub closing: bool,
    incoming: Vec<u8>,
    filled: usize,
    outgoing: Vec<u8>,
    sent: usize,
}
impl Peer {
    pub fn new(socket: UnixStream) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        let mut challenge = [0; 32];
        SystemRandom::new()
            .fill(&mut challenge)
            .map_err(|_| io::Error::other("no entropy"))?;
        let mut peer = Self {
            socket,
            challenge,
            key: None,
            session: None,
            offset: 0,
            deadline: Some(Instant::now() + TIMEOUT),
            closing: false,
            incoming: vec![0; FRAME + 4],
            filled: 0,
            outgoing: Vec::with_capacity(QUEUE),
            sent: 0,
        };
        peer.send(b'H', &[&[1], &challenge]);
        Ok(peer)
    }

    pub fn authenticate(&mut self, payload: &[u8]) -> bool {
        if payload.len() != 112 || self.key.is_some() {
            return false;
        }
        let key: Key = payload[16..48].try_into().unwrap();
        let signed = [PURPOSE, &self.challenge, &payload[..16]].concat();
        if signature::UnparsedPublicKey::new(&signature::ED25519, key)
            .verify(&signed, &payload[48..])
            .is_err()
        {
            return false;
        }
        self.key = Some(key);
        self.send(b'K', &[b"A"]);
        true
    }

    pub fn pending(&self) -> bool {
        self.sent != self.outgoing.len()
    }
    pub fn send(&mut self, code: u8, parts: &[&[u8]]) {
        let len = 1 + parts.iter().map(|p| p.len()).sum::<usize>();
        if len > FRAME || self.outgoing.len() + len + 4 > QUEUE {
            // A slow or flooding peer cannot consume another session's memory.
            self.closing = true;
            self.deadline = Some(Instant::now());
            return;
        }
        self.outgoing.extend_from_slice(&(len as u32).to_be_bytes());
        self.outgoing.push(code);
        for part in parts {
            self.outgoing.extend_from_slice(part)
        }
    }
    pub fn error(&mut self, reason: &[u8]) {
        self.send(b'E', &[reason]);
    }
    pub fn finish(&mut self) {
        self.closing = true;
        self.deadline = Some(Instant::now() + Duration::from_secs(2));
    }
    pub fn flush(&mut self) -> io::Result<()> {
        match self.socket.write(&self.outgoing[self.sent..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => self.sent += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                ()
            }
            Err(e) => return Err(e),
        }
        if !self.pending() {
            self.outgoing.clear();
            self.sent = 0;
        }
        Ok(())
    }
    // Read exactly one frame (including when the writer split the header).
    pub fn receive(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            let want = if self.filled < 4 {
                4
            } else {
                let n = u32::from_be_bytes(self.incoming[..4].try_into().unwrap()) as usize;
                if !(1..=FRAME).contains(&n) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                n + 4
            };
            let have = self.filled;
            if have == want {
                let data = self.incoming[4..want].to_vec();
                self.filled = 0;
                return Ok(Some(data));
            }
            match self.socket.read(&mut self.incoming[have..want]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.filled += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
    }
}
