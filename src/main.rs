//! Linux-only PTY host and SSH exec bridge. No TCP listener or on-disk state.
mod bridge;
mod daemon;
mod protocol;
mod terminal;

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::time::{Duration, Instant};

fn address() -> io::Result<SocketAddr> {
    let uid = unsafe { libc::geteuid() };
    let mut name = format!("termviai-server.{uid}");
    // Separate integration tests and explicitly isolated deployments.
    if let Ok(instance) = std::env::var("TERMVIAI_SERVER_INSTANCE") {
        if instance.is_empty()
            || !instance
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return Err(io::Error::other("invalid instance"));
        }
        name.push('.');
        name.push_str(&instance);
    }
    SocketAddr::from_abstract_name(name.as_bytes())
}

// Abstract sockets have no filesystem permissions. Check both ends before use.
fn check_uid(stream: &UnixStream) -> io::Result<()> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut size = size_of_val(&cred) as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut size,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if cred.uid != unsafe { libc::geteuid() } {
        return Err(io::Error::other("unexpected Unix socket owner"));
    }
    Ok(())
}

fn watch(fd: RawFd, events: i16) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

fn poll(fds: &mut [libc::pollfd], deadline: Option<Instant>) -> io::Result<()> {
    loop {
        let timeout = deadline.map_or(-1, |d| {
            let left = d.saturating_duration_since(Instant::now());
            if left == Duration::ZERO {
                0
            } else {
                (left.as_millis() + 1).min(i32::MAX as u128) as i32
            }
        });
        // fds is exclusively borrowed until poll returns.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) } >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn main() -> io::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("serve") => daemon::run(),
        Some("bridge") => bridge::run(),
        Some("--version") => {
            println!("termviai-server {} protocol 1", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => Err(io::Error::other(
            "usage: termviai-server serve | bridge | --version",
        )),
    }
}
