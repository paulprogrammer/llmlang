use std::cell::{Cell, UnsafeCell};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{c_int, c_long, c_ulong, c_void, CStr};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::otel::OtelStack;
use crate::raw;
use crate::sys;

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
    pub task: *mut LlmTask,
    pub token: c_ulong,
    pub pfd: *mut libc::pollfd,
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
    // Active timer key in `CarrierLocal::timers`, removed immediately when the
    // task wakes early or finishes so completed tasks are never retained.
    timer_key: Option<(c_long, u64)>,
    park_token: c_ulong,
    wake_reason: c_int, // 1 woken, 0 timeout
    // Saved per-task C thread-locals (trap stack, panic msg, last error, OTel ids).
    tls: raw::LlmTaskTls,
    otel_stack: OtelStack,
    san_fake: *mut c_void, // ASan fake-stack handle while switched out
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
    timers: BTreeMap<(c_long, u64), (*mut LlmTask, c_ulong)>,
    timer_seq: u64,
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
    // SAFETY: exclusive carrier-thread access without re-entrant context switches.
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
static G_CARRIERS_CANCEL: AtomicBool = AtomicBool::new(false);
static G_CARRIER_HANDLES: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());
static G_CARRIER_ALIVE: Mutex<usize> = Mutex::new(0);
static G_CARRIER_DONE_CV: Condvar = Condvar::new();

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

pub(crate) fn env_long(name: &str, dflt: i64, lo: i64, hi: i64) -> i64 {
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
    // SAFETY: `t` is a valid carrier-owned `LlmTask` not currently on `run_queue`.
    unsafe fn enqueue(&mut self, t: *mut LlmTask) {
        (*t).state = T_READY;
        self.run_queue.push_back(t);
    }

    // SAFETY: `t` points to a valid `LlmTask` owned by this carrier thread.
    unsafe fn resume_parked(&mut self, t: *mut LlmTask, token: c_ulong, reason: c_int) {
        if (*t).state != T_PARKED || (*t).park_token != token {
            return; // stale
        }
        self.timer_cancel(t);
        (*t).wake_reason = reason;
        self.enqueue(t);
    }

    // SAFETY: `t` points to a valid `LlmTask` owned by this carrier thread.
    unsafe fn timer_push(&mut self, deadline: c_long, t: *mut LlmTask, token: c_ulong) {
        self.timer_cancel(t);
        let seq = self.timer_seq;
        self.timer_seq = self.timer_seq.wrapping_add(1);
        let key = (deadline, seq);
        self.timers.insert(key, (t, token));
        (*t).timer_key = Some(key);
    }

    // SAFETY: `t` points to a valid `LlmTask` owned by this carrier thread.
    unsafe fn timer_cancel(&mut self, t: *mut LlmTask) {
        if let Some(key) = (*t).timer_key.take() {
            self.timers.remove(&key);
        }
    }

    // SAFETY: invoked only on this carrier's thread; cached stacks belong exclusively to this carrier.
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

    // SAFETY: `t` must have finished executing (`T_DONE`) and no longer be referenced by any timer/waiter.
    unsafe fn task_free(&mut self, t: *mut LlmTask) {
        self.timer_cancel(t);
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
        drop(Box::from_raw(t));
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

// SAFETY: `loc` and `t` are valid carrier/task pointers on this carrier thread.
#[inline]
unsafe fn san_to_scheduler(loc: *mut CarrierLocal, t: *mut LlmTask, dying: bool) {
    let save = if dying { null_mut() } else { &mut (*t).san_fake as *mut *mut c_void };
    raw::llm_san_start_switch_fiber(save, (*loc).sched_stack_bottom, (*loc).sched_stack_size);
}

// SAFETY: `loc` and `t` are valid carrier/task pointers resumed on this carrier thread.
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

// SAFETY: if `reuse_local` is true, caller must run on `carrier`'s thread.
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
        timer_key: None,
        park_token: 0,
        wake_reason: 0,
        tls: raw::LlmTaskTls::zeroed(),
        otel_stack: OtelStack::new(),
        san_fake: null_mut(),
    }));
    G_LIVE_TASKS.fetch_add(1, Ordering::SeqCst);
    t
}

// SAFETY: must run on carrier `c`'s OS thread; `t` must be `T_READY` and owned by `c`.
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

fn carrier_main(c: &'static LlmCarrier) {
    TL_CARRIER.with(|cell| cell.set(Some(c)));
    sys::block_async_signals();

    loop {
        if G_CARRIERS_CANCEL.load(Ordering::Acquire) {
            break;
        }
        drain_inbox(c);
        loop {
            if G_CARRIERS_CANCEL.load(Ordering::Acquire) {
                break;
            }
            // SAFETY: pops from this carrier's own run queue without switching.
            let next = unsafe { c.with_local(|loc| loc.run_queue.pop_front()) };
            let Some(t) = next else { break };
            // SAFETY: `t` is ready and owned by this carrier.
            unsafe { run_task(c, t) };
        }
        if G_CARRIERS_CANCEL.load(Ordering::Acquire) {
            break;
        }
        // SAFETY: polls reactor and fires expired timers on this carrier's own thread.
        unsafe {
            c.with_local(|loc| {
                let timeout_ms: c_int = if let Some((&(deadline, _), _)) = loc.timers.first_key_value() {
                    let now = sys::monotonic_ns() as i64;
                    sys::ns_to_poll_timeout((deadline as i64) - now)
                } else {
                    -1
                };

                let run_q = &mut loc.run_queue;
                let timers = &mut loc.timers;
                loc.reactor.wait_and_dispatch(timeout_ms, |src, rev| {
                    let task = (*src).task;
                    if (*task).state == T_PARKED && (*task).park_token == (*src).token {
                        if let Some(key) = (*task).timer_key.take() {
                            timers.remove(&key);
                        }
                        (*(*src).pfd).revents = rev;
                        (*task).wake_reason = 1;
                        (*task).state = T_READY;
                        run_q.push_back(task);
                    }
                });

                let now = sys::monotonic_ns();
                while let Some((&(deadline, _), _)) = loc.timers.first_key_value() {
                    if deadline > now {
                        break;
                    }
                    let (_, (task, token)) = loc.timers.pop_first().unwrap();
                    (*task).timer_key = None;
                    loc.resume_parked(task, token, 0);
                }
            });
        }
    }

    // Release cached task stacks before carrier exit so Valgrind reports zero leaks.
    let map_size = G_STACK_SIZE.load(Ordering::Acquire) + G_PAGE.load(Ordering::Acquire);
    // SAFETY: runs on `c`'s own carrier thread before exit; no further task switches occur.
    unsafe {
        c.with_local(|loc| {
            while let Some(m) = loc.stack_cache.pop() {
                sys::stack_munmap(m, map_size);
            }
        });
    }
    TL_CARRIER.with(|cell| cell.set(None));
    let mut alive = G_CARRIER_ALIVE.lock().unwrap_or_else(|e| e.into_inner());
    *alive = alive.saturating_sub(1);
    if *alive == 0 {
        G_CARRIER_DONE_CV.notify_all();
    }
}

pub(crate) fn shutdown_carriers(timeout_ms: u64) -> bool {
    let Some(carriers) = G_CARRIERS.get() else {
        return true;
    };
    G_CARRIERS_CANCEL.store(true, Ordering::Release);
    for c in *carriers {
        c.wake.notify();
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut alive = G_CARRIER_ALIVE.lock().unwrap_or_else(|e| e.into_inner());
    while *alive > 0 {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let (next, res) = G_CARRIER_DONE_CV
            .wait_timeout(alive, rem)
            .unwrap_or_else(|e| e.into_inner());
        alive = next;
        if res.timed_out() && *alive > 0 {
            break;
        }
    }
    let drained = *alive == 0;
    drop(alive);

    let handles = std::mem::take(&mut *G_CARRIER_HANDLES.lock().unwrap_or_else(|e| e.into_inner()));
    if drained {
        for h in handles {
            let _ = h.join();
        }
    }
    drained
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
                    timers: BTreeMap::new(),
                    timer_seq: 0,
                    stack_cache: Vec::with_capacity(STACK_CACHE_CAP),
                    sched_stack_bottom: null(),
                    sched_stack_size: 0,
                    sched_san_fake: null_mut(),
                }),
            });
        }
        let leaked: &'static [LlmCarrier] = Box::leak(carriers.into_boxed_slice());
        let mut handles = Vec::with_capacity(ncar);
        for c in leaked {
            if let Ok(h) = std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || carrier_main(c))
            {
                handles.push(h);
            }
        }
        *G_CARRIER_ALIVE.lock().unwrap_or_else(|e| e.into_inner()) = handles.len();
        *G_CARRIER_HANDLES.lock().unwrap_or_else(|e| e.into_inner()) = handles;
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
                sys::ns_to_poll_timeout(d)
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
        events: ((if (events & crate::LLM_WAIT_READ) != 0 { libc::POLLIN } else { 0 })
            | (if (events & crate::LLM_WAIT_WRITE) != 0 { libc::POLLOUT } else { 0 }))
            as libc::c_short,
        revents: 0,
    }];
    let r = wait_fds(&mut p, deadline_ns as i64);
    if r <= 0 {
        return r as c_int;
    }
    let mut mask: c_int = 0;
    if (p[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
        mask |= crate::LLM_WAIT_READ;
    }
    if (p[0].revents & (libc::POLLOUT | libc::POLLHUP | libc::POLLERR)) != 0 {
        mask |= crate::LLM_WAIT_WRITE;
    }
    if mask != 0 { mask } else { crate::LLM_WAIT_READ }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_guards_outside_carrier() {
        assert_eq!(llm_in_task(), 0);
        assert!(llm_task_current().is_null());
        assert_eq!(llm_task_prepare_park(), 0);
        assert_eq!(llm_task_carrier_index(), -1);
        assert!(llm_task_get_data(null_mut()).is_null());
        llm_task_set_data(null_mut(), null_mut());
        assert_eq!(llm_wait_fds(null_mut(), 4, 0), 0);
        assert_eq!(wait_fds(&mut [], 0), 0);
    }

    #[test]
    fn env_long_bounds_and_invalid() {
        let key = "LLM_TASKS_UNIT_ENV_LONG";
        std::env::remove_var(key);
        assert_eq!(env_long(key, 42, 1, 100), 42);
        std::env::set_var(key, "50");
        assert_eq!(env_long(key, 42, 1, 100), 50);
        std::env::set_var(key, "0");
        assert_eq!(env_long(key, 42, 1, 100), 42);
        std::env::set_var(key, "not-a-number");
        assert_eq!(env_long(key, 42, 1, 100), 42);
        std::env::remove_var(key);
    }

    #[test]
    fn wait_fd_outside_task_on_pipe() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;
        let (rx, mut tx) = UnixStream::pair().unwrap();
        let dl = llm_monotonic_ns() + 20_000_000;
        assert_eq!(llm_wait_fd(rx.as_raw_fd(), crate::LLM_WAIT_READ, dl), 0);
        tx.write_all(b"x").unwrap();
        let mask = llm_wait_fd(rx.as_raw_fd(), crate::LLM_WAIT_READ, llm_monotonic_ns() + 500_000_000);
        assert_eq!(mask, crate::LLM_WAIT_READ);
    }

    #[test]
    fn otel_stack_push_pop() {
        let mut s = OtelStack::new();
        s.push(10, 20);
        s.push(30, 40);
        let f2 = s.pop().unwrap();
        assert_eq!((f2.trace_id, f2.span_id), (30, 40));
        let f1 = s.pop().unwrap();
        assert_eq!((f1.trace_id, f1.span_id), (10, 20));
        assert!(s.pop().is_none());
    }
}
