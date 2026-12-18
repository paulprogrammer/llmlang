//! core-tasks: stackful coroutines on per-carrier reactors.
//!
//! Each carrier is an OS thread with its own reactor (`epoll` on Linux,
//! `poll()` elsewhere), run queue and timer heap. Tasks are pinned to the
//! carrier that runs them: no work stealing, so thread-local runtime state
//! stays valid across yields and only needs to be swapped per task (trap stack,
//! OTel span stack, panic message, last error). Network I/O waits on the
//! reactor; work that cannot be made nonblocking (disk, `getaddrinfo`) goes to
//! a small blocking pool via `llm_rt_blocking`. Outside a task every API
//! degrades to a plain blocking call, so components can use them unconditionally.

mod otel;

use otel::OtelStack;
use std::cell::{Cell, UnsafeCell};
use std::cmp::{Ordering as CmpOrd, Reverse};
use std::collections::{BinaryHeap, VecDeque};
use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock};
use std::time::Duration;

#[cfg(test)]
extern crate llm_memory;

/// LLM_WAIT_* masks from common.h.
pub const LLM_WAIT_READ: c_int = 1;
pub const LLM_WAIT_WRITE: c_int = 2;

pub type HttpClientHookFn = extern "C" fn(c_long, c_long, c_long) -> c_long;

static HTTP_CLIENT_HOOK: OnceLock<HttpClientHookFn> = OnceLock::new();

#[inline]
pub fn register_http_client(hook: HttpClientHookFn) {
    let _ = HTTP_CLIENT_HOOK.set(hook);
}

#[inline]
pub fn http_client_hook() -> Option<HttpClientHookFn> {
    HTTP_CLIENT_HOOK.get().copied()
}

pub mod raw {
    use super::*;

    #[repr(C)]
    pub struct LlmWaitQueue {
        pub head: *mut c_void,
        pub tail: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct LlmTaskTls {
        pub trap_stack: *mut c_void,
        pub panic_msg: *mut c_char,
        pub err_code: c_int,
        pub err_msg: *mut c_char,
        pub trace_id: c_long,
        pub span_id: c_long,
    }

    impl LlmTaskTls {
        pub const fn zeroed() -> Self {
            LlmTaskTls {
                trap_stack: null_mut(),
                panic_msg: null_mut(),
                err_code: 0,
                err_msg: null_mut(),
                trace_id: 0,
                span_id: 0,
            }
        }
    }

    pub type TaskFn = extern "C-unwind" fn(*mut c_void);
    pub type TaskPanicHookFn = extern "C" fn(*mut c_void, *const c_char);
    pub type TryBodyFn = extern "C-unwind" fn(*mut c_void) -> c_long;
    pub type TryFallbackFn = extern "C" fn(*mut c_void) -> c_long;

    extern "C" {
        pub fn llm_ctx_swap(save: *mut *mut c_void, next: *mut c_void);
        pub fn llm_ctx_init(base: *mut c_void, size: usize, entry: extern "C" fn()) -> *mut c_void;
        pub fn llm_try(body: TryBodyFn, arg: *mut c_void, fallback: TryFallbackFn, farg: *mut c_void) -> c_long;
        pub fn llm_san_start_switch_fiber(fake_stack_save: *mut *mut c_void, bottom: *const c_void, size: usize);
        pub fn llm_san_finish_switch_fiber(fake_stack_save: *mut c_void, bottom_old: *mut *const c_void, size_old: *mut usize);
        pub fn llm_san_unpoison_region(addr: *const c_void, size: usize);
        pub fn llm_task_tls_enter(task_tls: *const LlmTaskTls, saved: *mut LlmTaskTls);
        pub fn llm_task_tls_leave(task_tls: *mut LlmTaskTls, saved: *const LlmTaskTls);
        pub fn llm_task_panic_msg_get() -> *const c_char;
        pub fn llm_otel_get_ids(trace_id: *mut c_long, span_id: *mut c_long);
        pub fn llm_otel_set_ids(trace_id: c_long, span_id: c_long);
        pub fn free(p: *mut c_void);
    }
}

// ---------------------------------------------------------------------------
// Platform primitives (clock, signals, mmap stacks, epoll/poll reactor)
// ---------------------------------------------------------------------------

mod sys {
    use super::*;

    #[inline]
    pub fn last_errno() -> c_int {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    pub fn monotonic_ns() -> c_long {
        let mut ts: libc::timespec = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `CLOCK_MONOTONIC` writes into valid stack `timespec`.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        (ts.tv_sec as c_long)
            .wrapping_mul(1_000_000_000)
            .wrapping_add(ts.tv_nsec as c_long)
    }

    pub fn page_size() -> usize {
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no memory safety preconditions.
        unsafe { libc::sysconf(libc::_SC_PAGESIZE).max(4096) as usize }
    }

    pub fn block_async_signals() {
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

    pub fn poll_fds(fds: &mut [libc::pollfd], timeout_ms: c_int) -> c_int {
        // SAFETY: `fds` is a valid mutable slice of `pollfd` entries.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) }
    }

    pub fn stack_mmap(map_size: usize, page: usize) -> *mut c_void {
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
    /// `m` must be a live mapping of `map_size` bytes returned by `stack_mmap`.
    pub unsafe fn stack_munmap(m: *mut c_void, map_size: usize) {
        libc::munmap(m, map_size);
    }

    pub struct ReactorWake {
        fd: c_int,
    }

    impl ReactorWake {
        pub fn notify(&self) {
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

    pub struct Reactor {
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
        pub fn new() -> (Self, ReactorWake) {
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
        /// `src` and `(*src).pfd` must remain valid until `del(src)` is called.
        pub unsafe fn add(&mut self, src: *mut PollSrc) {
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
        /// `src` must have been registered with `add` and `(*src).pfd` must still be valid.
        pub unsafe fn del(&mut self, src: *mut PollSrc) {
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
        pub fn wait_and_dispatch<F: FnMut(*mut PollSrc, libc::c_short)>(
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
}

// ---------------------------------------------------------------------------
// Data structures
// ---------------------------------------------------------------------------

const T_READY: c_int = 1;
const T_RUNNING: c_int = 2;
const T_PARKED: c_int = 3;
const T_DONE: c_int = 4;

const STACK_CACHE_CAP: usize = 32;

/// Reactor registration: what to resume when an fd becomes ready.
#[derive(Clone, Copy)]
pub(crate) struct PollSrc {
    task: *mut LlmTask,
    token: c_ulong,
    pfd: *mut libc::pollfd,
}

pub struct LlmTask {
    sp: *mut c_void,
    stack_map: *mut c_void,
    stack_map_size: usize,
    fn_: raw::TaskFn,
    arg: *mut c_void,
    data: *mut c_void,
    carrier: &'static LlmCarrier,
    state: c_int,
    // Timer heap entries still referencing this task. A task can finish while
    // an entry from an earlier park (woken early by fd readiness) is still
    // queued, so the struct outlives the task until the last entry is popped.
    timer_refs: c_int,
    park_token: c_ulong,
    wake_reason: c_int, // 1 woken, 0 timeout
    // Saved per-task C thread-locals (trap stack, panic msg, last error, OTel ids).
    tls: raw::LlmTaskTls,
    otel_stack: OtelStack,
    san_fake: *mut c_void, // ASan fake-stack handle while switched out
}

#[derive(Clone, Copy)]
struct TimerEntry {
    deadline: c_long,
    task: *mut LlmTask,
    token: c_ulong,
}

impl PartialEq for TimerEntry {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline
    }
}
impl Eq for TimerEntry {}
impl PartialOrd for TimerEntry {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrd> {
        Some(self.cmp(other))
    }
}
impl Ord for TimerEntry {
    fn cmp(&self, other: &Self) -> CmpOrd {
        self.deadline.cmp(&other.deadline)
    }
}

struct CarrierInbox {
    spawns: VecDeque<*mut LlmTask>,
    wakes: VecDeque<(*mut LlmTask, c_ulong)>,
}

// SAFETY: task pointers in `CarrierInbox` are transferred across threads under `Mutex`.
unsafe impl Send for CarrierInbox {}

struct CarrierLocal {
    sched_sp: *mut c_void,
    current: *mut LlmTask,
    run_queue: VecDeque<*mut LlmTask>,
    scratch_spawns: VecDeque<*mut LlmTask>,
    scratch_wakes: VecDeque<(*mut LlmTask, c_ulong)>,
    reactor: sys::Reactor,
    timers: BinaryHeap<Reverse<TimerEntry>>,
    // Stack cache, so short-lived connection tasks do not mmap per request.
    stack_cache: Vec<*mut c_void>,
    // Scheduler stack bounds, learned on the first switch into a task (ASan).
    sched_stack_bottom: *const c_void,
    sched_stack_size: usize,
    sched_san_fake: *mut c_void,
}

struct LlmCarrier {
    index: c_int,
    // Cross-thread wakeups and spawns.
    inbox: Mutex<CarrierInbox>,
    wake: sys::ReactorWake,
    // Owned exclusively by this carrier's OS thread (`TL_CARRIER == Some(self)`).
    local: UnsafeCell<CarrierLocal>,
}

// SAFETY: `local` is only accessed on this carrier's own OS thread; all shared fields are Sync.
unsafe impl Sync for LlmCarrier {}

impl LlmCarrier {
    /// Runs `f` on this carrier's thread-local state. Caller must be on this
    /// carrier's thread and must NOT context-switch (`llm_ctx_swap`) inside `f`.
    #[inline]
    unsafe fn with_local<R>(&self, f: impl FnOnce(&mut CarrierLocal) -> R) -> R {
        f(&mut *self.local.get())
    }
}

static G_CARRIERS: OnceLock<&'static [LlmCarrier]> = OnceLock::new();
static G_RR: AtomicU32 = AtomicU32::new(0);
static G_LIVE_TASKS: AtomicI64 = AtomicI64::new(0);
static G_STACK_SIZE: AtomicUsize = AtomicUsize::new(0);
static G_PAGE: AtomicUsize = AtomicUsize::new(4096);
static G_PANIC_HOOK: Mutex<Option<raw::TaskPanicHookFn>> = Mutex::new(None);

thread_local! {
    static TL_CARRIER: Cell<Option<&'static LlmCarrier>> = const { Cell::new(None) };
}

#[inline]
fn tl_carrier() -> Option<&'static LlmCarrier> {
    TL_CARRIER.with(Cell::get)
}

#[inline]
pub(crate) fn with_current_task_otel_stack<R>(f: impl FnOnce(&mut OtelStack) -> R) -> Option<R> {
    let c = tl_carrier()?;
    // SAFETY: `c` is this carrier thread's own `LlmCarrier`; `current` runs exclusively here
    // and `f` does not context-switch.
    unsafe {
        let t = (*c.local.get()).current;
        if t.is_null() { None } else { Some(f(&mut (*t).otel_stack)) }
    }
}

#[no_mangle]
pub extern "C" fn llm_monotonic_ns() -> c_long {
    sys::monotonic_ns()
}

#[no_mangle]
pub extern "C" fn llm_in_task() -> c_int {
    c_int::from(!llm_task_current().is_null())
}

#[no_mangle]
pub extern "C" fn llm_task_current() -> *mut LlmTask {
    // SAFETY: `TL_CARRIER` points to this carrier thread's own `LlmCarrier`.
    tl_carrier().map_or(null_mut(), |c| unsafe { (*c.local.get()).current })
}

#[no_mangle]
pub extern "C" fn llm_task_carrier_count() -> c_int {
    G_CARRIERS.get().map_or(0, |cs| cs.len() as c_int)
}

#[no_mangle]
pub extern "C" fn llm_task_carrier_index() -> c_int {
    tl_carrier().map_or(-1, |c| c.index)
}

#[no_mangle]
pub extern "C" fn llm_task_get_data(t: *mut LlmTask) -> *mut c_void {
    // SAFETY: caller provides null or a live `LlmTask` pointer.
    unsafe { if t.is_null() { null_mut() } else { (*t).data } }
}

#[no_mangle]
pub extern "C" fn llm_task_set_data(t: *mut LlmTask, data: *mut c_void) {
    // SAFETY: caller provides null or a live `LlmTask` pointer owned by this carrier.
    unsafe {
        if !t.is_null() {
            (*t).data = data;
        }
    }
}

#[no_mangle]
pub extern "C" fn llm_task_live_count() -> c_long {
    G_LIVE_TASKS.load(Ordering::SeqCst) as c_long
}

#[no_mangle]
pub extern "C" fn llm_task_set_panic_hook(hook: Option<raw::TaskPanicHookFn>) {
    *G_PANIC_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = hook;
}

fn env_long(name: &str, dflt: i64, lo: i64, hi: i64) -> i64 {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => match v.parse::<i64>() {
            Ok(n) if n >= lo && n <= hi => n,
            _ => dflt,
        },
        _ => dflt,
    }
}

// ---------------------------------------------------------------------------
// Scheduling, timers, and stack cache (carrier-local helpers)
// ---------------------------------------------------------------------------

impl CarrierLocal {
    unsafe fn enqueue(&mut self, t: *mut LlmTask) {
        (*t).state = T_READY;
        self.run_queue.push_back(t);
    }

    unsafe fn resume_parked(&mut self, t: *mut LlmTask, token: c_ulong, reason: c_int) {
        if (*t).state != T_PARKED || (*t).park_token != token {
            return; // stale
        }
        (*t).wake_reason = reason;
        self.enqueue(t);
    }

    unsafe fn timer_push(&mut self, deadline: c_long, t: *mut LlmTask, token: c_ulong) {
        (*t).timer_refs += 1;
        self.timers.push(Reverse(TimerEntry { deadline, task: t, token }));
    }

    /// Drops heap entries whose park already ended, so the heap does not grow
    /// with every request that finished before its deadline.
    unsafe fn timer_prune_top(&mut self) {
        while let Some(&Reverse(e)) = self.timers.peek() {
            if (*e.task).state == T_PARKED && (*e.task).park_token == e.token {
                break;
            }
            let Reverse(dead) = self.timers.pop().unwrap();
            self.timer_release(dead.task);
        }
    }

    unsafe fn timer_release(&mut self, t: *mut LlmTask) {
        (*t).timer_refs -= 1;
        if (*t).timer_refs == 0 && (*t).state == T_DONE {
            self.task_free(t);
        }
    }

    unsafe fn stack_alloc(&mut self) -> (*mut c_void, usize) {
        let page = G_PAGE.load(Ordering::Acquire);
        let map_size = G_STACK_SIZE.load(Ordering::Acquire) + page;
        if let Some(m) = self.stack_cache.pop() {
            // The previous task never unwound: unpoison its shadow stack under ASan.
            raw::llm_san_unpoison_region((m as *const u8).add(page) as *const c_void, map_size - page);
            return (m, map_size);
        }
        stack_alloc_fresh()
    }

    unsafe fn task_free(&mut self, t: *mut LlmTask) {
        if !(*t).stack_map.is_null() {
            if self.stack_cache.len() < STACK_CACHE_CAP {
                self.stack_cache.push((*t).stack_map);
            } else {
                sys::stack_munmap((*t).stack_map, (*t).stack_map_size);
            }
            (*t).stack_map = null_mut();
            if !(*t).tls.panic_msg.is_null() {
                raw::free((*t).tls.panic_msg as *mut c_void);
                (*t).tls.panic_msg = null_mut();
            }
            if !(*t).tls.err_msg.is_null() {
                raw::free((*t).tls.err_msg as *mut c_void);
                (*t).tls.err_msg = null_mut();
            }
            G_LIVE_TASKS.fetch_sub(1, Ordering::SeqCst);
        }
        if (*t).timer_refs == 0 {
            drop(Box::from_raw(t));
        }
    }
}

fn stack_alloc_fresh() -> (*mut c_void, usize) {
    let page = G_PAGE.load(Ordering::Acquire);
    let map_size = G_STACK_SIZE.load(Ordering::Acquire) + page;
    let m = sys::stack_mmap(map_size, page);
    if m.is_null() { (null_mut(), 0) } else { (m, map_size) }
}

// ---------------------------------------------------------------------------
// Task lifecycle
// ---------------------------------------------------------------------------

#[inline]
unsafe fn san_to_scheduler(loc: *mut CarrierLocal, t: *mut LlmTask, dying: bool) {
    let save = if dying { null_mut() } else { &mut (*t).san_fake as *mut *mut c_void };
    raw::llm_san_start_switch_fiber(save, (*loc).sched_stack_bottom, (*loc).sched_stack_size);
}

#[inline]
unsafe fn san_back_in_task(loc: *mut CarrierLocal, t: *mut LlmTask) {
    raw::llm_san_finish_switch_fiber(
        (*t).san_fake,
        &mut (*loc).sched_stack_bottom as *mut *const c_void,
        &mut (*loc).sched_stack_size as *mut usize,
    );
}

/// Runs the task body inside `llm_try`'s C `setjmp` root trap.
/// MUST be `extern "C-unwind"` with NO `Drop` locals so `_Unwind_ForcedUnwind`
/// walks cleanly from `llm_panic` up to `llm_try`.
extern "C-unwind" fn task_run_body(arg: *mut c_void) -> c_long {
    // SAFETY: `arg` is the currently executing `LlmTask` whose `fn_` and `arg` were set by `task_new`.
    unsafe {
        let t = arg as *mut LlmTask;
        ((*t).fn_)((*t).arg);
        0
    }
}

extern "C" fn task_panic_fallback(arg: *mut c_void) -> c_long {
    // SAFETY: called by `llm_try` after unwinding a task panic; `arg` is the current `LlmTask`.
    let msg_cstr = unsafe {
        let raw_msg = raw::llm_task_panic_msg_get();
        let msg_cstr = if raw_msg.is_null() { c"Unknown error".as_ptr() } else { raw_msg };
        eprintln!(
            "PANIC in task (task ended, process continues): {}",
            CStr::from_ptr(msg_cstr).to_string_lossy()
        );
        msg_cstr
    };
    let hook = *G_PANIC_HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hook) = hook {
        hook(arg, msg_cstr);
    }
    0
}

extern "C" fn task_trampoline() {
    // SAFETY: entered on a newly initialized task stack switched in by `run_task`.
    unsafe {
        let c = tl_carrier().unwrap();
        let loc = c.local.get();
        let t = (*loc).current;
        san_back_in_task(loc, t);
        raw::llm_try(task_run_body, t as *mut c_void, task_panic_fallback, t as *mut c_void);
        (*t).state = T_DONE;
        san_to_scheduler(loc, t, true);
        raw::llm_ctx_swap(&mut (*t).sp, (*loc).sched_sp);
        std::hint::unreachable_unchecked()
    }
}

unsafe fn task_new(
    carrier: &'static LlmCarrier,
    reuse_local: bool,
    fn_: raw::TaskFn,
    arg: *mut c_void,
) -> *mut LlmTask {
    let (stack_map, stack_map_size) = if reuse_local {
        carrier.with_local(|loc| loc.stack_alloc())
    } else {
        stack_alloc_fresh()
    };
    if stack_map.is_null() {
        return null_mut();
    }
    let page = G_PAGE.load(Ordering::Acquire);
    let sp = raw::llm_ctx_init(
        (stack_map as *mut u8).add(page) as *mut c_void,
        stack_map_size - page,
        task_trampoline,
    );
    let t = Box::into_raw(Box::new(LlmTask {
        sp,
        stack_map,
        stack_map_size,
        fn_,
        arg,
        data: null_mut(),
        carrier,
        state: 0,
        timer_refs: 0,
        park_token: 0,
        wake_reason: 0,
        tls: raw::LlmTaskTls::zeroed(),
        otel_stack: OtelStack::new(),
        san_fake: null_mut(),
    }));
    G_LIVE_TASKS.fetch_add(1, Ordering::SeqCst);
    t
}

unsafe fn run_task(c: &'static LlmCarrier, t: *mut LlmTask) {
    let loc = c.local.get();
    (*loc).current = t;
    (*t).state = T_RUNNING;
    let mut saved_tls = raw::LlmTaskTls::zeroed();
    raw::llm_task_tls_enter(&(*t).tls, &mut saved_tls);

    let page = G_PAGE.load(Ordering::Acquire);
    raw::llm_san_start_switch_fiber(
        &mut (*loc).sched_san_fake,
        ((*t).stack_map as *const u8).add(page) as *const c_void,
        (*t).stack_map_size - page,
    );
    raw::llm_ctx_swap(&mut (*loc).sched_sp, (*t).sp);
    raw::llm_san_finish_switch_fiber((*loc).sched_san_fake, null_mut(), null_mut());

    raw::llm_task_tls_leave(&mut (*t).tls, &saved_tls);
    (*loc).current = null_mut();

    c.with_local(|loc| {
        if (*t).state == T_DONE {
            loc.task_free(t);
        } else if (*t).state == T_RUNNING {
            loc.enqueue(t); // yielded
        }
        // T_PARKED: resumed later by a wake, an fd event or a timer.
    });
}

// ---------------------------------------------------------------------------
// Carrier loop
// ---------------------------------------------------------------------------

fn drain_inbox(c: &'static LlmCarrier) {
    // SAFETY: called only on `c`'s carrier thread; no context switch occurs here.
    unsafe {
        c.with_local(|loc| {
            {
                let mut inbox = c.inbox.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::swap(&mut inbox.spawns, &mut loc.scratch_spawns);
                std::mem::swap(&mut inbox.wakes, &mut loc.scratch_wakes);
            }
            while let Some(t) = loc.scratch_spawns.pop_front() {
                loc.enqueue(t);
            }
            while let Some((t, token)) = loc.scratch_wakes.pop_front() {
                loc.resume_parked(t, token, 1);
            }
        });
    }
}

fn ns_to_poll_timeout(delta_ns: i64) -> c_int {
    if delta_ns <= 0 {
        return 0;
    }
    let ms = (delta_ns.saturating_add(999_999)) / 1_000_000;
    ms.min(c_int::MAX as i64) as c_int
}

fn carrier_main(c: &'static LlmCarrier) {
    TL_CARRIER.with(|cell| cell.set(Some(c)));
    sys::block_async_signals();

    loop {
        drain_inbox(c);
        loop {
            // SAFETY: pops from this carrier's own run queue without switching.
            let next = unsafe { c.with_local(|loc| loc.run_queue.pop_front()) };
            let Some(t) = next else { break };
            // SAFETY: `t` is ready and owned by this carrier.
            unsafe { run_task(c, t) };
        }
        // SAFETY: polls reactor and fires expired timers on this carrier's own thread.
        unsafe {
            c.with_local(|loc| {
                loc.timer_prune_top();
                let timeout_ms: c_int = if let Some(&Reverse(top)) = loc.timers.peek() {
                    let now = sys::monotonic_ns() as i64;
                    ns_to_poll_timeout((top.deadline as i64) - now)
                } else {
                    -1
                };

                let run_q = &mut loc.run_queue;
                loc.reactor.wait_and_dispatch(timeout_ms, |src, rev| {
                    let task = (*src).task;
                    if (*task).state == T_PARKED && (*task).park_token == (*src).token {
                        (*(*src).pfd).revents = rev;
                        (*task).wake_reason = 1;
                        (*task).state = T_READY;
                        run_q.push_back(task);
                    }
                });

                let now = sys::monotonic_ns();
                while let Some(&Reverse(top)) = loc.timers.peek() {
                    if top.deadline > now {
                        break;
                    }
                    let Reverse(e) = loc.timers.pop().unwrap();
                    loc.resume_parked(e.task, e.token, 0);
                    loc.timer_release(e.task);
                }
            });
        }
    }
}

fn ensure_tasks() -> &'static [LlmCarrier] {
    G_CARRIERS.get_or_init(|| {
        let ncpu = std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(1);
        let ncar = env_long("LLM_CARRIERS", ncpu.min(64), 1, 256) as usize;
        let page = sys::page_size();
        G_PAGE.store(page, Ordering::Release);
        // Default stack reservation: 8 MiB, matching the pthread default the
        // llm_fork pool and the main thread run with. Only touched pages are
        // committed. Under vm.overcommit_memory=2 lower it with LLM_TASK_STACK_KB.
        let kb = env_long("LLM_TASK_STACK_KB", 8192, 64, 1 << 20) as usize;
        let stack_size = (kb * 1024 + page - 1) & !(page - 1);
        G_STACK_SIZE.store(stack_size, Ordering::Release);

        let mut carriers = Vec::with_capacity(ncar);
        for i in 0..ncar {
            let (reactor, wake) = sys::Reactor::new();
            carriers.push(LlmCarrier {
                index: i as c_int,
                inbox: Mutex::new(CarrierInbox {
                    spawns: VecDeque::new(),
                    wakes: VecDeque::new(),
                }),
                wake,
                local: UnsafeCell::new(CarrierLocal {
                    sched_sp: null_mut(),
                    current: null_mut(),
                    run_queue: VecDeque::new(),
                    scratch_spawns: VecDeque::new(),
                    scratch_wakes: VecDeque::new(),
                    reactor,
                    timers: BinaryHeap::new(),
                    stack_cache: Vec::with_capacity(STACK_CACHE_CAP),
                    sched_stack_bottom: null(),
                    sched_stack_size: 0,
                    sched_san_fake: null_mut(),
                }),
            });
        }
        let leaked: &'static [LlmCarrier] = Box::leak(carriers.into_boxed_slice());
        for c in leaked {
            let _ = std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || carrier_main(c));
        }
        leaked
    })
}

#[no_mangle]
pub extern "C" fn llm_task_spawn_on(
    carrier: c_int,
    fn_: raw::TaskFn,
    arg: *mut c_void,
) -> *mut LlmTask {
    let carriers = ensure_tasks();
    let idx = (carrier as u32) as usize % carriers.len();
    let c = &carriers[idx];
    let same = tl_carrier().is_some_and(|cur| std::ptr::eq(cur, c));
    // SAFETY: `c` is permanently allocated; `same` guarantees we are on `c`'s thread.
    let t = unsafe { task_new(c, same, fn_, arg) };
    if t.is_null() {
        return null_mut();
    }
    if same {
        // SAFETY: executing on `c`'s thread; `enqueue` does not context-switch.
        unsafe { c.with_local(|loc| loc.enqueue(t)) };
    } else {
        {
            let mut inbox = c.inbox.lock().unwrap_or_else(|e| e.into_inner());
            inbox.spawns.push_back(t);
        }
        c.wake.notify();
    }
    t
}

#[no_mangle]
pub extern "C" fn llm_task_spawn(fn_: raw::TaskFn, arg: *mut c_void) -> *mut LlmTask {
    let carriers = ensure_tasks();
    if let Some(cur) = tl_carrier() {
        return llm_task_spawn_on(cur.index, fn_, arg);
    }
    let idx = (G_RR.fetch_add(1, Ordering::SeqCst) as usize) % carriers.len();
    llm_task_spawn_on(idx as c_int, fn_, arg)
}

// ---------------------------------------------------------------------------
// Park / wake / yield / sleep
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn llm_task_prepare_park() -> c_ulong {
    let t = llm_task_current();
    if t.is_null() {
        return 0;
    }
    // SAFETY: `t` is the current task on this carrier thread.
    unsafe {
        (*t).park_token = (*t).park_token.wrapping_add(1);
        (*t).park_token
    }
}

#[no_mangle]
pub extern "C" fn llm_task_park(deadline_ns: c_long) -> c_int {
    // SAFETY: called only from inside a running task on its pinned carrier thread.
    unsafe {
        let c = tl_carrier().unwrap();
        let loc = c.local.get();
        let t = (*loc).current;
        if deadline_ns > 0 {
            c.with_local(|l| l.timer_push(deadline_ns, t, (*t).park_token));
        }
        (*t).state = T_PARKED;
        (*t).wake_reason = 0;
        san_to_scheduler(loc, t, false);
        raw::llm_ctx_swap(&mut (*t).sp, (*loc).sched_sp);
        san_back_in_task(loc, t);
        // Resumed on the same carrier (tasks are pinned).
        (*t).wake_reason
    }
}

#[no_mangle]
pub extern "C" fn llm_task_wake(t: *mut LlmTask, token: c_ulong) {
    // SAFETY: caller guarantees `t` is a valid task pointer.
    let c = unsafe { (*t).carrier };
    if tl_carrier().is_some_and(|cur| std::ptr::eq(cur, c)) {
        // SAFETY: executing on `t`'s own carrier thread; no switch occurs here.
        unsafe { c.with_local(|loc| loc.resume_parked(t, token, 1)) };
        return;
    }
    {
        let mut inbox = c.inbox.lock().unwrap_or_else(|e| e.into_inner());
        inbox.wakes.push_back((t, token));
    }
    c.wake.notify();
}

#[no_mangle]
pub extern "C" fn llm_task_yield() {
    let Some(c) = tl_carrier() else {
        std::thread::yield_now();
        return;
    };
    // SAFETY: executing on `c`'s carrier thread; switches to scheduler if inside a task.
    unsafe {
        let loc = c.local.get();
        let t = (*loc).current;
        if t.is_null() {
            std::thread::yield_now();
            return;
        }
        san_to_scheduler(loc, t, false);
        raw::llm_ctx_swap(&mut (*t).sp, (*loc).sched_sp); // state stays RUNNING -> re-enqueued
        san_back_in_task(loc, t);
    }
}

#[no_mangle]
pub extern "C" fn llm_task_sleep_ns(ns: c_long) {
    if llm_in_task() == 0 {
        if ns > 0 {
            std::thread::sleep(Duration::from_nanos(ns as u64));
        }
        return;
    }
    let target = sys::monotonic_ns().wrapping_add(ns);
    llm_task_prepare_park();
    while llm_task_park(target) != 0 {
        llm_task_prepare_park();
    }
}

// ---------------------------------------------------------------------------
// fd waits
// ---------------------------------------------------------------------------

pub fn wait_fds(fds: &mut [libc::pollfd], deadline_ns: i64) -> i32 {
    if fds.is_empty() {
        return 0;
    }
    let count = fds.len();
    for p in fds.iter_mut() {
        p.revents = 0;
    }
    if llm_in_task() == 0 {
        loop {
            let timeout = if deadline_ns > 0 {
                let d = deadline_ns - (sys::monotonic_ns() as i64);
                if d <= 0 {
                    return 0;
                }
                ns_to_poll_timeout(d)
            } else {
                -1
            };
            let r = sys::poll_fds(fds, timeout);
            if r < 0 && sys::last_errno() == libc::EINTR {
                continue;
            }
            return r as i32;
        }
    }
    // Fast path: already ready? Avoids a reactor round trip for buffered sockets.
    let ready = sys::poll_fds(fds, 0);
    if ready != 0 {
        return ready as i32;
    }
    if deadline_ns > 0 && deadline_ns <= sys::monotonic_ns() as i64 {
        return 0;
    }

    let fds_ptr = fds.as_mut_ptr();
    // SAFETY: executing inside a task on its pinned carrier; `PollSrc` array stays pinned on
    // this task's stack across `llm_task_park` and is unregistered before `fds` is read again.
    let woke = unsafe {
        let c = tl_carrier().unwrap();
        let t = (*c.local.get()).current;
        let token = llm_task_prepare_park();
        let mut stack_srcs = [PollSrc { task: t, token, pfd: null_mut() }; 8];
        let mut heap_srcs: Vec<PollSrc> = Vec::new();
        let srcs: &mut [PollSrc] = if count <= 8 {
            &mut stack_srcs[..count]
        } else {
            heap_srcs.resize(count, PollSrc { task: t, token, pfd: null_mut() });
            &mut heap_srcs[..]
        };
        c.with_local(|loc| {
            for (i, s) in srcs.iter_mut().enumerate() {
                s.task = t;
                s.token = token;
                s.pfd = fds_ptr.add(i);
                loc.reactor.add(s as *mut PollSrc);
            }
        });
        let woke = llm_task_park(deadline_ns as c_long);
        c.with_local(|loc| {
            for s in srcs.iter_mut() {
                loc.reactor.del(s as *mut PollSrc);
            }
        });
        woke
    };
    if woke == 0 {
        return 0;
    }
    let ready_cnt = fds.iter().filter(|p| p.revents != 0).count() as i32;
    if ready_cnt == 0 {
        // Woken by an event whose revents landed on a sibling registration
        // that has since been removed; re-check readiness directly.
        return sys::poll_fds(fds, 0) as i32;
    }
    ready_cnt
}

#[no_mangle]
pub extern "C" fn llm_wait_fds(fds: *mut libc::pollfd, n: c_int, deadline_ns: c_long) -> c_int {
    if n <= 0 || fds.is_null() {
        return 0;
    }
    // SAFETY: caller provides `n` valid writable `pollfd` entries for the duration of this call.
    let slice = unsafe { std::slice::from_raw_parts_mut(fds, n as usize) };
    wait_fds(slice, deadline_ns as i64) as c_int
}

#[no_mangle]
pub extern "C" fn llm_wait_fd(fd: c_int, events: c_int, deadline_ns: c_long) -> c_int {
    let mut p = [libc::pollfd {
        fd,
        events: ((if (events & LLM_WAIT_READ) != 0 { libc::POLLIN } else { 0 })
            | (if (events & LLM_WAIT_WRITE) != 0 { libc::POLLOUT } else { 0 }))
            as libc::c_short,
        revents: 0,
    }];
    let r = wait_fds(&mut p, deadline_ns as i64);
    if r <= 0 {
        return r as c_int;
    }
    let mut mask: c_int = 0;
    if (p[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
        mask |= LLM_WAIT_READ;
    }
    if (p[0].revents & (libc::POLLOUT | libc::POLLHUP | libc::POLLERR)) != 0 {
        mask |= LLM_WAIT_WRITE;
    }
    if mask != 0 { mask } else { LLM_WAIT_READ }
}

// ---------------------------------------------------------------------------
// Safe Rust task-aware Mutex & WaitQueue (zero unsafe)
// ---------------------------------------------------------------------------

/// Standard mutex wrapper paired with [`TaskWaitQueue`].
pub struct TaskMutex<T>(Mutex<T>);

impl<T> TaskMutex<T> {
    pub const fn new(value: T) -> Self {
        TaskMutex(Mutex::new(value))
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

enum RustWaiter {
    Task { task: usize, token: c_ulong },
    Thread(Arc<(Mutex<bool>, Condvar)>),
}

/// Safe task-aware FIFO wait queue paired with a [`TaskMutex`].
pub struct TaskWaitQueue {
    waiters: Mutex<VecDeque<RustWaiter>>,
}

impl TaskWaitQueue {
    pub const fn new() -> Self {
        TaskWaitQueue { waiters: Mutex::new(VecDeque::new()) }
    }

    /// Releases `guard` on `lock` while waiting (parking the current task or
    /// blocking an OS thread) and re-acquires `lock` before returning
    /// `(guard, signaled)`.
    pub fn wait<'a, T>(
        &self,
        lock: &'a TaskMutex<T>,
        guard: MutexGuard<'a, T>,
        deadline_ns: i64,
    ) -> (MutexGuard<'a, T>, bool) {
        if llm_in_task() != 0 {
            let task = llm_task_current() as usize;
            let token = llm_task_prepare_park();
            {
                let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
                q.push_back(RustWaiter::Task { task, token });
            }
            drop(guard);
            let _ = llm_task_park(deadline_ns as c_long);
            let guard = lock.lock();
            let removed = {
                let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
                let pos = q
                    .iter()
                    .position(|w| matches!(w, RustWaiter::Task { task: t, token: tk } if *t == task && *tk == token));
                if let Some(i) = pos {
                    q.remove(i);
                }
                if q.is_empty() {
                    *q = VecDeque::new();
                }
                pos.is_some()
            };
            return (guard, !removed);
        }

        let entry = Arc::new((Mutex::new(false), Condvar::new()));
        {
            let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(RustWaiter::Thread(Arc::clone(&entry)));
        }
        drop(guard);
        {
            let mut sig = entry.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*sig {
                if deadline_ns > 0 {
                    let rem = deadline_ns - (sys::monotonic_ns() as i64);
                    if rem <= 0 {
                        break;
                    }
                    let (g, _) = entry
                        .1
                        .wait_timeout(sig, Duration::from_nanos(rem as u64))
                        .unwrap_or_else(|e| e.into_inner());
                    sig = g;
                } else {
                    sig = entry.1.wait(sig).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        let guard = lock.lock();
        let signaled = *entry.0.lock().unwrap_or_else(|e| e.into_inner());
        let removed = if signaled {
            false
        } else {
            let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            let pos = q
                .iter()
                .position(|w| matches!(w, RustWaiter::Thread(p) if Arc::ptr_eq(p, &entry)));
            if let Some(i) = pos {
                q.remove(i);
            }
            if q.is_empty() {
                *q = VecDeque::new();
            }
            pos.is_some()
        };
        (guard, signaled || !removed)
    }

    /// Wakes one waiter (FIFO). Caller must hold the associated [`TaskMutex`].
    pub fn signal<T>(&self, _guard: &MutexGuard<'_, T>) -> bool {
        let waiter = {
            let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            let w = q.pop_front();
            if q.is_empty() {
                *q = VecDeque::new();
            }
            w
        };
        match waiter {
            Some(RustWaiter::Task { task, token }) => {
                llm_task_wake(task as *mut LlmTask, token);
                true
            }
            Some(RustWaiter::Thread(entry)) => {
                let mut sig = entry.0.lock().unwrap_or_else(|e| e.into_inner());
                *sig = true;
                entry.1.notify_one();
                true
            }
            None => false,
        }
    }

    /// Wakes all waiters. Caller must hold the associated [`TaskMutex`].
    pub fn broadcast<T>(&self, guard: &MutexGuard<'_, T>) {
        while self.signal(guard) {}
    }
}

// ---------------------------------------------------------------------------
// Wait queues
// ---------------------------------------------------------------------------

struct LlmWaiter {
    task: *mut LlmTask,
    token: c_ulong,
    cond: libc::pthread_cond_t,
    is_thread: bool,
    signaled: bool,
    next: *mut LlmWaiter,
}

unsafe fn waitq_remove(q: *mut raw::LlmWaitQueue, target: *mut LlmWaiter) {
    let mut prev: *mut LlmWaiter = null_mut();
    let mut it = (*q).head as *mut LlmWaiter;
    while !it.is_null() {
        if it == target {
            if !prev.is_null() {
                (*prev).next = (*it).next;
            } else {
                (*q).head = (*it).next as *mut c_void;
            }
            if (*q).tail as *mut LlmWaiter == it {
                (*q).tail = prev as *mut c_void;
            }
            return;
        }
        prev = it;
        it = (*it).next;
    }
}

#[no_mangle]
pub extern "C" fn llm_waitq_wait(
    q: *mut raw::LlmWaitQueue,
    m: *mut libc::pthread_mutex_t,
    deadline_ns: c_long,
) -> c_int {
    // SAFETY: caller holds `m` protecting `q`; `w_cell` remains pinned on stack until removed.
    unsafe {
        let mut w_cell = UnsafeCell::new(LlmWaiter {
            task: null_mut(),
            token: 0,
            cond: libc::PTHREAD_COND_INITIALIZER,
            is_thread: false,
            signaled: false,
            next: null_mut(),
        });
        let w = w_cell.get();
        if !(*q).tail.is_null() {
            (*((*q).tail as *mut LlmWaiter)).next = w;
        } else {
            (*q).head = w as *mut c_void;
        }
        (*q).tail = w as *mut c_void;

        if llm_in_task() != 0 {
            (*w).task = llm_task_current();
            (*w).token = llm_task_prepare_park();
            libc::pthread_mutex_unlock(m);
            llm_task_park(deadline_ns);
            libc::pthread_mutex_lock(m);
        } else {
            (*w).is_thread = true;
            libc::pthread_cond_init(&mut (*w).cond, null());
            while !(*w).signaled {
                if deadline_ns > 0 {
                    let d = (deadline_ns as i64) - (sys::monotonic_ns() as i64);
                    if d <= 0 {
                        break;
                    }
                    let mut ts: libc::timespec = std::mem::zeroed();
                    libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts);
                    let ns = (ts.tv_nsec as i64) + (d % 1_000_000_000);
                    ts.tv_sec = ((ts.tv_sec as i64) + d / 1_000_000_000 + ns / 1_000_000_000) as _;
                    ts.tv_nsec = (ns % 1_000_000_000) as c_long;
                    libc::pthread_cond_timedwait(&mut (*w).cond, m, &ts);
                } else {
                    libc::pthread_cond_wait(&mut (*w).cond, m);
                }
            }
            libc::pthread_cond_destroy(&mut (*w).cond);
        }
        let signaled = (*w).signaled;
        if !signaled {
            waitq_remove(q, w);
        }
        let _ = &mut w_cell; // keep stack slot alive until waitq_remove finishes
        c_int::from(signaled)
    }
}

#[no_mangle]
pub extern "C" fn llm_waitq_signal(q: *mut raw::LlmWaitQueue) -> c_int {
    // SAFETY: caller holds the mutex protecting `q`.
    unsafe {
        let w = (*q).head as *mut LlmWaiter;
        if w.is_null() {
            return 0;
        }
        (*q).head = (*w).next as *mut c_void;
        if (*q).head.is_null() {
            (*q).tail = null_mut();
        }
        (*w).signaled = true;
        if (*w).is_thread {
            libc::pthread_cond_signal(&mut (*w).cond);
        } else {
            llm_task_wake((*w).task, (*w).token);
        }
        1
    }
}

#[no_mangle]
pub extern "C" fn llm_waitq_broadcast(q: *mut raw::LlmWaitQueue) {
    while llm_waitq_signal(q) != 0 {}
}

// ---------------------------------------------------------------------------
// Blocking pool
// ---------------------------------------------------------------------------

type BlockingFn = extern "C" fn(*mut c_void) -> c_long;

struct BlockingJob {
    run: fn(*mut c_void),
    arg: *mut c_void,
    task: *mut LlmTask,
    token: c_ulong,
}

// SAFETY: `arg` points to a stack slot pinned on the parked task's stack until the
// worker invokes `run(arg)` and calls `llm_task_wake`, after which the worker never accesses it.
unsafe impl Send for BlockingJob {}

static G_BLK_Q: Mutex<VecDeque<BlockingJob>> = Mutex::new(VecDeque::new());
static G_BLK_CV: Condvar = Condvar::new();
static G_BLK_ONCE: Once = Once::new();

fn blocking_worker() {
    sys::block_async_signals();
    loop {
        let job = {
            let mut q = G_BLK_Q.lock().unwrap_or_else(|e| e.into_inner());
            while q.is_empty() {
                q = G_BLK_CV.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            q.pop_front().unwrap()
        };
        (job.run)(job.arg);
        llm_task_wake(job.task, job.token);
    }
}

fn ensure_blocking_pool() {
    G_BLK_ONCE.call_once(|| {
        let n = env_long("LLM_BLOCKING_THREADS", 4, 1, 256) as usize;
        for _ in 0..n {
            let _ = std::thread::Builder::new().spawn(blocking_worker);
        }
    });
}

/// Runs `f` on the blocking pool (disk I/O, DNS); inside a task the task parks.
pub fn blocking<F: FnOnce() -> R, R>(f: F) -> R {
    if llm_in_task() == 0 {
        return f();
    }
    ensure_blocking_pool();
    struct Slot<F, R> {
        f: Option<F>,
        r: Option<R>,
        panicked: bool,
    }
    fn run_slot<F: FnOnce() -> R, R>(p: *mut c_void) {
        // SAFETY: `p` points to the parked task's stack-pinned `Slot<F, R>`.
        let slot = unsafe { &mut *(p as *mut Slot<F, R>) };
        let f = slot.f.take().unwrap();
        match catch_unwind(AssertUnwindSafe(f)) {
            Ok(r) => slot.r = Some(r),
            Err(_) => slot.panicked = true,
        }
    }
    let mut slot = Slot { f: Some(f), r: None, panicked: false };
    let job = BlockingJob {
        run: run_slot::<F, R>,
        arg: &mut slot as *mut Slot<F, R> as *mut c_void,
        task: llm_task_current(),
        token: llm_task_prepare_park(),
    };
    {
        let mut q = G_BLK_Q.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back(job);
        G_BLK_CV.notify_one();
    }
    while llm_task_park(0) == 0 {}
    if slot.panicked {
        panic!("blocking operation panicked");
    }
    slot.r.unwrap()
}

#[no_mangle]
pub extern "C" fn llm_rt_blocking(fn_: BlockingFn, arg: *mut c_void) -> c_long {
    blocking(|| fn_(arg))
}

#[cfg(feature = "stubs")]
pub mod stubs {
    use std::ffi::{c_char, c_long, c_void};
    macro_rules! stub {
        ($($name:ident ( $($a:ident : $t:ty),* ) -> $r:ty;)*) => {
            $(#[no_mangle] pub extern "C" fn $name($(_: $t),*) -> $r { panic!(concat!("C runtime stub called: ", stringify!($name))) })*
        };
    }
    stub! {
        llm_ctx_swap(a: *mut *mut c_void, b: *mut c_void) -> ();
        llm_ctx_init(a: *mut c_void, b: usize, c: extern "C" fn()) -> *mut c_void;
        llm_try(a: super::raw::TryBodyFn, b: *mut c_void, c: super::raw::TryFallbackFn, d: *mut c_void) -> c_long;
        llm_san_start_switch_fiber(a: *mut *mut c_void, b: *const c_void, c: usize) -> ();
        llm_san_finish_switch_fiber(a: *mut c_void, b: *mut *const c_void, c: *mut usize) -> ();
        llm_san_unpoison_region(a: *const c_void, b: usize) -> ();
        llm_task_tls_enter(a: *const super::raw::LlmTaskTls, b: *mut super::raw::LlmTaskTls) -> ();
        llm_task_tls_leave(a: *mut super::raw::LlmTaskTls, b: *const super::raw::LlmTaskTls) -> ();
        llm_task_panic_msg_get() -> *const c_char;
        llm_otel_get_ids(a: *mut c_long, b: *mut c_long) -> ();
        llm_otel_set_ids(a: c_long, b: c_long) -> ();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_and_timeout_conversion() {
        let t0 = llm_monotonic_ns();
        let t1 = llm_monotonic_ns();
        assert!(t1 >= t0);
        assert_eq!(llm_in_task(), 0);
        assert_eq!(ns_to_poll_timeout(-10), 0);
        assert_eq!(ns_to_poll_timeout(1), 1);
        assert_eq!(ns_to_poll_timeout(1_000_000), 1);
        assert_eq!(ns_to_poll_timeout(1_000_001), 2);
    }

    #[test]
    fn wait_fd_outside_task_on_pipe() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;
        let (rx, mut tx) = UnixStream::pair().unwrap();
        let dl = llm_monotonic_ns() + 20_000_000;
        assert_eq!(llm_wait_fd(rx.as_raw_fd(), LLM_WAIT_READ, dl), 0);
        tx.write_all(b"x").unwrap();
        let mask = llm_wait_fd(rx.as_raw_fd(), LLM_WAIT_READ, llm_monotonic_ns() + 500_000_000);
        assert_eq!(mask, LLM_WAIT_READ);
    }

    #[test]
    fn waitq_between_os_threads() {
        let sh = Arc::new((TaskMutex::new(false), TaskWaitQueue::new()));
        let sh2 = sh.clone();
        let th = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut ready = sh2.0.lock();
            *ready = true;
            sh2.1.signal(&ready);
        });
        let mut ready = sh.0.lock();
        let dl = llm_monotonic_ns() as i64 + 2_000_000_000;
        while !*ready {
            let ok;
            (ready, ok) = sh.1.wait(&sh.0, ready, dl);
            assert!(ok);
        }
        drop(ready);
        th.join().unwrap();
    }

    #[test]
    fn otel_stack_push_pop_and_blocking_outside_task() {
        let mut s = OtelStack::new();
        s.push(10, 20);
        s.push(30, 40);
        let f2 = s.pop().unwrap();
        assert_eq!((f2.trace_id, f2.span_id), (30, 40));
        let f1 = s.pop().unwrap();
        assert_eq!((f1.trace_id, f1.span_id), (10, 20));
        assert!(s.pop().is_none());

        extern "C" fn dbl(p: *mut c_void) -> c_long {
            (p as c_long) * 2
        }
        assert_eq!(llm_rt_blocking(dbl, 21 as *mut c_void), 42);
    }
}
