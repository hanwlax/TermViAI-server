use crate::{address, check_uid, poll, watch};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

fn connect() -> io::Result<UnixStream> {
    let addr = address()?;
    match UnixStream::connect_addr(&addr) {
        Ok(socket) => return Ok(socket),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => (),
        Err(e) => return Err(e),
    }
    // Concurrent starters race only on bind. Never replace a live server.
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(20));
        let _ = child.try_wait()?;
        match UnixStream::connect_addr(&addr) {
            Ok(socket) => return Ok(socket),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => (),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("daemon startup timeout"))
}

fn nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct Buffer {
    data: [u8; 16384],
    start: usize,
    end: usize,
}
impl Buffer {
    fn new() -> Self {
        Self {
            data: [0; 16384],
            start: 0,
            end: 0,
        }
    }
    fn empty(&self) -> bool {
        self.start == self.end
    }
    fn read(&mut self, mut from: impl Read) -> io::Result<bool> {
        match from.read(&mut self.data) {
            Ok(0) => return Ok(false),
            Ok(n) => {
                self.start = 0;
                self.end = n;
            }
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
        Ok(true)
    }
    fn write(&mut self, mut to: impl Write) -> io::Result<()> {
        match to.write(&self.data[self.start..self.end]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => self.start += n,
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
        Ok(())
    }
}

pub fn run() -> io::Result<()> {
    use std::os::fd::AsFd;
    let sock = connect()?;
    check_uid(&sock)?;
    sock.set_nonblocking(true)?;
    // SSH exec provides independent stdin and stdout descriptors. Avoid the
    // line buffering in std::io::stdout for the binary protocol.
    let input = std::fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = std::fs::File::from(io::stdout().as_fd().try_clone_to_owned()?);
    nonblocking(input.as_fd())?;
    nonblocking(output.as_fd())?;
    let mut up = Buffer::new();
    let mut down = Buffer::new();
    loop {
        let mut fds = [
            watch(input.as_raw_fd(), if up.empty() { libc::POLLIN } else { 0 }),
            watch(
                output.as_raw_fd(),
                if down.empty() { 0 } else { libc::POLLOUT },
            ),
            watch(
                sock.as_raw_fd(),
                (if down.empty() { libc::POLLIN } else { 0 })
                    | (if up.empty() { 0 } else { libc::POLLOUT }),
            ),
        ];
        poll(&mut fds, None)?;
        let [stdin, stdout, server] = fds.map(|p| p.revents);
        if stdout & (libc::POLLHUP | libc::POLLERR) != 0 || stdin & libc::POLLHUP != 0 {
            return Ok(());
        }
        if stdin & libc::POLLIN != 0 && !up.read(&input)? {
            return Ok(());
        }
        if stdout & libc::POLLOUT != 0 {
            down.write(&output)?;
        }
        if server & libc::POLLOUT != 0 {
            up.write(&sock)?;
        }
        if server & (libc::POLLERR | libc::POLLHUP) != 0 && !down.empty() {
            // Don't spin on HUP while the SSH channel is not reading.
            let mut wait = [
                watch(output.as_raw_fd(), libc::POLLOUT),
                watch(input.as_raw_fd(), 0),
            ];
            poll(
                &mut wait,
                Some(std::time::Instant::now() + Duration::from_secs(2)),
            )?;
            if wait[0].revents & libc::POLLOUT == 0 {
                return Ok(());
            }
            down.write(&output)?;
        }
        if server & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0
            && down.empty()
            && !down.read(&sock)?
        {
            return Ok(());
        }
    }
}
