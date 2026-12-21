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

mod blocking;
mod otel;
mod scheduler;
mod sync;
mod sys;

use std::ffi::{c_char, c_int, c_long, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;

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

pub(crate) use scheduler::with_current_task_otel_stack;

pub use blocking::{blocking, llm_rt_blocking, shutdown_blocking_pool};
pub use scheduler::{
    llm_in_task, llm_monotonic_ns, llm_task_carrier_count, llm_task_carrier_index,
    llm_task_current, llm_task_get_data, llm_task_live_count, llm_task_park,
    llm_task_prepare_park, llm_task_set_data, llm_task_set_panic_hook, llm_task_sleep_ns,
    llm_task_spawn, llm_task_spawn_on, llm_task_wake, llm_task_yield, llm_wait_fd, llm_wait_fds,
    wait_fds, LlmTask,
};
pub use sync::{llm_waitq_broadcast, llm_waitq_signal, llm_waitq_wait, TaskMutex, TaskWaitQueue};

#[cfg(not(any(test, feature = "stubs")))]
extern "C" {
    fn llm_shutdown_pool(timeout_ms: c_long);
}

#[cfg(any(test, feature = "stubs"))]
unsafe extern "C" fn llm_shutdown_pool(_timeout_ms: c_long) {}

fn remaining_ms(deadline: std::time::Instant) -> u64 {
    deadline
        .saturating_duration_since(std::time::Instant::now())
        .as_millis() as u64
}

static SHUTDOWN_HOOKS: std::sync::Mutex<Vec<fn()>> = std::sync::Mutex::new(Vec::new());

/// Registers a teardown callback invoked at the end of `llm_runtime_shutdown`
/// after worker pools, OTel, and coroutine carriers have stopped.
pub fn register_shutdown_hook(hook: fn()) {
    let mut g = SHUTDOWN_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
    let ptr = hook as usize;
    if !g.iter().any(|&h| (h as usize) == ptr) {
        g.push(hook);
    }
}

/// Bounded graceful shutdown: drains compute and blocking worker pools up to
/// `LLM_SHUTDOWN_TIMEOUT_MS` (default 5000 ms), flushes pending OTel emissions,
/// and cancels/terminates service carrier threads.
#[no_mangle]
pub extern "C" fn llm_runtime_shutdown() {
    let timeout_ms = scheduler::env_long("LLM_SHUTDOWN_TIMEOUT_MS", 5000, 0, 600_000) as u64;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);

    // SAFETY: `llm_shutdown_pool` drains and joins compute workers within timeout.
    unsafe { llm_shutdown_pool(remaining_ms(deadline) as c_long) };
    let _ = blocking::shutdown_blocking_pool(remaining_ms(deadline));
    let _ = otel::shutdown_otel(Some(remaining_ms(deadline)));
    let _ = scheduler::shutdown_carriers(remaining_ms(deadline).max(50));

    let hooks = {
        let mut g = SHUTDOWN_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *g)
    };
    for hook in hooks {
        let _ = std::panic::catch_unwind(hook);
    }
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
