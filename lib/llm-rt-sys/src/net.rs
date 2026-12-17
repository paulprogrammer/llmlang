//! Task-aware non-blocking TCP and Unix stream primitives backed by `std::net`
//! and `llm_wait_fd` / `llm_rt_blocking`.
//!
//! Shared by outbound network components (`lib/fetch`, `lib/pg`) without
//! pulling TLS libraries into the core runtime.

use std::ffi::c_int;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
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

fn connect_raw_socket(
    domain: c_int,
    addr: *const libc::sockaddr,
    addrlen: libc::socklen_t,
    deadline_ns: i64,
) -> io::Result<OwnedFd> {
    ignore_sigpipe_once();
    // SAFETY: creates a TCP/Unix stream socket and wraps it immediately in `OwnedFd`.
    let fd = unsafe {
        let raw = libc::socket(domain, libc::SOCK_STREAM, 0);
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(raw)
    };
    let raw = fd.as_raw_fd();
    // SAFETY: `raw` is an open socket owned by `fd`.
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFD, 0);
        if flags >= 0 {
            libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
        let fl = libc::fcntl(raw, libc::F_GETFL, 0);
        if fl < 0 || libc::fcntl(raw, libc::F_SETFL, fl | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
        #[cfg(target_vendor = "apple")]
        {
            let one: c_int = 1;
            libc::setsockopt(
                raw,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                &one as *const c_int as *const libc::c_void,
                std::mem::size_of::<c_int>() as libc::socklen_t,
            );
        }
    }

    // SAFETY: `addr` points to a valid `addrlen`-byte socket address matching `domain`.
    let rc = unsafe { libc::connect(raw, addr, addrlen) };
    if rc == 0 {
        return Ok(fd);
    }
    let err = io::Error::last_os_error();
    let code = err.raw_os_error().unwrap_or(0);
    if code != libc::EINPROGRESS && code != libc::EWOULDBLOCK && code != libc::EINTR {
        return Err(err);
    }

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
        let mut so_err: c_int = 0;
        let mut len = std::mem::size_of::<c_int>() as libc::socklen_t;
        // SAFETY: `raw` is a live socket; `so_err` and `len` are writable.
        let grc = unsafe {
            libc::getsockopt(
                raw,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut so_err as *mut c_int as *mut libc::c_void,
                &mut len,
            )
        };
        if grc < 0 {
            return Err(io::Error::last_os_error());
        }
        if so_err == libc::EINPROGRESS {
            continue;
        }
        if so_err != 0 {
            return Err(io::Error::from_raw_os_error(so_err));
        }
        return Ok(fd);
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
        let fd = match addr {
            SocketAddr::V4(v4) => {
                // SAFETY: zero-initialized `sockaddr_in` populated with IPv4 fields.
                let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
                #[cfg(target_vendor = "apple")]
                {
                    sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
                }
                sa.sin_family = libc::AF_INET as libc::sa_family_t;
                sa.sin_port = v4.port().to_be();
                sa.sin_addr = libc::in_addr {
                    s_addr: u32::from_ne_bytes(v4.ip().octets()),
                };
                connect_raw_socket(
                    libc::AF_INET,
                    &sa as *const libc::sockaddr_in as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                    deadline_ns,
                )?
            }
            SocketAddr::V6(v6) => {
                // SAFETY: zero-initialized `sockaddr_in6` populated with IPv6 fields.
                let mut sa: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
                #[cfg(target_vendor = "apple")]
                {
                    sa.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
                }
                sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
                sa.sin6_port = v6.port().to_be();
                sa.sin6_flowinfo = v6.flowinfo();
                sa.sin6_addr = libc::in6_addr {
                    s6_addr: v6.ip().octets(),
                };
                sa.sin6_scope_id = v6.scope_id();
                connect_raw_socket(
                    libc::AF_INET6,
                    &sa as *const libc::sockaddr_in6 as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                    deadline_ns,
                )?
            }
        };
        let stream = TcpStream::from(fd);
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
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: zero-initialized `sockaddr_un` populated with path bytes.
        let mut sa: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        if bytes.len() >= sa.sun_path.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unix socket path too long",
            ));
        }
        sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (i, &b) in bytes.iter().enumerate() {
            sa.sun_path[i] = b as libc::c_char;
        }
        #[cfg(target_vendor = "apple")]
        {
            sa.sun_len = std::mem::size_of::<libc::sockaddr_un>() as u8;
        }
        let fd = connect_raw_socket(
            libc::AF_UNIX,
            &sa as *const libc::sockaddr_un as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            deadline_ns,
        )?;
        Ok(TaskUnixStream {
            stream: UnixStream::from(fd),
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
        let mut pfd = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid 1-element `pollfd` array for a live fd.
        let r = unsafe { libc::poll(&mut pfd, 1, 0) };
        r == 0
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
