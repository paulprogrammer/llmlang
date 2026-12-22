//! Structured concurrency compute pool, bounded fan-out/fan-in scopes,
//! capture frame management, and scoped panic propagation.
//!
//! Replaces heuristic C-pool work-queue forks with pull-based bounded task
//! scopes (`par`, `fan`, `pmap`) where:
//! - Captures are copied and refcount-duped into a heap-pinned `CaptureEnv`
//!   before spawning, so parent unwinding can never create stack UAF.
//! - Concurrency is strictly bounded (`max_workers`) via worker slots pulling
//!   atomically from `0..total_tasks` (never overflowing a fixed queue).
//! - Unstarted helper slots remaining in the global queue after all work is
//!   claimed are reclaimed directly under `ComputePool`, preventing nested-scope
//!   deadlocks even when `LLM_THREADS=1`.
//! - Every worker invocation runs inside `llm_try` via a lock-free `C-unwind`
//!   trampoline; the first panic cancels the scope, wakes any channel waits on
//!   enclosing tasks (`499`), drains all remaining workers cleanly, drops
//!   unconsumed refcounted results, and re-raises on the joiner.

#[cfg(not(any(test, feature = "stubs")))]
use std::cell::RefCell;
#[cfg(any(test, feature = "stubs"))]
use std::cell::{Cell, RefCell};
use std::cell::UnsafeCell;
use std::collections::VecDeque;
#[cfg(not(any(test, feature = "stubs")))]
use std::ffi::c_char;
use std::ffi::{c_int, c_long, c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use llm_memory::{
    drop_val, dup, llm_soa_alloc, SOA_COL_BYTES, SOA_COL_STR,
};

use crate::chan::ChannelInner;
use crate::scheduler::{env_long, llm_in_task};
use crate::sync::{TaskMutex, TaskWaitQueue};

const MAX_PANIC_BYTES: usize = 512;

#[cfg(not(any(test, feature = "stubs")))]
extern "C" {
    static llm_max_threads: c_long;
    fn llm_panic(msg: c_long) -> !;
    fn llm_set_error_str(code: c_int, msg: *const c_char);
    fn llm_clear_error();
    fn llm_otel_get_ids(trace_id: *mut c_long, span_id: *mut c_long);
    fn llm_otel_set_ids(trace_id: c_long, span_id: c_long);
}

#[cfg(any(test, feature = "stubs"))]
thread_local! {
    static TEST_ERR_CODE: Cell<c_int> = const { Cell::new(0) };
    static TEST_OTEL_IDS: Cell<(c_long, c_long)> = const { Cell::new((0, 0)) };
}

#[cfg(test)]
pub(crate) fn test_last_error_code() -> c_int {
    TEST_ERR_CODE.with(Cell::get)
}

pub(crate) fn set_error(code: c_int, msg: &'static CStr) {
    #[cfg(not(any(test, feature = "stubs")))]
    // SAFETY: `msg` is a valid static NUL-terminated C string.
    unsafe {
        llm_set_error_str(code, msg.as_ptr());
    }
    #[cfg(any(test, feature = "stubs"))]
    {
        let _ = msg;
        TEST_ERR_CODE.with(|c| c.set(code));
    }
}

pub(crate) fn clear_error() {
    #[cfg(not(any(test, feature = "stubs")))]
    // SAFETY: C runtime initializes `llm_last_error`.
    unsafe {
        llm_clear_error();
    }
    #[cfg(any(test, feature = "stubs"))]
    TEST_ERR_CODE.with(|c| c.set(0));
}

fn otel_get_ids() -> (c_long, c_long) {
    #[cfg(not(any(test, feature = "stubs")))]
    // SAFETY: outputs point to local stack variables.
    unsafe {
        let (mut tid, mut sid) = (0, 0);
        llm_otel_get_ids(&mut tid, &mut sid);
        return (tid, sid);
    }
    #[cfg(any(test, feature = "stubs"))]
    TEST_OTEL_IDS.with(Cell::get)
}

fn otel_set_ids(trace_id: c_long, span_id: c_long) {
    #[cfg(not(any(test, feature = "stubs")))]
    // SAFETY: sets per-thread OTel trace/span IDs.
    unsafe {
        llm_otel_set_ids(trace_id, span_id);
    }
    #[cfg(any(test, feature = "stubs"))]
    TEST_OTEL_IDS.with(|c| c.set((trace_id, span_id)));
}

fn configured_max_threads() -> usize {
    #[cfg(not(any(test, feature = "stubs")))]
    let default_threads = {
        // SAFETY: `llm_max_threads` is an immutable i64 global emitted into every module.
        let v = unsafe { llm_max_threads };
        v.clamp(1, 256)
    };
    #[cfg(any(test, feature = "stubs"))]
    let default_threads = 4i64;
    env_long("LLM_THREADS", default_threads, 1, 256) as usize
}

fn default_max_fork_depth() -> usize {
    env_long("LLM_MAX_FORK_DEPTH", 8, 1, 32) as usize
}

fn panic_msg_buf(msg: &str) -> [u8; MAX_PANIC_BYTES] {
    let mut buf = [0u8; MAX_PANIC_BYTES];
    let bytes = msg.as_bytes();
    let n = bytes.len().min(MAX_PANIC_BYTES - 1);
    buf[..n].copy_from_slice(&bytes[..n]);
    buf[n] = 0;
    buf
}

#[inline(never)]
pub(crate) fn raise_panic_buf(buf: &[u8; MAX_PANIC_BYTES]) -> ! {
    #[cfg(not(any(test, feature = "stubs")))]
    // SAFETY: `buf` is NUL-terminated; caller holds no active `Drop` locals when unwinding.
    unsafe {
        llm_panic(buf.as_ptr() as c_long)
    }
    #[cfg(any(test, feature = "stubs"))]
    {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let s = std::str::from_utf8(&buf[..end]).unwrap_or("runtime panic");
        panic!("{}", s);
    }
}

pub(crate) fn raise_static_panic(msg: &'static str) -> ! {
    let buf = panic_msg_buf(msg);
    raise_panic_buf(&buf)
}

// ---------------------------------------------------------------------------
// Per-thread concurrency context (fork depth, enclosing scope, OTel sync)
// ---------------------------------------------------------------------------

struct ConcTls {
    fork_depth: usize,
    active_scope: Option<Arc<ScopeControl>>,
}

thread_local! {
    static CONC_TLS: RefCell<ConcTls> = const {
        RefCell::new(ConcTls {
            fork_depth: 0,
            active_scope: None,
        })
    };
}

fn current_fork_depth() -> usize {
    CONC_TLS.with(|c| c.borrow().fork_depth)
}

pub(crate) fn is_current_scope_cancelled() -> bool {
    CONC_TLS.with(|c| {
        c.borrow()
            .active_scope
            .as_ref()
            .is_some_and(|s| s.cancelled.load(Ordering::Acquire))
    })
}

pub(crate) fn register_cancel_channel(ch: Weak<ChannelInner>) -> bool {
    let scope = CONC_TLS.with(|c| c.borrow().active_scope.clone());
    match scope {
        Some(sc) => sc.register_channel(ch),
        None => true,
    }
}

struct ScopeTlsGuard {
    prev_depth: usize,
    prev_scope: Option<Arc<ScopeControl>>,
    prev_otel: (c_long, c_long),
}

impl ScopeTlsGuard {
    fn enter(scope: Arc<ScopeControl>) -> Self {
        let prev_otel = otel_get_ids();
        otel_set_ids(scope.trace_id, scope.span_id);
        let new_depth = scope.child_depth;
        let (prev_depth, prev_scope) = CONC_TLS.with(|c| {
            let mut b = c.borrow_mut();
            let pd = b.fork_depth;
            let ps = b.active_scope.replace(scope);
            b.fork_depth = new_depth;
            (pd, ps)
        });
        Self {
            prev_depth,
            prev_scope,
            prev_otel,
        }
    }
}

impl Drop for ScopeTlsGuard {
    fn drop(&mut self) {
        otel_set_ids(self.prev_otel.0, self.prev_otel.1);
        CONC_TLS.with(|c| {
            let mut b = c.borrow_mut();
            b.fork_depth = self.prev_depth;
            b.active_scope = self.prev_scope.take();
        });
    }
}

// ---------------------------------------------------------------------------
// Capture frame & result slots
// ---------------------------------------------------------------------------

struct CaptureEnv {
    slots: Vec<c_long>,
    is_ref: Vec<u8>,
}

impl CaptureEnv {
    /// Copies captured caller locals and retains an owned reference (`llm_dup`)
    /// for every refcounted binding so parent stack unwinding cannot cause UAF.
    fn from_raw(cap_vals: *const c_long, cap_is_ref: *const u8, num_caps: c_long) -> Self {
        let n = (num_caps.max(0)) as usize;
        if n == 0 || cap_vals.is_null() || cap_is_ref.is_null() {
            return Self {
                slots: Vec::new(),
                is_ref: Vec::new(),
            };
        }
        // SAFETY: caller provides `n` valid entries in `cap_vals` and `cap_is_ref`.
        let (vals, refs) = unsafe {
            (
                std::slice::from_raw_parts(cap_vals, n),
                std::slice::from_raw_parts(cap_is_ref, n),
            )
        };
        let mut slots = vals.to_vec();
        let is_ref = refs.to_vec();
        for (slot, &r) in slots.iter_mut().zip(is_ref.iter()) {
            if r != 0 && *slot != 0 {
                *slot = dup(*slot);
            }
        }
        Self { slots, is_ref }
    }

    fn as_ptr(&self) -> *const c_long {
        self.slots.as_ptr()
    }
}

impl Drop for CaptureEnv {
    fn drop(&mut self) {
        for (&val, &r) in self.slots.iter().zip(self.is_ref.iter()) {
            if r != 0 && val != 0 {
                drop_val(val);
            }
        }
    }
}

// SAFETY: `slots` contains plain integers or atomic-refcounted `LlmRtHeader` handles.
unsafe impl Send for CaptureEnv {}
// SAFETY: concurrent tasks only borrow captured slots read-only (mutations rejected by E032).
unsafe impl Sync for CaptureEnv {}

struct ResultSlot {
    done: AtomicBool,
    val: UnsafeCell<c_long>,
}

impl ResultSlot {
    fn new() -> Self {
        Self {
            done: AtomicBool::new(false),
            val: UnsafeCell::new(0),
        }
    }
}

// SAFETY: slot `i` is written exclusively by the single worker that claimed index `i`
// before publishing `done.store(true, Release)`, and only read after all workers join.
unsafe impl Sync for ResultSlot {}

// ---------------------------------------------------------------------------
// Global compute pool
// ---------------------------------------------------------------------------

struct PoolJob {
    scope_id: usize,
    run: Box<dyn FnOnce() + Send>,
}

struct PoolState {
    queue: VecDeque<PoolJob>,
    started: bool,
    shutdown: bool,
    alive: usize,
    worker_count: usize,
    handles: Vec<JoinHandle<()>>,
}

struct ComputePool {
    state: Mutex<PoolState>,
    cv: Condvar,
    done_cv: Condvar,
}

static G_COMPUTE_POOL: OnceLock<ComputePool> = OnceLock::new();
static G_NEXT_SCOPE_ID: AtomicUsize = AtomicUsize::new(1);

fn compute_pool() -> &'static ComputePool {
    G_COMPUTE_POOL.get_or_init(|| ComputePool {
        state: Mutex::new(PoolState {
            queue: VecDeque::new(),
            started: false,
            shutdown: false,
            alive: 0,
            worker_count: 0,
            handles: Vec::new(),
        }),
        cv: Condvar::new(),
        done_cv: Condvar::new(),
    })
}

fn worker_loop(pool: &'static ComputePool) {
    crate::sys::block_async_signals();
    loop {
        let job = {
            let mut st = pool.state.lock().unwrap_or_else(|e| e.into_inner());
            while st.queue.is_empty() && !st.shutdown {
                st = pool.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            match st.queue.pop_front() {
                Some(job) => job,
                None if st.shutdown => {
                    st.alive = st.alive.saturating_sub(1);
                    if st.alive == 0 {
                        pool.done_cv.notify_all();
                    }
                    break;
                }
                None => continue,
            }
        };
        (job.run)();
    }
}

impl ComputePool {
    fn ensure_started(&'static self) -> usize {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return 0;
        }
        if !st.started {
            let n = configured_max_threads();
            st.worker_count = n;
            for i in 0..n {
                if let Ok(h) = std::thread::Builder::new()
                    .name(format!("llm-worker-{}", i))
                    .spawn(move || worker_loop(self))
                {
                    st.alive += 1;
                    st.handles.push(h);
                }
            }
            st.started = true;
        }
        st.worker_count.max(st.alive)
    }

    fn submit_helpers<F>(&'static self, scope: &Arc<ScopeControl>, count: usize, make_fn: F) -> usize
    where
        F: Fn() -> Box<dyn FnOnce() + Send>,
    {
        if count == 0 {
            return 0;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return 0;
        }
        let mut submitted = 0;
        for _ in 0..count {
            let run = make_fn();
            scope.active_slots.fetch_add(1, Ordering::AcqRel);
            st.queue.push_back(PoolJob {
                scope_id: scope.id,
                run,
            });
            submitted += 1;
        }
        self.cv.notify_all();
        submitted
    }

    fn reclaim_scope_jobs(&self, scope_id: usize) -> usize {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.queue.is_empty() {
            return 0;
        }
        let mut kept = VecDeque::with_capacity(st.queue.len());
        let mut reclaimed = 0;
        while let Some(job) = st.queue.pop_front() {
            if job.scope_id == scope_id {
                reclaimed += 1;
            } else {
                kept.push_back(job);
            }
        }
        st.queue = kept;
        reclaimed
    }
    fn shutdown(&self, timeout_ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.started && st.alive == 0 {
            st.shutdown = false;
            return true;
        }
        st.shutdown = true;
        self.cv.notify_all();
        while st.alive > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (g, _) = self
                .done_cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = g;
        }
        let clean = st.alive == 0;
        let (handles, drained_queue) = if clean {
            st.started = false;
            st.shutdown = false;
            (std::mem::take(&mut st.handles), std::mem::take(&mut st.queue))
        } else {
            (Vec::new(), VecDeque::new())
        };
        drop(st);
        drop(drained_queue);
        for h in handles {
            let _ = h.join();
        }
        clean
    }
}

/// Drains queued structured-concurrency jobs and shuts down pool threads up to
/// `timeout_ms`. Returns `true` if all workers exited cleanly before deadline.
pub fn shutdown_compute_pool(timeout_ms: u64) -> bool {
    let Some(pool) = G_COMPUTE_POOL.get() else {
        return true;
    };
    pool.shutdown(timeout_ms)
}

// ---------------------------------------------------------------------------
// Scope control & lock-free llm_try callback trampolines
// ---------------------------------------------------------------------------

struct ScopeControl {
    id: usize,
    next_idx: AtomicUsize,
    total_tasks: usize,
    active_slots: AtomicUsize,
    cancelled: AtomicBool,
    first_panic: Mutex<Option<String>>,
    cancel_listeners: Mutex<Vec<Weak<ChannelInner>>>,
    done_mu: TaskMutex<bool>,
    done_wq: TaskWaitQueue,
    child_depth: usize,
    trace_id: c_long,
    span_id: c_long,
}

impl ScopeControl {
    fn new(total_tasks: usize, child_depth: usize) -> Arc<Self> {
        let (trace_id, span_id) = otel_get_ids();
        Arc::new(Self {
            id: G_NEXT_SCOPE_ID.fetch_add(1, Ordering::Relaxed),
            next_idx: AtomicUsize::new(0),
            total_tasks,
            active_slots: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            first_panic: Mutex::new(None),
            cancel_listeners: Mutex::new(Vec::new()),
            done_mu: TaskMutex::new(false),
            done_wq: TaskWaitQueue::new(),
            child_depth,
            trace_id,
            span_id,
        })
    }

    fn register_channel(&self, ch: Weak<ChannelInner>) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        let mut list = self.cancel_listeners.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        list.push(ch);
        true
    }

    fn record_panic(&self, msg: String) {
        {
            let mut fp = self.first_panic.lock().unwrap_or_else(|e| e.into_inner());
            if fp.is_none() {
                *fp = Some(msg);
            }
        }
        self.cancelled.store(true, Ordering::Release);
        let listeners = {
            let mut list = self.cancel_listeners.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *list)
        };
        for w in listeners {
            if let Some(ch) = w.upgrade() {
                ch.wake_all();
            }
        }
    }

    fn finish_slots(&self, n: usize) {
        if n == 0 {
            return;
        }
        if self.active_slots.fetch_sub(n, Ordering::AcqRel) == n {
            let mut done = self.done_mu.lock();
            *done = true;
            self.done_wq.broadcast(&done);
        }
    }

    fn take_panic(&self) -> Option<String> {
        self.first_panic.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

#[repr(C)]
struct ParTryCtx {
    fn_ptr: extern "C-unwind" fn(*const c_long) -> c_long,
    env_ptr: *const c_long,
    panic_msg: Option<String>,
    panicked: bool,
}

#[repr(C)]
struct FanTaskTryCtx {
    task_fn: extern "C-unwind" fn(*const c_long, c_long) -> c_long,
    env_ptr: *const c_long,
    idx: c_long,
    panic_msg: Option<String>,
    panicked: bool,
}

#[repr(C)]
struct FanReduceTryCtx {
    reduce_fn: extern "C-unwind" fn(*const c_long, c_long, c_long, c_long) -> c_long,
    env_ptr: *const c_long,
    idx: c_long,
    acc: c_long,
    val: c_long,
    panic_msg: Option<String>,
    panicked: bool,
}

#[repr(C)]
struct PmapTryCtx {
    thunk_fn: extern "C-unwind" fn(c_long) -> c_long,
    arg_val: c_long,
    panic_msg: Option<String>,
    panicked: bool,
}

#[allow(dead_code)]
extern "C-unwind" fn scope_par_body(arg: *mut c_void) -> c_long {
    // SAFETY: `arg` points to a valid `ParTryCtx` initialized for this invocation.
    unsafe {
        let ctx = &mut *(arg as *mut ParTryCtx);
        let fn_ptr = ctx.fn_ptr;
        fn_ptr(ctx.env_ptr)
    }
}

#[allow(dead_code)]
extern "C-unwind" fn scope_fan_task_body(arg: *mut c_void) -> c_long {
    // SAFETY: `arg` points to a valid `FanTaskTryCtx` initialized for this invocation.
    unsafe {
        let ctx = &mut *(arg as *mut FanTaskTryCtx);
        let task_fn = ctx.task_fn;
        task_fn(ctx.env_ptr, ctx.idx)
    }
}

#[allow(dead_code)]
extern "C-unwind" fn scope_fan_reduce_body(arg: *mut c_void) -> c_long {
    // SAFETY: `arg` points to a valid `FanReduceTryCtx` initialized for this invocation.
    unsafe {
        let ctx = &mut *(arg as *mut FanReduceTryCtx);
        let reduce_fn = ctx.reduce_fn;
        reduce_fn(ctx.env_ptr, ctx.idx, ctx.acc, ctx.val)
    }
}

#[allow(dead_code)]
extern "C-unwind" fn scope_pmap_body(arg: *mut c_void) -> c_long {
    // SAFETY: `arg` points to a valid `PmapTryCtx` initialized for this invocation.
    unsafe {
        let ctx = &mut *(arg as *mut PmapTryCtx);
        let thunk_fn = ctx.thunk_fn;
        thunk_fn(ctx.arg_val)
    }
}

#[cfg(not(any(test, feature = "stubs")))]
unsafe fn read_panic_string() -> String {
    let raw_msg = crate::raw::llm_task_panic_msg_get();
    if raw_msg.is_null() {
        "panic in concurrent task".to_string()
    } else {
        CStr::from_ptr(raw_msg).to_string_lossy().into_owned()
    }
}

#[cfg(not(any(test, feature = "stubs")))]
extern "C" fn scope_par_fallback(arg: *mut c_void) -> c_long {
    // SAFETY: `arg` points to `ParTryCtx`.
    unsafe {
        let ctx = &mut *(arg as *mut ParTryCtx);
        ctx.panicked = true;
        ctx.panic_msg = Some(read_panic_string());
    }
    0
}

#[cfg(not(any(test, feature = "stubs")))]
extern "C" fn scope_fan_task_fallback(arg: *mut c_void) -> c_long {
    // SAFETY: `arg` points to `FanTaskTryCtx`.
    unsafe {
        let ctx = &mut *(arg as *mut FanTaskTryCtx);
        ctx.panicked = true;
        ctx.panic_msg = Some(read_panic_string());
    }
    0
}

#[cfg(not(any(test, feature = "stubs")))]
extern "C" fn scope_fan_reduce_fallback(arg: *mut c_void) -> c_long {
    // SAFETY: `arg` points to `FanReduceTryCtx`.
    unsafe {
        let ctx = &mut *(arg as *mut FanReduceTryCtx);
        ctx.panicked = true;
        ctx.panic_msg = Some(read_panic_string());
    }
    0
}

#[cfg(not(any(test, feature = "stubs")))]
extern "C" fn scope_pmap_fallback(arg: *mut c_void) -> c_long {
    // SAFETY: `arg` points to `PmapTryCtx`.
    unsafe {
        let ctx = &mut *(arg as *mut PmapTryCtx);
        ctx.panicked = true;
        ctx.panic_msg = Some(read_panic_string());
    }
    0
}

#[cfg(any(test, feature = "stubs"))]
fn extract_panic_payload(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic in concurrent task".to_string()
    }
}

#[cfg(not(any(test, feature = "stubs")))]
struct IsolatedTaskTlsGuard {
    task_tls: crate::raw::LlmTaskTls,
    saved: crate::raw::LlmTaskTls,
}

#[cfg(not(any(test, feature = "stubs")))]
impl IsolatedTaskTlsGuard {
    fn enter() -> Self {
        let (trace_id, span_id) = otel_get_ids();
        let mut task_tls = crate::raw::LlmTaskTls::zeroed();
        task_tls.trace_id = trace_id;
        task_tls.span_id = span_id;
        let mut saved = crate::raw::LlmTaskTls::zeroed();
        // SAFETY: enters an isolated per-task C TLS block for this `llm_try` invocation;
        // restored and freed unconditionally in `Drop`.
        unsafe {
            crate::raw::llm_task_tls_enter(&task_tls, &mut saved);
        }
        Self { task_tls, saved }
    }
}

#[cfg(not(any(test, feature = "stubs")))]
impl Drop for IsolatedTaskTlsGuard {
    fn drop(&mut self) {
        // SAFETY: paired with `llm_task_tls_enter`; frees any per-task `llm_panic_msg`
        // or `llm_last_error.msg` allocated during this concurrent task run.
        unsafe {
            crate::raw::llm_task_tls_leave(&mut self.task_tls, &self.saved);
            if !self.task_tls.panic_msg.is_null() {
                crate::raw::free(self.task_tls.panic_msg.cast());
            }
            if !self.task_tls.err_msg.is_null() {
                crate::raw::free(self.task_tls.err_msg.cast());
            }
        }
    }
}

fn try_call_par(
    fn_ptr: extern "C-unwind" fn(*const c_long) -> c_long,
    env_ptr: *const c_long,
) -> Result<c_long, String> {
    let mut ctx = ParTryCtx {
        fn_ptr,
        env_ptr,
        panic_msg: None,
        panicked: false,
    };
    #[cfg(not(any(test, feature = "stubs")))]
    // SAFETY: `scope_par_body` is `extern "C-unwind"` with no locks or `Drop` locals.
    let res = unsafe {
        let _iso = IsolatedTaskTlsGuard::enter();
        let p = (&mut ctx as *mut ParTryCtx).cast::<c_void>();
        crate::raw::llm_try(scope_par_body, p, scope_par_fallback, p)
    };
    #[cfg(any(test, feature = "stubs"))]
    let res = {
        let _ = (scope_par_body as *const () as usize, scope_par_fallback_unused);
        let p = (&mut ctx as *mut ParTryCtx).cast::<c_void>();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scope_par_body(p))) {
            Ok(v) => v,
            Err(e) => {
                ctx.panicked = true;
                ctx.panic_msg = Some(extract_panic_payload(e));
                0
            }
        }
    };
    if ctx.panicked {
        Err(ctx.panic_msg.unwrap_or_else(|| "panic in concurrent task".to_string()))
    } else {
        Ok(res)
    }
}

#[cfg(any(test, feature = "stubs"))]
fn scope_par_fallback_unused() {}

fn try_call_fan_task(
    task_fn: extern "C-unwind" fn(*const c_long, c_long) -> c_long,
    env_ptr: *const c_long,
    idx: c_long,
) -> Result<c_long, String> {
    let mut ctx = FanTaskTryCtx {
        task_fn,
        env_ptr,
        idx,
        panic_msg: None,
        panicked: false,
    };
    #[cfg(not(any(test, feature = "stubs")))]
    // SAFETY: `scope_fan_task_body` is `extern "C-unwind"` with no locks or `Drop` locals.
    let res = unsafe {
        let _iso = IsolatedTaskTlsGuard::enter();
        let p = (&mut ctx as *mut FanTaskTryCtx).cast::<c_void>();
        crate::raw::llm_try(scope_fan_task_body, p, scope_fan_task_fallback, p)
    };
    #[cfg(any(test, feature = "stubs"))]
    let res = {
        let p = (&mut ctx as *mut FanTaskTryCtx).cast::<c_void>();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scope_fan_task_body(p))) {
            Ok(v) => v,
            Err(e) => {
                ctx.panicked = true;
                ctx.panic_msg = Some(extract_panic_payload(e));
                0
            }
        }
    };
    if ctx.panicked {
        Err(ctx.panic_msg.unwrap_or_else(|| "panic in fan task".to_string()))
    } else {
        Ok(res)
    }
}

fn try_call_fan_reduce(
    reduce_fn: extern "C-unwind" fn(*const c_long, c_long, c_long, c_long) -> c_long,
    env_ptr: *const c_long,
    idx: c_long,
    acc: c_long,
    val: c_long,
) -> Result<c_long, String> {
    let mut ctx = FanReduceTryCtx {
        reduce_fn,
        env_ptr,
        idx,
        acc,
        val,
        panic_msg: None,
        panicked: false,
    };
    #[cfg(not(any(test, feature = "stubs")))]
    // SAFETY: `scope_fan_reduce_body` is `extern "C-unwind"` with no locks or `Drop` locals.
    let res = unsafe {
        let _iso = IsolatedTaskTlsGuard::enter();
        let p = (&mut ctx as *mut FanReduceTryCtx).cast::<c_void>();
        crate::raw::llm_try(scope_fan_reduce_body, p, scope_fan_reduce_fallback, p)
    };
    #[cfg(any(test, feature = "stubs"))]
    let res = {
        let p = (&mut ctx as *mut FanReduceTryCtx).cast::<c_void>();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scope_fan_reduce_body(p))) {
            Ok(v) => v,
            Err(e) => {
                ctx.panicked = true;
                ctx.panic_msg = Some(extract_panic_payload(e));
                0
            }
        }
    };
    if ctx.panicked {
        Err(ctx.panic_msg.unwrap_or_else(|| "panic in fan reducer".to_string()))
    } else {
        Ok(res)
    }
}

fn try_call_pmap(
    thunk_fn: extern "C-unwind" fn(c_long) -> c_long,
    arg_val: c_long,
) -> Result<c_long, String> {
    let mut ctx = PmapTryCtx {
        thunk_fn,
        arg_val,
        panic_msg: None,
        panicked: false,
    };
    #[cfg(not(any(test, feature = "stubs")))]
    // SAFETY: `scope_pmap_body` is `extern "C-unwind"` with no locks or `Drop` locals.
    let res = unsafe {
        let _iso = IsolatedTaskTlsGuard::enter();
        let p = (&mut ctx as *mut PmapTryCtx).cast::<c_void>();
        crate::raw::llm_try(scope_pmap_body, p, scope_pmap_fallback, p)
    };
    #[cfg(any(test, feature = "stubs"))]
    let res = {
        let p = (&mut ctx as *mut PmapTryCtx).cast::<c_void>();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scope_pmap_body(p))) {
            Ok(v) => v,
            Err(e) => {
                ctx.panicked = true;
                ctx.panic_msg = Some(extract_panic_payload(e));
                0
            }
        }
    };
    if ctx.panicked {
        Err(ctx.panic_msg.unwrap_or_else(|| "panic in pmap task".to_string()))
    } else {
        Ok(res)
    }
}

// ---------------------------------------------------------------------------
// Pull-based bounded execution engine
// ---------------------------------------------------------------------------

fn run_worker_slot<F>(scope: &Arc<ScopeControl>, run_one: &F)
where
    F: Fn(usize) + Send + Sync,
{
    let _tls = ScopeTlsGuard::enter(Arc::clone(scope));
    loop {
        if scope.cancelled.load(Ordering::Acquire) {
            break;
        }
        let idx = scope.next_idx.fetch_add(1, Ordering::AcqRel);
        if idx >= scope.total_tasks {
            break;
        }
        run_one(idx);
    }
}

fn execute_scope<F>(limit: usize, max_depth: usize, total_tasks: usize, work: F) -> Result<(), String>
where
    F: Fn(&ScopeControl, usize) + Send + Sync + 'static,
{
    if total_tasks == 0 {
        return Ok(());
    }
    let effective_max_depth = if max_depth > 0 {
        max_depth
    } else {
        default_max_fork_depth()
    };
    let cur_depth = current_fork_depth();
    let work = Arc::new(work);
    let scope = ScopeControl::new(total_tasks, cur_depth + 1);

    let sequential = cur_depth >= effective_max_depth || limit <= 1 || total_tasks <= 1;
    let in_coro = llm_in_task() != 0;

    if sequential {
        let sref = Arc::clone(&scope);
        run_worker_slot(&sref, &|idx| work(&sref, idx));
        if let Some(msg) = scope.take_panic() {
            return Err(msg);
        }
        return Ok(());
    }

    let pool = compute_pool();
    let pool_workers = pool.ensure_started();

    if !in_coro {
        let total_slots = limit.min(total_tasks).min(pool_workers.saturating_add(1)).max(1);
        let helpers = total_slots.saturating_sub(1);
        scope.active_slots.store(1, Ordering::Release);
        let _submitted = pool.submit_helpers(&scope, helpers, || {
            let s = Arc::clone(&scope);
            let w = Arc::clone(&work);
            Box::new(move || {
                let sref = Arc::clone(&s);
                run_worker_slot(&sref, &|idx| w(&sref, idx));
                s.finish_slots(1);
            })
        });

        let sref = Arc::clone(&scope);
        run_worker_slot(&sref, &|idx| work(&sref, idx));

        let reclaimed = pool.reclaim_scope_jobs(scope.id);
        scope.finish_slots(1 + reclaimed);

        let mut done = scope.done_mu.lock();
        while !*done {
            let (g, _) = scope.done_wq.wait(&scope.done_mu, done, 0);
            done = g;
        }
    } else {
        let total_slots = limit.min(total_tasks).min(pool_workers.max(1));
        let submitted = pool.submit_helpers(&scope, total_slots, || {
            let s = Arc::clone(&scope);
            let w = Arc::clone(&work);
            Box::new(move || {
                let sref = Arc::clone(&s);
                run_worker_slot(&sref, &|idx| w(&sref, idx));
                s.finish_slots(1);
            })
        });
        if submitted == 0 {
            let sref = Arc::clone(&scope);
            run_worker_slot(&sref, &|idx| work(&sref, idx));
        } else {
            let mut done = scope.done_mu.lock();
            while !*done {
                let (g, _) = scope.done_wq.wait(&scope.done_mu, done, 0);
                done = g;
            }
        }
    }

    if let Some(msg) = scope.take_panic() {
        Err(msg)
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Public C ABI scope entry points
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn run_par_inner(
    limit: c_long,
    max_depth: c_long,
    n: c_long,
    fn_ptrs: *const c_long,
    ret_is_ref: *const u8,
    cap_vals: *const c_long,
    cap_is_ref: *const u8,
    num_caps: c_long,
    out_vals: *mut c_long,
) -> Result<(), String> {
    if limit < 1 || limit > 1024 {
        return Err("par worker bound must be between 1 and 1024".to_string());
    }
    if n < 1 || fn_ptrs.is_null() || ret_is_ref.is_null() || out_vals.is_null() {
        return Err("invalid par scope parameters".to_string());
    }
    let count = n as usize;
    // SAFETY: caller provides `count` valid function pointers and ref flags.
    let (fns_raw, ret_refs) = unsafe {
        (
            std::slice::from_raw_parts(fn_ptrs, count).to_vec(),
            std::slice::from_raw_parts(ret_is_ref, count).to_vec(),
        )
    };
    let env = Arc::new(CaptureEnv::from_raw(cap_vals, cap_is_ref, num_caps));
    let slots: Arc<Vec<ResultSlot>> = Arc::new((0..count).map(|_| ResultSlot::new()).collect());

    let fns_arc = Arc::new(fns_raw);
    let env_work = Arc::clone(&env);
    let slots_work = Arc::clone(&slots);
    let fns_work = Arc::clone(&fns_arc);

    let res = execute_scope(limit as usize, max_depth.max(0) as usize, count, move |sc, idx| {
        let raw_fn = fns_work[idx];
        // SAFETY: `raw_fn` was emitted by codegen as `fn(*const c_long) -> c_long`.
        let fn_ptr: extern "C-unwind" fn(*const c_long) -> c_long =
            unsafe { std::mem::transmute(raw_fn as usize) };
        match try_call_par(fn_ptr, env_work.as_ptr()) {
            Ok(v) => {
                // SAFETY: only worker owning `idx` writes `slots_work[idx]` before `done = true`.
                unsafe { *slots_work[idx].val.get() = v };
                slots_work[idx].done.store(true, Ordering::Release);
            }
            Err(msg) => sc.record_panic(msg),
        }
    });

    match res {
        Ok(()) => {
            // SAFETY: all workers finished cleanly and `out_vals` has `count` slots.
            unsafe {
                for (i, slot) in slots.iter().enumerate() {
                    *out_vals.add(i) = *slot.val.get();
                }
            }
            clear_error();
            Ok(())
        }
        Err(msg) => {
            for (i, slot) in slots.iter().enumerate() {
                if slot.done.load(Ordering::Acquire) && ret_refs[i] != 0 {
                    // SAFETY: all workers exited before reading `slots[i]`.
                    let v = unsafe { *slot.val.get() };
                    if v != 0 {
                        drop_val(v);
                    }
                }
            }
            Err(msg)
        }
    }
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C-unwind" fn llm_scope_run_par(
    limit: c_long,
    max_depth: c_long,
    n: c_long,
    fn_ptrs: *const c_long,
    ret_is_ref: *const u8,
    cap_vals: *const c_long,
    cap_is_ref: *const u8,
    num_caps: c_long,
    out_vals: *mut c_long,
) -> c_long {
    let err_buf = match run_par_inner(
        limit,
        max_depth,
        n,
        fn_ptrs,
        ret_is_ref,
        cap_vals,
        cap_is_ref,
        num_caps,
        out_vals,
    ) {
        Ok(()) => return 0,
        Err(msg) => panic_msg_buf(&msg),
    };
    raise_panic_buf(&err_buf);
}

#[allow(clippy::too_many_arguments)]
fn run_fan_inner(
    limit: c_long,
    count: c_long,
    max_depth: c_long,
    cap_vals: *const c_long,
    cap_is_ref: *const u8,
    num_caps: c_long,
    task_fn_raw: c_long,
    val_is_ref: c_int,
    init_val: c_long,
    acc_is_ref: c_int,
    reduce_fn_raw: c_long,
) -> Result<c_long, String> {
    if limit < 1 || limit > 1024 {
        if acc_is_ref != 0 && init_val != 0 {
            drop_val(init_val);
        }
        return Err("fan worker bound must be between 1 and 1024".to_string());
    }
    if count < 0 {
        if acc_is_ref != 0 && init_val != 0 {
            drop_val(init_val);
        }
        return Err("fan task count must be non-negative".to_string());
    }
    let max_fan: c_long = std::env::var("LLM_FAN_MAX_COUNT")
        .ok()
        .and_then(|v| v.parse::<c_long>().ok())
        .map(|v| v.clamp(1, 10_000_000))
        .unwrap_or(1_000_000);
    if count > max_fan {
        if acc_is_ref != 0 && init_val != 0 {
            drop_val(init_val);
        }
        return Err(format!("fan task count {} exceeds maximum {}", count, max_fan));
    }
    if count == 0 {
        clear_error();
        return Ok(init_val);
    }
    if task_fn_raw == 0 || reduce_fn_raw == 0 {
        if acc_is_ref != 0 && init_val != 0 {
            drop_val(init_val);
        }
        return Err("invalid fan function pointer".to_string());
    }

    let n = count as usize;
    let env = Arc::new(CaptureEnv::from_raw(cap_vals, cap_is_ref, num_caps));
    let slots: Arc<Vec<ResultSlot>> = Arc::new((0..n).map(|_| ResultSlot::new()).collect());

    let env_work = Arc::clone(&env);
    let slots_work = Arc::clone(&slots);

    let res = execute_scope(limit as usize, max_depth.max(0) as usize, n, move |sc, idx| {
        // SAFETY: `task_fn_raw` was emitted as `fn(*const c_long, c_long) -> c_long`.
        let task_fn: extern "C-unwind" fn(*const c_long, c_long) -> c_long =
            unsafe { std::mem::transmute(task_fn_raw as usize) };
        match try_call_fan_task(task_fn, env_work.as_ptr(), idx as c_long) {
            Ok(v) => {
                // SAFETY: only worker owning `idx` writes `slots_work[idx]` before `done = true`.
                unsafe { *slots_work[idx].val.get() = v };
                slots_work[idx].done.store(true, Ordering::Release);
            }
            Err(msg) => sc.record_panic(msg),
        }
    });

    if let Err(msg) = res {
        if val_is_ref != 0 {
            for slot in slots.iter() {
                if slot.done.load(Ordering::Acquire) {
                    // SAFETY: all workers exited before reading `slots`.
                    let v = unsafe { *slot.val.get() };
                    if v != 0 {
                        drop_val(v);
                    }
                }
            }
        }
        if acc_is_ref != 0 && init_val != 0 {
            drop_val(init_val);
        }
        return Err(msg);
    }

    // Deterministic ordered sequential reduction `0..count`.
    // SAFETY: `reduce_fn_raw` was emitted as `fn(*const c_long, c_long, c_long, c_long) -> c_long`.
    let reduce_fn: extern "C-unwind" fn(*const c_long, c_long, c_long, c_long) -> c_long =
        unsafe { std::mem::transmute(reduce_fn_raw as usize) };
    let mut acc = init_val;
    for i in 0..n {
        // SAFETY: all tasks completed cleanly so `slots[i].val` is initialized.
        let v = unsafe { *slots[i].val.get() };
        match try_call_fan_reduce(reduce_fn, env.as_ptr(), i as c_long, acc, v) {
            Ok(next_acc) => acc = next_acc,
            Err(msg) => {
                // `reduce_fn` already dropped `acc` and `v` via its LLVM unwind landing pad.
                // Release remaining unreduced task outputs `(i+1)..n`.
                if val_is_ref != 0 {
                    for slot in &slots[(i + 1)..] {
                        // SAFETY: workers joined and remaining items were not passed to reducer.
                        let rem = unsafe { *slot.val.get() };
                        if rem != 0 {
                            drop_val(rem);
                        }
                    }
                }
                return Err(msg);
            }
        }
    }

    clear_error();
    Ok(acc)
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C-unwind" fn llm_scope_run_fan(
    limit: c_long,
    count: c_long,
    max_depth: c_long,
    cap_vals: *const c_long,
    cap_is_ref: *const u8,
    num_caps: c_long,
    task_fn: c_long,
    val_is_ref: c_int,
    init_val: c_long,
    acc_is_ref: c_int,
    reduce_fn: c_long,
) -> c_long {
    let err_buf = match run_fan_inner(
        limit,
        count,
        max_depth,
        cap_vals,
        cap_is_ref,
        num_caps,
        task_fn,
        val_is_ref,
        init_val,
        acc_is_ref,
        reduce_fn,
    ) {
        Ok(val) => return val,
        Err(msg) => panic_msg_buf(&msg),
    };
    raise_panic_buf(&err_buf);
}

#[allow(clippy::too_many_arguments)]
fn run_pmap_inner(
    limit: c_long,
    max_depth: c_long,
    inst: c_long,
    field_idx: c_long,
    col_types_ptr: *const u8,
    num_cols: c_long,
    thunk_fn_raw: c_long,
) -> Result<c_long, String> {
    if limit < 1 || limit > 1024 {
        return Err("pmap worker bound must be between 1 and 1024".to_string());
    }
    if inst == 0 {
        clear_error();
        return Ok(0);
    }
    if num_cols <= 0 || field_idx < 1 || field_idx > num_cols || col_types_ptr.is_null() || thunk_fn_raw == 0 {
        return Err("invalid pmap arguments".to_string());
    }

    // SAFETY: `inst` is a non-null `RT_TYPE_SOA` payload whose slot 0 holds row count.
    let count = unsafe { *(inst as *const c_long) };
    if count < 0 {
        return Err("invalid negative SoA row count".to_string());
    }
    let col_types =
        // SAFETY: `col_types_ptr` holds `num_cols` column type bytes.
        unsafe { std::slice::from_raw_parts(col_types_ptr, num_cols as usize).to_vec() };
    let mapped_col_0 = (field_idx - 1) as usize;
    let mapped_is_ptr = matches!(col_types[mapped_col_0], SOA_COL_STR | SOA_COL_BYTES);

    let new_inst = llm_soa_alloc(count, num_cols, col_types_ptr) as c_long;
    if new_inst == 0 {
        return Err("out of memory allocating pmap output shape".to_string());
    }

    // SAFETY: `inst` and `new_inst` both hold `num_cols` column pointers starting at word index 1.
    let (src_col_addr, dst_col_addr) = unsafe {
        let src_ptr = inst as *const c_long;
        let dst_ptr = new_inst as *const c_long;
        (
            *src_ptr.add(field_idx as usize) as usize,
            *dst_ptr.add(field_idx as usize) as usize,
        )
    };

    let n = count as usize;
    let res = execute_scope(limit as usize, max_depth.max(0) as usize, n, move |sc, row| {
        // SAFETY: `src_col_addr` and `dst_col_addr` stay alive for the scope duration; row index
        // `row` is disjoint across workers.
        unsafe {
            let old_v = *((src_col_addr as *const c_long).add(row));
            let arg = if mapped_is_ptr && old_v != 0 {
                dup(old_v)
            } else {
                old_v
            };
            let thunk_fn: extern "C-unwind" fn(c_long) -> c_long =
                std::mem::transmute(thunk_fn_raw as usize);
            match try_call_pmap(thunk_fn, arg) {
                Ok(out_v) => {
                    *((dst_col_addr as *mut c_long).add(row)) = out_v;
                }
                Err(msg) => sc.record_panic(msg),
            }
        }
    });

    if let Err(msg) = res {
        drop_val(new_inst);
        return Err(msg);
    }

    // Copy untouched columns into `new_inst` after all mapped rows succeed.
    // SAFETY: `inst` and `new_inst` have `num_cols` column arrays of length `n`.
    unsafe {
        let src_hdr = inst as *const c_long;
        let dst_hdr = new_inst as *const c_long;
        for col1 in 1..=(num_cols as usize) {
            if col1 == field_idx as usize {
                continue;
            }
            let src_col = *src_hdr.add(col1) as *const c_long;
            let dst_col = *dst_hdr.add(col1) as *mut c_long;
            let is_ptr = matches!(col_types[col1 - 1], SOA_COL_STR | SOA_COL_BYTES);
            for r in 0..n {
                let v = *src_col.add(r);
                *dst_col.add(r) = if is_ptr && v != 0 { dup(v) } else { v };
            }
        }
    }

    clear_error();
    Ok(new_inst)
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C-unwind" fn llm_scope_run_pmap(
    limit: c_long,
    max_depth: c_long,
    inst: c_long,
    field_idx: c_long,
    col_types_ptr: *const u8,
    num_cols: c_long,
    thunk_fn: c_long,
) -> c_long {
    let err_buf = match run_pmap_inner(
        limit,
        max_depth,
        inst,
        field_idx,
        col_types_ptr,
        num_cols,
        thunk_fn,
    ) {
        Ok(val) => return val,
        Err(msg) => panic_msg_buf(&msg),
    };
    raise_panic_buf(&err_buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chan::{llm_chan_close, llm_chan_new, llm_chan_recv};

    extern "C-unwind" fn test_par_branch0(env: *const c_long) -> c_long {
        unsafe { *env + 10 }
    }

    extern "C-unwind" fn test_par_branch1(env: *const c_long) -> c_long {
        unsafe { *env * 2 }
    }

    extern "C-unwind" fn test_par_panic(_env: *const c_long) -> c_long {
        panic!("boom-in-par");
    }

    extern "C-unwind" fn test_par_alloc_str(_env: *const c_long) -> c_long {
        llm_memory::alloc_string_bytes(b"branch-owned-str") as c_long
    }

    extern "C-unwind" fn test_par_chan_recv_forever(env: *const c_long) -> c_long {
        let ch = unsafe { *env };
        let _ = llm_chan_recv(ch, -1);
        assert_eq!(test_last_error_code(), 499);
        0
    }

    extern "C-unwind" fn test_par_nested_branch(env: *const c_long) -> c_long {
        let cap = unsafe { *env };
        let is_ref = [0u8];
        let fn_ptrs = [
            test_par_branch0 as *const () as usize as c_long,
            test_par_branch1 as *const () as usize as c_long,
        ];
        let ret_refs = [0u8, 0u8];
        let mut out = [0 as c_long; 2];
        llm_scope_run_par(
            2,
            4,
            2,
            fn_ptrs.as_ptr(),
            ret_refs.as_ptr(),
            &cap,
            is_ref.as_ptr(),
            1,
            out.as_mut_ptr(),
        );
        out[0] + out[1]
    }

    #[test]
    fn par_and_nested_scope_succeed_without_deadlock() {
        let cap: c_long = 7;
        let is_ref = [0u8];
        let fn_ptrs = [
            test_par_nested_branch as *const () as usize as c_long,
            test_par_branch1 as *const () as usize as c_long,
        ];
        let ret_refs = [0u8, 0u8];
        let mut out = [0 as c_long; 2];
        llm_scope_run_par(
            2,
            4,
            2,
            fn_ptrs.as_ptr(),
            ret_refs.as_ptr(),
            &cap,
            is_ref.as_ptr(),
            1,
            out.as_mut_ptr(),
        );
        assert_eq!(out[0], (7 + 10) + (7 * 2));
        assert_eq!(out[1], 14);
    }

    #[test]
    fn compute_pool_shuts_down_cleanly() {
        let local_pool: &'static ComputePool = Box::leak(Box::new(ComputePool {
            state: Mutex::new(PoolState {
                queue: VecDeque::new(),
                started: false,
                shutdown: false,
                alive: 0,
                worker_count: 0,
                handles: Vec::new(),
            }),
            cv: Condvar::new(),
            done_cv: Condvar::new(),
        }));
        assert!(local_pool.ensure_started() >= 1);
        assert!(local_pool.shutdown(2000));
    }

    #[test]
    fn par_panic_drops_completed_sibling_and_cancels_channel_waiter() {
        let ch = llm_chan_new(1, 0);
        let caps = [ch];
        let cap_is_ref = [1u8];
        let fn_ptrs = [
            test_par_alloc_str as *const () as usize as c_long,
            test_par_chan_recv_forever as *const () as usize as c_long,
            test_par_panic as *const () as usize as c_long,
        ];
        let ret_refs = [1u8, 0u8, 0u8];
        let mut out = [0 as c_long; 3];
        let err = run_par_inner(
            3,
            0,
            3,
            fn_ptrs.as_ptr(),
            ret_refs.as_ptr(),
            caps.as_ptr(),
            cap_is_ref.as_ptr(),
            1,
            out.as_mut_ptr(),
        )
        .unwrap_err();
        assert!(err.contains("boom-in-par"), "unexpected err: {}", err);
        llm_chan_close(ch);
        drop_val(ch);
    }

    extern "C-unwind" fn test_fan_task_fn(env: *const c_long, idx: c_long) -> c_long {
        let base = unsafe { *env };
        base + idx
    }

    extern "C-unwind" fn test_fan_reduce_fn(_env: *const c_long, _idx: c_long, acc: c_long, val: c_long) -> c_long {
        acc + val
    }

    #[test]
    fn fan_executes_bounded_and_reduces_in_order() {
        let cap = 10 as c_long;
        let cap_ref = [0u8];
        let sum = llm_scope_run_fan(
            3,
            5,
            0,
            &cap,
            cap_ref.as_ptr(),
            1,
            test_fan_task_fn as *const () as usize as c_long,
            0,
            100,
            0,
            test_fan_reduce_fn as *const () as usize as c_long,
        );
        assert_eq!(sum, 100 + (10 + 11 + 12 + 13 + 14));
        let empty = llm_scope_run_fan(
            3,
            0,
            0,
            &cap,
            cap_ref.as_ptr(),
            1,
            test_fan_task_fn as *const () as usize as c_long,
            0,
            42,
            0,
            test_fan_reduce_fn as *const () as usize as c_long,
        );
        assert_eq!(empty, 42);
    }

    extern "C-unwind" fn test_pmap_double(v: c_long) -> c_long {
        v * 2
    }

    #[test]
    fn pmap_transforms_target_column_and_copies_others() {
        let col_types = [llm_memory::SOA_COL_INT, llm_memory::SOA_COL_STR];
        let inst = llm_soa_alloc(3, 2, col_types.as_ptr()) as c_long;
        unsafe {
            let hdr = inst as *const c_long;
            let c1 = *hdr.add(1) as *mut c_long;
            let c2 = *hdr.add(2) as *mut c_long;
            *c1.add(0) = 5;
            *c1.add(1) = 10;
            *c1.add(2) = 15;
            *c2.add(0) = llm_memory::alloc_string_bytes(b"a") as c_long;
            *c2.add(1) = llm_memory::alloc_string_bytes(b"b") as c_long;
            *c2.add(2) = llm_memory::alloc_string_bytes(b"c") as c_long;
        }
        let mapped = llm_scope_run_pmap(
            2,
            0,
            inst,
            1,
            col_types.as_ptr(),
            2,
            test_pmap_double as *const () as usize as c_long,
        );
        unsafe {
            let hdr = mapped as *const c_long;
            let c1 = *hdr.add(1) as *const c_long;
            let c2 = *hdr.add(2) as *const c_long;
            assert_eq!([*c1.add(0), *c1.add(1), *c1.add(2)], [10, 20, 30]);
            assert_ne!(*c2.add(0), 0);
            assert_ne!(*c2.add(1), 0);
            assert_ne!(*c2.add(2), 0);
        }
        drop_val(inst);
        drop_val(mapped);
    }
}
