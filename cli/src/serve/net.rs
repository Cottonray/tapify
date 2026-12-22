//! The few socket calls the standard library lacks, on macOS and Windows.

use std::net::TcpStream;
use std::time::Duration;

#[cfg(unix)]
mod os {
    use super::*;
    use std::os::fd::AsRawFd;
    pub type Wake = std::os::unix::net::UnixStream;

    pub fn pair() -> std::io::Result<(Wake, Wake)> {
        Wake::pair()
    }

    pub fn send_buffer(tcp: &TcpStream, size: i32) {
        // SAFETY: a c_int option on a socket we own.
        unsafe { libc::setsockopt(tcp.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, (&raw const size).cast(), 4) };
    }

    pub fn wait(tcp: &TcpStream, blocked: bool, wake: &Wake, timeout: Duration) -> bool {
        let mut fds = [
            libc::pollfd { fd: tcp.as_raw_fd(), events: libc::POLLIN | if blocked { libc::POLLOUT } else { 0 }, revents: 0 },
            libc::pollfd { fd: wake.as_raw_fd(), events: if blocked { 0 } else { libc::POLLIN }, revents: 0 },
        ];
        // SAFETY: two valid pollfds.
        unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout.as_millis() as libc::c_int) };
        fds[1].revents != 0
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{setsockopt, WSAPoll, POLLRDNORM, POLLWRNORM, SOCKET, SOL_SOCKET, SO_SNDBUF, WSAPOLLFD, WSAPOLL_EVENT_FLAGS};
    pub type Wake = TcpStream;

    /// Windows has no socket pairs, so two ends of a loopback connection.
    pub fn pair() -> std::io::Result<(Wake, Wake)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let ours = TcpStream::connect(listener.local_addr()?)?;
        ours.set_nodelay(true)?;
        loop {
            // Another program may have been quicker to connect.
            let (theirs, from) = listener.accept()?;
            if from == ours.local_addr()? {
                return Ok((theirs, ours));
            }
        }
    }

    fn socket(s: &TcpStream) -> SOCKET {
        SOCKET(s.as_raw_socket() as usize)
    }

    pub fn send_buffer(tcp: &TcpStream, size: i32) {
        // SAFETY: an int option on a socket we own.
        unsafe { setsockopt(socket(tcp), SOL_SOCKET, SO_SNDBUF, Some(&size.to_ne_bytes())) };
    }

    pub fn wait(tcp: &TcpStream, blocked: bool, wake: &Wake, timeout: Duration) -> bool {
        let out = if blocked { POLLWRNORM } else { WSAPOLL_EVENT_FLAGS(0) };
        let mut all = [
            WSAPOLLFD { fd: socket(tcp), events: POLLRDNORM | out, revents: WSAPOLL_EVENT_FLAGS(0) },
            WSAPOLLFD { fd: socket(wake), events: if blocked { WSAPOLL_EVENT_FLAGS(0) } else { POLLRDNORM }, revents: WSAPOLL_EVENT_FLAGS(0) },
        ];
        // SAFETY: two valid entries.
        unsafe { WSAPoll(all.as_mut_ptr(), 2, timeout.as_millis() as i32) };
        all[1].revents.0 != 0
    }
}

pub use os::*;
