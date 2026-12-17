//! Task-aware non-blocking TCP and Unix stream primitives backed by `std::net`
//! and `llm_wait_fd` / `llm_rt_blocking`.
//!
//! Shared by outbound network components (`lib/fetch`, `lib/pg`) without
//! pulling TLS libraries into the core runtime.

use socket2::{Domain, Protocol, SockAddr, SockRef, Socket, Type};
use std::ffi::c_int;
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Once};

fn ignore_sigpipe_once() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: ignoring SIGPIPE ensures writes to closed sockets return EPIPE instead of killing the process.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
    });
}

fn connect_socket(
    domain: Domain,
    protocol: Option<Protocol>,
    addr: &SockAddr,
    deadline_ns: i64,
) -> io::Result<Socket> {
    ignore_sigpipe_once();
    let sock = Socket::new(domain, Type::STREAM, protocol)?;
    #[cfg(target_vendor = "apple")]
    let _ = sock.set_nosigpipe(true);
    sock.set_nonblocking(true)?;
    match sock.connect(addr) {
        Ok(()) => return Ok(sock),
        Err(err) => {
            let code = err.raw_os_error().unwrap_or(0);
            if code != libc::EINPROGRESS && code != libc::EWOULDBLOCK && code != libc::EINTR {
                return Err(err);
            }
        }
    }

    let raw = sock.as_raw_fd();
    loop {
        if deadline_ns > 0 && crate::monotonic_ns() >= deadline_ns {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
        }
        let r = crate::wait_fd(raw, crate::LLM_WAIT_WRITE, deadline_ns);
        if r == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
        }
        if r < 0 {
            return Err(io::Error::other("connect wait failed"));
        }
        match sock.take_error()? {
            Some(err) if err.raw_os_error() == Some(libc::EINPROGRESS) => continue,
            Some(err) => return Err(err),
            None => return Ok(sock),
        }
    }
}

/// Resolves `host:port` without blocking a task carrier thread.
/// Literal IPv4/IPv6 addresses resolve immediately in-process.
pub fn resolve_blocking(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let host_owned = bare.to_string();
    crate::blocking(move || (host_owned.as_str(), port).to_socket_addrs().map(|it| it.collect()))
}

/// Non-blocking TCP stream whose `Read` and `Write` park the current llmlang
/// task on the carrier reactor (`llm_wait_fd`) until ready or past `deadline_ns`.
#[derive(Debug)]
pub struct TaskTcpStream {
    stream: Arc<TcpStream>,
    deadline_ns: AtomicI64,
}

impl TaskTcpStream {
    pub fn connect(addr: SocketAddr, deadline_ns: i64) -> io::Result<Self> {
        let domain = Domain::for_address(addr);
        let sock = connect_socket(domain, Some(Protocol::TCP), &SockAddr::from(addr), deadline_ns)?;
        let stream = TcpStream::from(sock);
        let _ = stream.set_nodelay(true);
        Ok(TaskTcpStream {
            stream: Arc::new(stream),
            deadline_ns: AtomicI64::new(deadline_ns),
        })
    }

    #[inline]
    pub fn set_deadline(&self, deadline_ns: i64) {
        self.deadline_ns.store(deadline_ns, Ordering::Relaxed);
    }

    #[inline]
    pub fn deadline(&self) -> i64 {
        self.deadline_ns.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn tcp_stream(&self) -> &Arc<TcpStream> {
        &self.stream
    }

    #[inline]
    pub fn raw_fd(&self) -> c_int {
        self.stream.as_raw_fd()
    }

    /// True if the peer has not closed the connection and no unexpected bytes are pending.
    pub fn is_open(&self) -> bool {
        let mut buf = [0u8; 1];
        loop {
            match self.stream.peek(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(_) | Err(_) => return false,
            }
        }
    }
}

fn park_rw(fd: c_int, events: c_int, deadline_ns: i64) -> io::Result<()> {
    if deadline_ns > 0 && crate::monotonic_ns() >= deadline_ns {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
    }
    let r = crate::wait_fd(fd, events, deadline_ns);
    if r == 0 {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
    }
    if r < 0 {
        return Err(io::Error::other("wait_fd failed"));
    }
    Ok(())
}

impl Read for &TaskTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match (&*self.stream).read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    park_rw(self.stream.as_raw_fd(), crate::LLM_WAIT_READ, self.deadline())?;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Read for TaskTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self).read(buf)
    }
}

impl Write for &TaskTcpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match (&*self.stream).write(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    park_rw(self.stream.as_raw_fd(), crate::LLM_WAIT_WRITE, self.deadline())?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for TaskTcpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Non-blocking Unix domain stream whose `Read` and `Write` park on `llm_wait_fd`.
#[derive(Debug)]
pub struct TaskUnixStream {
    stream: UnixStream,
    deadline_ns: AtomicI64,
}

impl TaskUnixStream {
    pub fn connect(path: &Path, deadline_ns: i64) -> io::Result<Self> {
        let sa = SockAddr::unix(path)?;
        let sock = connect_socket(Domain::UNIX, None, &sa, deadline_ns)?;
        Ok(TaskUnixStream {
            stream: UnixStream::from(OwnedFd::from(sock)),
            deadline_ns: AtomicI64::new(deadline_ns),
        })
    }

    #[inline]
    pub fn set_deadline(&self, deadline_ns: i64) {
        self.deadline_ns.store(deadline_ns, Ordering::Relaxed);
    }

    #[inline]
    pub fn deadline(&self) -> i64 {
        self.deadline_ns.load(Ordering::Relaxed)
    }

    pub fn is_open(&self) -> bool {
        let sock = SockRef::from(&self.stream);
        let mut buf = [MaybeUninit::uninit(); 1];
        loop {
            match sock.peek(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(_) | Err(_) => return false,
            }
        }
    }
}

impl Read for &TaskUnixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match (&self.stream).read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    park_rw(self.stream.as_raw_fd(), crate::LLM_WAIT_READ, self.deadline())?;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Read for TaskUnixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self).read(buf)
    }
}

impl Write for &TaskUnixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match (&self.stream).write(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    park_rw(self.stream.as_raw_fd(), crate::LLM_WAIT_WRITE, self.deadline())?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for TaskUnixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Unified task-aware stream supporting both TCP and Unix domain sockets.
#[derive(Debug)]
pub enum TaskStream {
    Tcp(TaskTcpStream),
    Unix(TaskUnixStream),
}

impl TaskStream {
    pub fn set_deadline(&self, deadline_ns: i64) {
        match self {
            TaskStream::Tcp(s) => s.set_deadline(deadline_ns),
            TaskStream::Unix(s) => s.set_deadline(deadline_ns),
        }
    }

    pub fn is_open(&self) -> bool {
        match self {
            TaskStream::Tcp(s) => s.is_open(),
            TaskStream::Unix(s) => s.is_open(),
        }
    }
}

impl Read for TaskStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            TaskStream::Tcp(s) => s.read(buf),
            TaskStream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for TaskStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            TaskStream::Tcp(s) => s.write(buf),
            TaskStream::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
