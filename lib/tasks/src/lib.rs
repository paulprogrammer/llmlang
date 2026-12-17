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

use llm_rt_sys as rt;
use llm_rt_sys::raw;
use otel::OtelStack;
use std::cell::{Cell, UnsafeCell};
use std::cmp::{Ordering as CmpOrd, Reverse};
use std::collections::{BinaryHeap, VecDeque};
use std::ffi::{c_int, c_long, c_ulong, c_void};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, Once};
use std::time::Duration;

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_http;
#[cfg(test)]
extern crate llm_memory;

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

    pub struct Reactor {
        #[cfg(target_os = "linux")]
        epfd: c_int,
        #[cfg(target_os = "linux")]
        wake_fd: c_int,
        #[cfg(not(target_os = "linux"))]
        wake_pipe: [c_int; 2],
        #[cfg(not(target_os = "linux"))]
        psrcs: Vec<*mut PollSrc>,
        #[cfg(not(target_os = "linux"))]
        pfds: Vec<libc::pollfd>,
    }

    impl Reactor {
        pub fn new() -> Self {
            #[cfg(target_os = "linux")]
            // SAFETY: creates epoll instance + eventfd and registers wake_fd with u64 == 0.
            unsafe {
                let epfd = libc::epoll_create1(libc::EPOLL_CLOEXEC);
                let wake_fd = libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC);
                let mut ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: 0 };
                libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, wake_fd, &mut ev);
                Reactor { epfd, wake_fd }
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
                Reactor { wake_pipe, psrcs: Vec::new(), pfds: Vec::new() }
            }
        }

        pub fn notify(&self) {
            #[cfg(target_os = "linux")]
            {
                let one: u64 = 1;
                // SAFETY: writes an 8-byte increment to the nonblocking eventfd.
                let _ = unsafe {
                    libc::write(self.wake_fd, &one as *const u64 as *const c_void, std::mem::size_of::<u64>())
                };
            }
            #[cfg(not(target_os = "linux"))]
            {
                let b: u8 = 1;
                // SAFETY: writes a 1-byte wake token to the nonblocking pipe.
                let _ = unsafe { libc::write(self.wake_pipe[1], &b as *const u8 as *const c_void, 1) };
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
                pf.push(libc::pollfd { fd: self.wake_pipe[0], events: libc::POLLIN, revents: 0 });
                pf.extend_from_slice(&self.pfds);
                let srcs = self.psrcs.clone();
                let n = poll_fds(&mut pf, timeout_ms);
                if n > 0 {
                    if pf[0].revents != 0 {
                        let mut buf = [0u8; 64];
                        // SAFETY: drains the nonblocking self-pipe.
                        let _ = unsafe {
                            libc::read(self.wake_pipe[0], buf.as_mut_ptr() as *mut c_void, buf.len())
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
    carrier: *mut LlmCarrier,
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

struct LlmCarrier {
    index: c_int,
    sched_sp: *mut c_void,
    current: *mut LlmTask,
    run_queue: VecDeque<*mut LlmTask>,
    // Cross-thread wakeups and spawns.
    inbox: Mutex<CarrierInbox>,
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

static G_CARRIERS: AtomicPtr<LlmCarrier> = AtomicPtr::new(null_mut());
static G_NCARRIERS: AtomicI32 = AtomicI32::new(0);
static G_TASKS_ONCE: Once = Once::new();
static G_RR: AtomicU32 = AtomicU32::new(0);
static G_LIVE_TASKS: AtomicI64 = AtomicI64::new(0);
static G_STACK_SIZE: AtomicUsize = AtomicUsize::new(0);
static G_PAGE: AtomicUsize = AtomicUsize::new(4096);
static G_PANIC_HOOK: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TL_CARRIER: Cell<*mut LlmCarrier> = const { Cell::new(null_mut()) };
}

#[inline]
fn tl_carrier() -> *mut LlmCarrier {
    TL_CARRIER.with(Cell::get)
}

#[inline]
pub(crate) unsafe fn current_task_otel_stack<'a>() -> Option<&'a mut OtelStack> {
    let c = tl_carrier();
    if c.is_null() || (*c).current.is_null() {
        return None;
    }
    Some(&mut (*(*c).current).otel_stack)
}

#[no_mangle]
pub extern "C" fn llm_monotonic_ns() -> c_long {
    sys::monotonic_ns()
}

#[no_mangle]
pub extern "C" fn llm_in_task() -> c_int {
    let c = tl_carrier();
    // SAFETY: `TL_CARRIER` is null or points to this carrier thread's pinned `LlmCarrier`.
    c_int::from(!c.is_null() && unsafe { !(*c).current.is_null() })
}

#[no_mangle]
pub extern "C" fn llm_task_current() -> *mut LlmTask {
    let c = tl_carrier();
    // SAFETY: `TL_CARRIER` is null or points to this carrier thread's pinned `LlmCarrier`.
    if c.is_null() { null_mut() } else { unsafe { (*c).current } }
}

#[no_mangle]
pub extern "C" fn llm_task_carrier_count() -> c_int {
    G_NCARRIERS.load(Ordering::Acquire)
}

#[no_mangle]
pub extern "C" fn llm_task_carrier_index() -> c_int {
    let c = tl_carrier();
    // SAFETY: `TL_CARRIER` is null or points to this carrier thread's pinned `LlmCarrier`.
    if c.is_null() { -1 } else { unsafe { (*c).index } }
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
    let addr = match hook {
        Some(f) => f as *const () as usize,
        None => 0,
    };
    G_PANIC_HOOK.store(addr, Ordering::SeqCst);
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
// Scheduling helpers
// ---------------------------------------------------------------------------

unsafe fn run_enqueue(c: &mut LlmCarrier, t: *mut LlmTask) {
    (*t).state = T_READY;
    c.run_queue.push_back(t);
}

unsafe fn resume_parked(c: &mut LlmCarrier, t: *mut LlmTask, token: c_ulong, reason: c_int) {
    if (*t).state != T_PARKED || (*t).park_token != token {
        return; // stale
    }
    (*t).wake_reason = reason;
    run_enqueue(c, t);
}

// ---------------------------------------------------------------------------
// Timer min-heap
// ---------------------------------------------------------------------------

unsafe fn timer_push(c: &mut LlmCarrier, deadline: c_long, t: *mut LlmTask, token: c_ulong) {
    (*t).timer_refs += 1;
    c.timers.push(Reverse(TimerEntry { deadline, task: t, token }));
}

/// Drops heap entries whose park already ended, so the heap does not grow
/// with every request that finished before its deadline.
unsafe fn timer_prune_top(c: &mut LlmCarrier) {
    while let Some(&Reverse(e)) = c.timers.peek() {
        if (*e.task).state == T_PARKED && (*e.task).park_token == e.token {
            break;
        }
        let Reverse(dead) = c.timers.pop().unwrap();
        timer_release(c, dead.task);
    }
}

unsafe fn timer_release(c: &mut LlmCarrier, t: *mut LlmTask) {
    (*t).timer_refs -= 1;
    if (*t).timer_refs == 0 && (*t).state == T_DONE {
        task_free(c, t);
    }
}

// ---------------------------------------------------------------------------
// Stacks
// ---------------------------------------------------------------------------

unsafe fn stack_alloc(c: *mut LlmCarrier) -> (*mut c_void, usize) {
    let page = G_PAGE.load(Ordering::Acquire);
    let map_size = G_STACK_SIZE.load(Ordering::Acquire) + page;
    if !c.is_null() {
        if let Some(m) = (*c).stack_cache.pop() {
            // The previous task never unwound: unpoison its shadow stack under ASan.
            raw::llm_san_unpoison_region((m as *const u8).add(page) as *const c_void, map_size - page);
            return (m, map_size);
        }
    }
    let m = sys::stack_mmap(map_size, page);
    if m.is_null() {
        (null_mut(), 0)
    } else {
        (m, map_size)
    }
}

unsafe fn stack_free(c: *mut LlmCarrier, m: *mut c_void, map_size: usize) {
    if !c.is_null() && (*c).stack_cache.len() < STACK_CACHE_CAP {
        (*c).stack_cache.push(m);
        return;
    }
    sys::stack_munmap(m, map_size);
}

// ---------------------------------------------------------------------------
// Task lifecycle
// ---------------------------------------------------------------------------

#[inline]
unsafe fn san_to_scheduler(c: &LlmCarrier, t: &mut LlmTask, dying: bool) {
    let save = if dying { null_mut() } else { &mut t.san_fake as *mut *mut c_void };
    raw::llm_san_start_switch_fiber(save, c.sched_stack_bottom, c.sched_stack_size);
}

#[inline]
unsafe fn san_back_in_task(c: &mut LlmCarrier, t: &LlmTask) {
    raw::llm_san_finish_switch_fiber(
        t.san_fake,
        &mut c.sched_stack_bottom as *mut *const c_void,
        &mut c.sched_stack_size as *mut usize,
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
    unsafe {
        let t = arg as *mut LlmTask;
        let raw_msg = raw::llm_task_panic_msg_get();
        let msg_cstr = if raw_msg.is_null() { c"Unknown error".as_ptr() } else { raw_msg };
        eprintln!("PANIC in task (task ended, process continues): {}", rt::cstr_lossy(msg_cstr));
        let hook_addr = G_PANIC_HOOK.load(Ordering::SeqCst);
        if hook_addr != 0 {
            let hook: raw::TaskPanicHookFn = std::mem::transmute(hook_addr);
            hook(t as *mut c_void, msg_cstr);
        }
        0
    }
}

extern "C" fn task_trampoline() {
    // SAFETY: entered on a newly initialized task stack switched in by `run_task`.
    unsafe {
        let c = tl_carrier();
        let t = (*c).current;
        san_back_in_task(&mut *c, &*t);
        raw::llm_try(task_run_body, t as *mut c_void, task_panic_fallback, t as *mut c_void);
        task_finish();
    }
}

unsafe fn task_finish() -> ! {
    let c = tl_carrier();
    let t = (*c).current;
    (*t).state = T_DONE;
    san_to_scheduler(&*c, &mut *t, true);
    raw::llm_ctx_swap(&mut (*t).sp, (*c).sched_sp);
    std::hint::unreachable_unchecked()
}

unsafe fn task_new(c: *mut LlmCarrier, fn_: raw::TaskFn, arg: *mut c_void) -> *mut LlmTask {
    let (stack_map, stack_map_size) = stack_alloc(c);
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
        carrier: c,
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

unsafe fn task_free(c: *mut LlmCarrier, t: *mut LlmTask) {
    if !(*t).stack_map.is_null() {
        stack_free(c, (*t).stack_map, (*t).stack_map_size);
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

unsafe fn run_task(c: &mut LlmCarrier, t: *mut LlmTask) {
    c.current = t;
    (*t).state = T_RUNNING;
    let mut saved_tls = raw::LlmTaskTls::zeroed();
    raw::llm_task_tls_enter(&(*t).tls, &mut saved_tls);

    let page = G_PAGE.load(Ordering::Acquire);
    raw::llm_san_start_switch_fiber(
        &mut c.sched_san_fake,
        ((*t).stack_map as *const u8).add(page) as *const c_void,
        (*t).stack_map_size - page,
    );
    raw::llm_ctx_swap(&mut c.sched_sp, (*t).sp);
    raw::llm_san_finish_switch_fiber(c.sched_san_fake, null_mut(), null_mut());

    raw::llm_task_tls_leave(&mut (*t).tls, &saved_tls);
    c.current = null_mut();

    if (*t).state == T_DONE {
        task_free(c as *mut LlmCarrier, t);
    } else if (*t).state == T_RUNNING {
        run_enqueue(c, t); // yielded
    }
    // T_PARKED: resumed later by a wake, an fd event or a timer.
}

// ---------------------------------------------------------------------------
// Carrier loop
// ---------------------------------------------------------------------------

fn drain_inbox(c: &mut LlmCarrier) {
    {
        let mut inbox = c.inbox.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::swap(&mut inbox.spawns, &mut c.scratch_spawns);
        std::mem::swap(&mut inbox.wakes, &mut c.scratch_wakes);
    }
    while let Some(t) = c.scratch_spawns.pop_front() {
        // SAFETY: `t` was allocated by `task_new` and sent to this carrier.
        unsafe { run_enqueue(c, t) };
    }
    while let Some((t, token)) = c.scratch_wakes.pop_front() {
        // SAFETY: `t` belongs to this carrier; `token` filters stale wakeups.
        unsafe { resume_parked(c, t, token, 1) };
    }
}

fn ns_to_poll_timeout(delta_ns: i64) -> c_int {
    if delta_ns <= 0 {
        return 0;
    }
    let ms = (delta_ns.saturating_add(999_999)) / 1_000_000;
    ms.min(c_int::MAX as i64) as c_int
}

fn carrier_main(c_ptr: *mut LlmCarrier) {
    TL_CARRIER.with(|cell| cell.set(c_ptr));
    sys::block_async_signals();
    // SAFETY: `c_ptr` points to this carrier's permanently leaked `LlmCarrier` slot.
    let c = unsafe { &mut *c_ptr };

    loop {
        drain_inbox(c);
        while let Some(t) = c.run_queue.pop_front() {
            // SAFETY: `t` is ready and owned by this carrier.
            unsafe { run_task(c, t) };
        }
        // SAFETY: all tasks in `c.timers` belong to this carrier.
        unsafe { timer_prune_top(c) };
        let timeout_ms: c_int = if let Some(&Reverse(top)) = c.timers.peek() {
            let now = sys::monotonic_ns() as i64;
            ns_to_poll_timeout((top.deadline as i64) - now)
        } else {
            -1
        };

        let run_q = &mut c.run_queue;
        c.reactor.wait_and_dispatch(timeout_ms, |src, rev| {
            // SAFETY: `src` is a live `PollSrc` on the parked task's stack until `reactor.del`.
            unsafe {
                let task = (*src).task;
                if (*task).state == T_PARKED && (*task).park_token == (*src).token {
                    (*(*src).pfd).revents = rev;
                    (*task).wake_reason = 1;
                    (*task).state = T_READY;
                    run_q.push_back(task);
                }
            }
        });

        let now = sys::monotonic_ns();
        while let Some(&Reverse(top)) = c.timers.peek() {
            if top.deadline > now {
                break;
            }
            let Reverse(e) = c.timers.pop().unwrap();
            // SAFETY: `e.task` stays allocated while `timer_refs > 0`.
            unsafe {
                resume_parked(c, e.task, e.token, 0);
                timer_release(c, e.task);
            }
        }
    }
}

fn ensure_tasks() {
    G_TASKS_ONCE.call_once(|| {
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
            carriers.push(LlmCarrier {
                index: i as c_int,
                sched_sp: null_mut(),
                current: null_mut(),
                run_queue: VecDeque::new(),
                inbox: Mutex::new(CarrierInbox {
                    spawns: VecDeque::new(),
                    wakes: VecDeque::new(),
                }),
                scratch_spawns: VecDeque::new(),
                scratch_wakes: VecDeque::new(),
                reactor: sys::Reactor::new(),
                timers: BinaryHeap::new(),
                stack_cache: Vec::with_capacity(STACK_CACHE_CAP),
                sched_stack_bottom: null(),
                sched_stack_size: 0,
                sched_san_fake: null_mut(),
            });
        }
        let ptr = Box::into_raw(carriers.into_boxed_slice()) as *mut LlmCarrier;
        G_CARRIERS.store(ptr, Ordering::Release);
        G_NCARRIERS.store(ncar as c_int, Ordering::Release);

        for i in 0..ncar {
            // SAFETY: `i < ncar` and the carrier slice lives for the duration of the process.
            let c_addr = unsafe { ptr.add(i) } as usize;
            let _ = std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || carrier_main(c_addr as *mut LlmCarrier));
        }
    });
}

#[no_mangle]
pub extern "C" fn llm_task_spawn_on(
    carrier: c_int,
    fn_: raw::TaskFn,
    arg: *mut c_void,
) -> *mut LlmTask {
    ensure_tasks();
    let ncar = G_NCARRIERS.load(Ordering::Acquire) as u32;
    let idx = (carrier as u32) % ncar;
    // SAFETY: `idx < ncar` and `G_CARRIERS` points to a permanently leaked array of `ncar` carriers.
    unsafe {
        let c = G_CARRIERS.load(Ordering::Acquire).add(idx as usize);
        let same = tl_carrier() == c;
        let t = task_new(if same { c } else { null_mut() }, fn_, arg);
        if t.is_null() {
            return null_mut();
        }
        (*t).carrier = c;
        if same {
            run_enqueue(&mut *c, t);
        } else {
            {
                let mut inbox = (*c).inbox.lock().unwrap_or_else(|e| e.into_inner());
                inbox.spawns.push_back(t);
            }
            (*c).reactor.notify();
        }
        t
    }
}

#[no_mangle]
pub extern "C" fn llm_task_spawn(fn_: raw::TaskFn, arg: *mut c_void) -> *mut LlmTask {
    ensure_tasks();
    let cur = tl_carrier();
    if !cur.is_null() {
        // SAFETY: `TL_CARRIER` points to this carrier's live `LlmCarrier`.
        return llm_task_spawn_on(unsafe { (*cur).index }, fn_, arg);
    }
    let ncar = G_NCARRIERS.load(Ordering::Acquire) as u32;
    let idx = G_RR.fetch_add(1, Ordering::SeqCst) % ncar;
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
        let c = tl_carrier();
        let t = (*c).current;
        if deadline_ns > 0 {
            timer_push(&mut *c, deadline_ns, t, (*t).park_token);
        }
        (*t).state = T_PARKED;
        (*t).wake_reason = 0;
        san_to_scheduler(&*c, &mut *t, false);
        raw::llm_ctx_swap(&mut (*t).sp, (*c).sched_sp);
        san_back_in_task(&mut *c, &*t);
        // Resumed on the same carrier (tasks are pinned).
        (*t).wake_reason
    }
}

#[no_mangle]
pub extern "C" fn llm_task_wake(t: *mut LlmTask, token: c_ulong) {
    // SAFETY: caller guarantees `t` is a valid task pointer whose carrier is permanently allocated.
    unsafe {
        let c = (*t).carrier;
        if tl_carrier() == c {
            resume_parked(&mut *c, t, token, 1);
            return;
        }
        {
            let mut inbox = (*c).inbox.lock().unwrap_or_else(|e| e.into_inner());
            inbox.wakes.push_back((t, token));
        }
        (*c).reactor.notify();
    }
}

#[no_mangle]
pub extern "C" fn llm_task_yield() {
    let c = tl_carrier();
    // SAFETY: checks whether we are executing inside a task on this carrier thread.
    unsafe {
        if c.is_null() || (*c).current.is_null() {
            std::thread::yield_now();
            return;
        }
        let t = (*c).current;
        san_to_scheduler(&*c, &mut *t, false);
        raw::llm_ctx_swap(&mut (*t).sp, (*c).sched_sp); // state stays RUNNING -> re-enqueued
        san_back_in_task(&mut *c, &*t);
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

#[no_mangle]
pub extern "C" fn llm_wait_fds(fds: *mut libc::pollfd, n: c_int, deadline_ns: c_long) -> c_int {
    if n <= 0 || fds.is_null() {
        return 0;
    }
    let count = n as usize;
    {
        // SAFETY: caller provides `count` valid writable `pollfd` entries; dropped before parking.
        let slice = unsafe { std::slice::from_raw_parts_mut(fds, count) };
        for p in slice.iter_mut() {
            p.revents = 0;
        }
        if llm_in_task() == 0 {
            loop {
                let timeout = if deadline_ns > 0 {
                    let d = (deadline_ns as i64) - (sys::monotonic_ns() as i64);
                    if d <= 0 {
                        return 0;
                    }
                    ns_to_poll_timeout(d)
                } else {
                    -1
                };
                let r = sys::poll_fds(slice, timeout);
                if r < 0 && sys::last_errno() == libc::EINTR {
                    continue;
                }
                return r;
            }
        }
        // Fast path: already ready? Avoids a reactor round trip for buffered sockets.
        let ready = sys::poll_fds(slice, 0);
        if ready != 0 {
            return ready;
        }
    }
    if deadline_ns > 0 && deadline_ns <= sys::monotonic_ns() {
        return 0;
    }

    // SAFETY: executing inside a task on its pinned carrier; `PollSrc` array stays pinned on
    // this task's stack across `llm_task_park` and is unregistered before returning.
    let woke = unsafe {
        let c = &mut *tl_carrier();
        let t = c.current;
        let token = llm_task_prepare_park();
        let mut stack_srcs = [PollSrc { task: t, token, pfd: null_mut() }; 8];
        let mut heap_srcs: Vec<PollSrc> = Vec::new();
        let srcs: &mut [PollSrc] = if count <= 8 {
            &mut stack_srcs[..count]
        } else {
            heap_srcs.resize(count, PollSrc { task: t, token, pfd: null_mut() });
            &mut heap_srcs[..]
        };
        for (i, s) in srcs.iter_mut().enumerate() {
            s.task = t;
            s.token = token;
            s.pfd = fds.add(i);
            c.reactor.add(s as *mut PollSrc);
        }
        let woke = llm_task_park(deadline_ns);
        for s in srcs.iter_mut() {
            c.reactor.del(s as *mut PollSrc);
        }
        woke
    };
    if woke == 0 {
        return 0;
    }
    // SAFETY: all `PollSrc` registrations have been removed, so exclusive access to `fds` is restored.
    let slice = unsafe { std::slice::from_raw_parts_mut(fds, count) };
    let ready_cnt = slice.iter().filter(|p| p.revents != 0).count() as c_int;
    if ready_cnt == 0 {
        // Woken by an event whose revents landed on a sibling registration
        // that has since been removed; re-check readiness directly.
        return sys::poll_fds(slice, 0);
    }
    ready_cnt
}

#[no_mangle]
pub extern "C" fn llm_wait_fd(fd: c_int, events: c_int, deadline_ns: c_long) -> c_int {
    let mut p = libc::pollfd {
        fd,
        events: ((if (events & rt::LLM_WAIT_READ) != 0 { libc::POLLIN } else { 0 })
            | (if (events & rt::LLM_WAIT_WRITE) != 0 { libc::POLLOUT } else { 0 }))
            as libc::c_short,
        revents: 0,
    };
    let r = llm_wait_fds(&mut p, 1, deadline_ns);
    if r <= 0 {
        return r;
    }
    let mut mask: c_int = 0;
    if (p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
        mask |= rt::LLM_WAIT_READ;
    }
    if (p.revents & (libc::POLLOUT | libc::POLLHUP | libc::POLLERR)) != 0 {
        mask |= rt::LLM_WAIT_WRITE;
    }
    if mask != 0 { mask } else { rt::LLM_WAIT_READ }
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
                    ts.tv_sec += (d / 1_000_000_000 + ns / 1_000_000_000) as libc::time_t;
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
    fn_: BlockingFn,
    arg: *mut c_void,
    result: c_long,
    task: *mut LlmTask,
    token: c_ulong,
}

struct BlockingJobPtr(*mut BlockingJob);

// SAFETY: `BlockingJob` stays pinned on the parked task's stack until the worker
// writes `result` and calls `llm_task_wake`, after which the worker never accesses it.
unsafe impl Send for BlockingJobPtr {}

static G_BLK_Q: Mutex<VecDeque<BlockingJobPtr>> = Mutex::new(VecDeque::new());
static G_BLK_CV: Condvar = Condvar::new();
static G_BLK_ONCE: Once = Once::new();

fn blocking_worker() {
    sys::block_async_signals();
    loop {
        let job_ptr = {
            let mut q = G_BLK_Q.lock().unwrap_or_else(|e| e.into_inner());
            while q.is_empty() {
                q = G_BLK_CV.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            q.pop_front().unwrap()
        };
        // SAFETY: `job_ptr.0` points to the parked task's stack-allocated `BlockingJob`.
        let (fn_, arg, task, token) = unsafe {
            let j = &*job_ptr.0;
            (j.fn_, j.arg, j.task, j.token)
        };
        let res = fn_(arg);
        // SAFETY: the task remains parked until `llm_task_wake` is called below.
        unsafe { (*job_ptr.0).result = res };
        llm_task_wake(task, token);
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

#[no_mangle]
pub extern "C" fn llm_rt_blocking(fn_: BlockingFn, arg: *mut c_void) -> c_long {
    if llm_in_task() == 0 {
        return fn_(arg);
    }
    ensure_blocking_pool();
    let mut j_cell = UnsafeCell::new(BlockingJob {
        fn_,
        arg,
        result: 0,
        task: llm_task_current(),
        token: llm_task_prepare_park(),
    });
    let j = j_cell.get();
    {
        let mut q = G_BLK_Q.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back(BlockingJobPtr(j));
        G_BLK_CV.notify_one();
    }
    while llm_task_park(0) == 0 {}
    // SAFETY: worker completed writing `result` before waking this task.
    let res = unsafe { (*j).result };
    let _ = &mut j_cell;
    res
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
        let mut fds = [-1 as c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let dl = llm_monotonic_ns() + 20_000_000;
        assert_eq!(llm_wait_fd(fds[0], rt::LLM_WAIT_READ, dl), 0);
        assert_eq!(unsafe { libc::write(fds[1], b"x".as_ptr() as *const c_void, 1) }, 1);
        let mask = llm_wait_fd(fds[0], rt::LLM_WAIT_READ, llm_monotonic_ns() + 500_000_000);
        assert_eq!(mask, rt::LLM_WAIT_READ);
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn waitq_between_os_threads() {
        let sh = std::sync::Arc::new((rt::TaskMutex::new(false), rt::TaskWaitQueue::new()));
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
            assert!(sh.1.wait(&mut ready, dl));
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
