use std::ffi::{c_int, c_long, c_void};
use std::ptr::null_mut;

use crate::scheduler::PollSrc;

#[inline]
pub(crate) fn last_errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

pub(crate) fn monotonic_ns() -> c_long {
    let mut ts: libc::timespec = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `CLOCK_MONOTONIC` writes into valid stack `timespec`.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as c_long)
        .wrapping_mul(1_000_000_000)
        .wrapping_add(ts.tv_nsec as c_long)
}

pub(crate) fn page_size() -> usize {
    // SAFETY: `sysconf(_SC_PAGESIZE)` has no memory safety preconditions.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE).max(4096) as usize }
}

pub(crate) fn block_async_signals() {
    // Worker threads never take async process signals; the main thread does.
    // Keep synchronous fault signals unblocked (blocking them is UB under POSIX
    // and prevents guard-page faults from terminating the process on macOS).
    // SAFETY: initializes a valid `sigset_t` and updates only the calling thread's mask.
    unsafe {
        let mut all: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::sigdelset(&mut all, libc::SIGSEGV);
        libc::sigdelset(&mut all, libc::SIGBUS);
        libc::sigdelset(&mut all, libc::SIGILL);
        libc::sigdelset(&mut all, libc::SIGFPE);
        libc::sigdelset(&mut all, libc::SIGABRT);
        libc::sigdelset(&mut all, libc::SIGTRAP);
        libc::pthread_sigmask(libc::SIG_BLOCK, &all, null_mut());
    }
}

pub(crate) fn poll_fds(fds: &mut [libc::pollfd], timeout_ms: c_int) -> c_int {
    // SAFETY: `fds` is a valid mutable slice of `pollfd` entries.
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) }
}

pub(crate) fn stack_mmap(map_size: usize, page: usize) -> *mut c_void {
    #[allow(unused_mut)]
    let mut flags = libc::MAP_PRIVATE | libc::MAP_ANON;
    #[cfg(target_os = "linux")]
    {
        flags |= libc::MAP_NORESERVE | libc::MAP_STACK;
    }
    // SAFETY: anonymous private mapping with a `PROT_NONE` guard page at the bottom.
    unsafe {
        let m = libc::mmap(null_mut(), map_size, libc::PROT_READ | libc::PROT_WRITE, flags, -1, 0);
        if m == libc::MAP_FAILED {
            return null_mut();
        }
        if libc::mprotect(m, page, libc::PROT_NONE) != 0 {
            libc::munmap(m, map_size);
            return null_mut();
        }
        m
    }
}

/// # Safety
/// SAFETY: `m` must be a live mapping of `map_size` bytes returned by `stack_mmap`.
pub(crate) unsafe fn stack_munmap(m: *mut c_void, map_size: usize) {
    libc::munmap(m, map_size);
}

pub(crate) fn ns_to_poll_timeout(delta_ns: i64) -> c_int {
    if delta_ns <= 0 {
        return 0;
    }
    let ms = (delta_ns.saturating_add(999_999)) / 1_000_000;
    ms.min(c_int::MAX as i64) as c_int
}

pub(crate) struct ReactorWake {
    fd: c_int,
}

impl ReactorWake {
    pub(crate) fn notify(&self) {
        #[cfg(target_os = "linux")]
        {
            let one: u64 = 1;
            // SAFETY: writes an 8-byte increment to the nonblocking eventfd.
            let _ = unsafe {
                libc::write(self.fd, &one as *const u64 as *const c_void, std::mem::size_of::<u64>())
            };
        }
        #[cfg(not(target_os = "linux"))]
        {
            let b: u8 = 1;
            // SAFETY: writes a 1-byte wake token to the nonblocking pipe.
            let _ = unsafe { libc::write(self.fd, &b as *const u8 as *const c_void, 1) };
        }
    }
}

pub(crate) struct Reactor {
    #[cfg(target_os = "linux")]
    epfd: c_int,
    #[cfg(target_os = "linux")]
    wake_fd: c_int,
    #[cfg(not(target_os = "linux"))]
    wake_read: c_int,
    #[cfg(not(target_os = "linux"))]
    psrcs: Vec<*mut PollSrc>,
    #[cfg(not(target_os = "linux"))]
    pfds: Vec<libc::pollfd>,
}

impl Reactor {
    pub(crate) fn new() -> (Self, ReactorWake) {
        #[cfg(target_os = "linux")]
        // SAFETY: creates epoll instance + eventfd and registers wake_fd with u64 == 0.
        unsafe {
            let epfd = libc::epoll_create1(libc::EPOLL_CLOEXEC);
            let wake_fd = libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC);
            let mut ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: 0 };
            libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, wake_fd, &mut ev);
            (Reactor { epfd, wake_fd }, ReactorWake { fd: wake_fd })
        }
        #[cfg(not(target_os = "linux"))]
        // SAFETY: creates a nonblocking CLOEXEC self-pipe for cross-thread wakeups.
        unsafe {
            let mut wake_pipe = [-1, -1];
            if libc::pipe(wake_pipe.as_mut_ptr()) == 0 {
                libc::fcntl(wake_pipe[0], libc::F_SETFL, libc::O_NONBLOCK);
                libc::fcntl(wake_pipe[1], libc::F_SETFL, libc::O_NONBLOCK);
                libc::fcntl(wake_pipe[0], libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(wake_pipe[1], libc::F_SETFD, libc::FD_CLOEXEC);
            }
            (
                Reactor { wake_read: wake_pipe[0], psrcs: Vec::new(), pfds: Vec::new() },
                ReactorWake { fd: wake_pipe[1] },
            )
        }
    }

    /// # Safety
    /// SAFETY: `src` and `(*src).pfd` must remain valid until `del(src)` is called.
    pub(crate) unsafe fn add(&mut self, src: *mut PollSrc) {
        #[cfg(target_os = "linux")]
        {
            let pfd = &*(*src).pfd;
            let mut events: u32 = libc::EPOLLONESHOT as u32;
            if (pfd.events & libc::POLLIN) != 0 {
                events |= (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
            }
            if (pfd.events & libc::POLLOUT) != 0 {
                events |= libc::EPOLLOUT as u32;
            }
            let mut ev = libc::epoll_event { events, u64: src as usize as u64 };
            if libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_ADD, pfd.fd, &mut ev) != 0
                && last_errno() == libc::EEXIST
            {
                libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_MOD, pfd.fd, &mut ev);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let pfd = &*(*src).pfd;
            self.pfds.push(libc::pollfd { fd: pfd.fd, events: pfd.events, revents: 0 });
            self.psrcs.push(src);
        }
    }

    /// # Safety
    /// SAFETY: `src` must have been registered with `add` and `(*src).pfd` must still be valid.
    pub(crate) unsafe fn del(&mut self, src: *mut PollSrc) {
        #[cfg(target_os = "linux")]
        {
            libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_DEL, (*(*src).pfd).fd, null_mut());
        }
        #[cfg(not(target_os = "linux"))]
        {
            if let Some(pos) = self.psrcs.iter().position(|&p| p == src) {
                self.pfds.swap_remove(pos);
                self.psrcs.swap_remove(pos);
            }
        }
    }

    /// Waits for readiness events up to `timeout_ms` (-1 = indefinitely) and
    /// invokes `on_ready(src, revents)` for each ready registration.
    pub(crate) fn wait_and_dispatch<F: FnMut(*mut PollSrc, libc::c_short)>(
        &mut self,
        timeout_ms: c_int,
        mut on_ready: F,
    ) {
        #[cfg(target_os = "linux")]
        // SAFETY: `events` is a valid stack array of 128 `epoll_event`s; `epfd`/`wake_fd` are open.
        unsafe {
            let mut events: [libc::epoll_event; 128] = std::mem::zeroed();
            let n = libc::epoll_wait(self.epfd, events.as_mut_ptr(), 128, timeout_ms);
            for ev in &events[..n.max(0) as usize] {
                if ev.u64 == 0 {
                    let mut v: u64 = 0;
                    let _ = libc::read(
                        self.wake_fd,
                        &mut v as *mut u64 as *mut c_void,
                        std::mem::size_of::<u64>(),
                    );
                    continue;
                }
                let src = ev.u64 as usize as *mut PollSrc;
                let mut rev: libc::c_short = 0;
                let em = ev.events as c_int;
                if (em & (libc::EPOLLIN | libc::EPOLLRDHUP)) != 0 {
                    rev |= libc::POLLIN;
                }
                if (em & libc::EPOLLOUT) != 0 {
                    rev |= libc::POLLOUT;
                }
                if (em & libc::EPOLLERR) != 0 {
                    rev |= libc::POLLERR;
                }
                if (em & libc::EPOLLHUP) != 0 {
                    rev |= libc::POLLHUP;
                }
                on_ready(src, rev);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let count = self.pfds.len();
            let mut pf = Vec::with_capacity(count + 1);
            pf.push(libc::pollfd { fd: self.wake_read, events: libc::POLLIN, revents: 0 });
            pf.extend_from_slice(&self.pfds);
            let srcs = self.psrcs.clone();
            let n = poll_fds(&mut pf, timeout_ms);
            if n > 0 {
                if pf[0].revents != 0 {
                    let mut buf = [0u8; 64];
                    // SAFETY: drains the nonblocking self-pipe.
                    let _ = unsafe {
                        libc::read(self.wake_read, buf.as_mut_ptr() as *mut c_void, buf.len())
                    };
                }
                for i in 0..count {
                    let rev = pf[i + 1].revents;
                    if rev != 0 {
                        on_ready(srcs[i], rev);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_conversion_and_monotonic_clock() {
        let t0 = monotonic_ns();
        let t1 = monotonic_ns();
        assert!(t1 >= t0);
        assert_eq!(ns_to_poll_timeout(-10), 0);
        assert_eq!(ns_to_poll_timeout(0), 0);
        assert_eq!(ns_to_poll_timeout(1), 1);
        assert_eq!(ns_to_poll_timeout(1_000_000), 1);
        assert_eq!(ns_to_poll_timeout(1_000_001), 2);
        assert_eq!(ns_to_poll_timeout(i64::MAX), c_int::MAX);
    }
}
