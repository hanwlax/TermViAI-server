use crate::protocol::{Id, Key};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

pub const HISTORY: usize = 256 * 1024;
const INPUT: usize = 32 * 1024;
const READ_BUDGET: usize = 64 * 1024;

pub struct Ring {
    bytes: Vec<u8>,
    pub end: u64,
}
impl Default for Ring {
    fn default() -> Self {
        Self {
            bytes: vec![0; HISTORY],
            end: 0,
        }
    }
}

impl Ring {
    pub fn start(&self) -> u64 {
        self.end.saturating_sub(HISTORY as u64)
    }
    pub fn chunk(&self, offset: u64) -> Option<&[u8]> {
        if !(self.start()..=self.end).contains(&offset) {
            return None;
        }
        let i = offset as usize % HISTORY;
        let n = ((self.end - offset) as usize).min(HISTORY - i);
        Some(&self.bytes[i..i + n])
    }
    // Read directly into the ring, including at a wrap boundary. Output
    // cannot be referenced by peers once its absolute offset expires.
    fn read_from(&mut self, mut source: impl Read, budget: usize) -> io::Result<usize> {
        let i = self.end as usize % HISTORY;
        let n = source.read(&mut self.bytes[i..(i + budget).min(HISTORY)])?;
        self.end += n as u64;
        Ok(n)
    }

    #[cfg(test)]
    fn push(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            self.read_from(&mut bytes, HISTORY).unwrap();
        }
    }
}

pub fn size(raw: &[u8]) -> Option<libc::winsize> {
    let [a, b, c, d] = *raw else { return None };
    let rows = u16::from_be_bytes([a, b]);
    let cols = u16::from_be_bytes([c, d]);
    if rows == 0 || cols == 0 {
        return None;
    }
    Some(libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    })
}

pub struct Terminal {
    pub id: Id,
    pub owner: Key,
    pub controller: Option<u64>,
    pub master: File,
    pub pid: u32,
    pub ring: Ring,
    input: VecDeque<u8>,
}
impl Terminal {
    pub fn open(id: Id, owner: Key, size: libc::winsize) -> io::Result<Self> {
        let mut master = -1;
        let mut slave = -1;
        // openpty gives us ownership of both descriptors on success. The
        // reactor is single-threaded; mark them CLOEXEC before spawning.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // Never pass the first SSH client's forwarding sockets or credentials
        // on to all future shells belonging to this uid.
        let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
        let mut cmd = Command::new(&shell);
        cmd.env_clear()
            .env("SHELL", &shell)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .arg("-i")
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        for key in [
            "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "PATH",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            cmd.current_dir(home);
        }
        // Only async-signal-safe operations between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // The reactor reaps all child processes on SIGCHLD.
        let pid = cmd.spawn()?.id();
        Ok(Self {
            id,
            owner,
            controller: None,
            master,
            pid,
            ring: Ring::default(),
            input: VecDeque::with_capacity(INPUT),
        })
    }
    pub fn resize(&self, ws: libc::winsize) -> io::Result<()> {
        if unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub fn bind(&mut self, controller: Option<u64>) {
        self.controller = controller;
        self.input.clear();
    }
    pub fn enqueue(&mut self, data: &[u8]) -> bool {
        if self.input.len() + data.len() > INPUT {
            return false;
        }
        self.input.extend(data);
        true
    }
    pub fn pending(&self) -> bool {
        !self.input.is_empty()
    }
    pub fn flush(&mut self) -> io::Result<()> {
        let (a, _) = self.input.as_slices();
        match self.master.write(a) {
            Ok(n) => {
                self.input.drain(..n);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                ()
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }
    pub fn drain(&mut self) -> io::Result<()> {
        let mut total = 0;
        while total < READ_BUDGET {
            match self.ring.read_from(&mut self.master, READ_BUDGET - total) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    total += n;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrapped_range_and_gaps() {
        let mut ring = Ring::default();
        assert_eq!(ring.chunk(0), Some(&[][..]));
        ring.push(&vec![1; HISTORY - 2]);
        ring.push(&[2, 3, 4, 5]);
        assert_eq!(ring.start(), 2);
        assert_eq!(ring.chunk(1), None);
        assert_eq!(ring.chunk(HISTORY as u64 - 2), Some(&[2, 3][..]));
        assert_eq!(ring.chunk(HISTORY as u64), Some(&[4, 5][..]));
        assert_eq!(ring.chunk(ring.end + 1), None);
        ring.push(&vec![6; HISTORY * 2]);
        assert_eq!(ring.bytes.len(), HISTORY);
        assert!(ring.bytes.iter().all(|b| *b == 6));
    }
}
