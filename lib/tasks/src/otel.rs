//! OTel per-task/per-thread span context and asynchronous telemetry emission queue.

use crate::{current_task_otel_stack, llm_monotonic_ns};
use llm_rt_sys as rt;
use llm_rt_sys::raw;
use std::cell::{RefCell, UnsafeCell};
use std::ffi::{c_char, c_int, c_long, c_void, CStr};
use std::fs::OpenOptions;
use std::io::Write;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

pub const LLM_OTEL_STACK_DEPTH: usize = 256;

#[derive(Clone, Copy, Default)]
pub struct OtelFrame {
    pub trace_id: c_long,
    pub span_id: c_long,
}

pub struct OtelStack {
    frames: [OtelFrame; LLM_OTEL_STACK_DEPTH],
    depth: usize,
}

impl OtelStack {
    pub const fn new() -> Self {
        OtelStack {
            frames: [OtelFrame { trace_id: 0, span_id: 0 }; LLM_OTEL_STACK_DEPTH],
            depth: 0,
        }
    }

    pub fn push(&mut self, trace_id: c_long, span_id: c_long) {
        if self.depth < LLM_OTEL_STACK_DEPTH {
            self.frames[self.depth] = OtelFrame { trace_id, span_id };
            self.depth += 1;
        }
    }

    pub fn pop(&mut self) -> Option<OtelFrame> {
        if self.depth > 0 {
            self.depth -= 1;
            Some(self.frames[self.depth])
        } else {
            None
        }
    }
}

thread_local! {
    static THREAD_OTEL_STACK: RefCell<OtelStack> = const { RefCell::new(OtelStack::new()) };
}

static G_OTEL_SPAN_SEQ: AtomicI64 = AtomicI64::new(0);

#[no_mangle]
pub extern "C" fn llm_otel_enter_span() -> c_long {
    unsafe {
        let mut trace_id: c_long = 0;
        let mut span_id: c_long = 0;
        raw::llm_otel_get_ids(&mut trace_id, &mut span_id);

        if let Some(stack) = current_task_otel_stack() {
            stack.push(trace_id, span_id);
        } else {
            THREAD_OTEL_STACK.with(|s| s.borrow_mut().push(trace_id, span_id));
        }

        let r = llm_monotonic_ns();
        let seq = G_OTEL_SPAN_SEQ.fetch_add(1, Ordering::Relaxed) as c_long;
        if trace_id == 0 {
            trace_id = r.wrapping_add(seq);
            if trace_id == 0 {
                trace_id = 1;
            }
        }
        let tid = libc::pthread_self() as usize as c_long;
        span_id = (r ^ tid).wrapping_add(seq);
        raw::llm_otel_set_ids(trace_id, span_id);
        span_id
    }
}

#[no_mangle]
pub extern "C" fn llm_otel_exit_span() {
    unsafe {
        let prev = if let Some(stack) = current_task_otel_stack() {
            stack.pop()
        } else {
            THREAD_OTEL_STACK.with(|s| s.borrow_mut().pop())
        };
        let (trace_id, span_id) = match prev {
            Some(f) => (f.trace_id, f.span_id),
            None => (0, 0),
        };
        raw::llm_otel_set_ids(trace_id, span_id);
    }
}

#[no_mangle]
pub extern "C" fn llm_otel_get_context() -> c_long {
    unsafe {
        let mut trace_id: c_long = 0;
        let mut span_id: c_long = 0;
        raw::llm_otel_get_ids(&mut trace_id, &mut span_id);
        let s = format!("{}:{}", trace_id, span_id);
        rt::new_string(&s) as c_long
    }
}

#[no_mangle]
pub extern "C" fn llm_get_time_ns() -> c_long {
    llm_monotonic_ns()
}

// ---------------------------------------------------------------------------
// Asynchronous Serialization MPSC Queue
// ---------------------------------------------------------------------------

struct EmissionTask {
    ty: c_long, // 1 = DISCARDED_HTTP, 2 = OTEL_STDOUT, 3 = OTEL_HTTP, 4 = OTEL_FILE
    arg1: c_long,
    arg2: c_long,
    arg3: c_long,
    next: *mut EmissionTask,
}

struct EmissionState {
    mutex: libc::pthread_mutex_t,
    cond: libc::pthread_cond_t,
    head: *mut EmissionTask,
    tail: *mut EmissionTask,
    shutdown: bool,
    thread_id: libc::pthread_t,
    started: bool,
}

struct SyncEmission(UnsafeCell<EmissionState>);
unsafe impl Sync for SyncEmission {}

static G_EMISSION: SyncEmission = SyncEmission(UnsafeCell::new(EmissionState {
    mutex: libc::PTHREAD_MUTEX_INITIALIZER,
    cond: libc::PTHREAD_COND_INITIALIZER,
    head: null_mut(),
    tail: null_mut(),
    shutdown: false,
    thread_id: 0 as libc::pthread_t,
    started: false,
}));

static G_OTEL_HTTP_WARNED: AtomicBool = AtomicBool::new(false);

extern "C" fn emission_flusher_thread(_arg: *mut c_void) -> *mut c_void {
    unsafe {
        let st = G_EMISSION.0.get();
        loop {
            libc::pthread_mutex_lock(&mut (*st).mutex);
            while (*st).head.is_null() && !(*st).shutdown {
                libc::pthread_cond_wait(&mut (*st).cond, &mut (*st).mutex);
            }
            let task_ptr = (*st).head;
            if !task_ptr.is_null() {
                (*st).head = (*task_ptr).next;
                if (*st).head.is_null() {
                    (*st).tail = null_mut();
                }
            }
            let done = task_ptr.is_null() && (*st).shutdown;
            libc::pthread_mutex_unlock(&mut (*st).mutex);

            if done {
                break;
            }
            if !task_ptr.is_null() {
                let task = Box::from_raw(task_ptr);
                if task.ty == 1 || task.ty == 3 {
                    let has_hook = std::ptr::addr_of!(raw::llm_http_client_hook).read().is_some();
                    let res = if has_hook {
                        raw::llm_http_client(task.arg1, task.arg2, task.arg3)
                    } else {
                        if !G_OTEL_HTTP_WARNED.swap(true, Ordering::Relaxed) {
                            eprintln!(
                                "otel: HTTP export needs the fetch component (I otel or oe links it); printing spans"
                            );
                        }
                        if task.arg3 != 0 {
                            let s = CStr::from_ptr(task.arg3 as *const c_char);
                            let mut out = std::io::stdout().lock();
                            let _ = out.write_all(s.to_bytes());
                            let _ = out.write_all(b"\n");
                        }
                        0
                    };
                    raw::llm_drop(res);
                    raw::llm_drop(task.arg1);
                    raw::llm_drop(task.arg2);
                    if task.arg3 != 0 {
                        raw::llm_drop(task.arg3);
                    }
                } else if task.ty == 2 {
                    if task.arg1 != 0 {
                        let s = CStr::from_ptr(task.arg1 as *const c_char);
                        let mut out = std::io::stdout().lock();
                        let _ = out.write_all(s.to_bytes());
                        let _ = out.write_all(b"\n");
                        let _ = out.flush();
                        raw::llm_drop(task.arg1);
                    }
                } else if task.ty == 4 {
                    if task.arg1 != 0 && task.arg2 != 0 {
                        if let Ok(path) = CStr::from_ptr(task.arg1 as *const c_char).to_str() {
                            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
                            {
                                let msg = CStr::from_ptr(task.arg2 as *const c_char).to_bytes();
                                let _ = f.write_all(msg);
                                let _ = f.write_all(b"\n");
                            }
                        }
                        raw::llm_drop(task.arg1);
                        raw::llm_drop(task.arg2);
                    }
                }
            }
        }
    }
    null_mut()
}

#[no_mangle]
pub extern "C" fn llm_emit_async(ty: c_long, arg1: c_long, arg2: c_long, arg3: c_long) -> c_long {
    let task = Box::into_raw(Box::new(EmissionTask { ty, arg1, arg2, arg3, next: null_mut() }));
    unsafe {
        let st = G_EMISSION.0.get();
        libc::pthread_mutex_lock(&mut (*st).mutex);
        if !(*st).started {
            let rc: c_int =
                libc::pthread_create(&mut (*st).thread_id, null(), emission_flusher_thread, null_mut());
            if rc == 0 {
                (*st).started = true;
            }
        }
        if !(*st).tail.is_null() {
            (*(*st).tail).next = task;
            (*st).tail = task;
        } else {
            (*st).head = task;
            (*st).tail = task;
        }
        libc::pthread_cond_signal(&mut (*st).cond);
        libc::pthread_mutex_unlock(&mut (*st).mutex);
    }
    0
}

#[no_mangle]
pub extern "C" fn llm_emit_wait_all() {
    unsafe {
        let st = G_EMISSION.0.get();
        libc::pthread_mutex_lock(&mut (*st).mutex);
        if !(*st).started {
            libc::pthread_mutex_unlock(&mut (*st).mutex);
            return;
        }
        (*st).shutdown = true;
        let tid = (*st).thread_id;
        libc::pthread_cond_signal(&mut (*st).cond);
        libc::pthread_mutex_unlock(&mut (*st).mutex);
        libc::pthread_join(tid, null_mut());
    }
}

#[no_mangle]
pub extern "C" fn llm_otel_emit_span(name_ptr: c_long, start: c_long, end: c_long) {
    unsafe {
        let mut trace_id: c_long = 0;
        let mut span_id: c_long = 0;
        raw::llm_otel_get_ids(&mut trace_id, &mut span_id);
        let name = if rt::maybe_ptr(name_ptr as i64) {
            CStr::from_ptr(name_ptr as *const c_char).to_string_lossy()
        } else {
            std::borrow::Cow::Borrowed("")
        };
        let json = format!(
            "{{\"trace_id\":\"{}\",\"span_id\":\"{}\",\"name\":\"{}\",\"start_time\":{},\"end_time\":{}}}",
            trace_id, span_id, name, start, end
        );
        let payload = rt::new_string(&json) as c_long;
        match std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT") {
            Ok(endpoint) if !endpoint.is_empty() => {
                llm_emit_async(
                    3,
                    rt::new_string("POST") as c_long,
                    rt::new_string(&endpoint) as c_long,
                    payload,
                );
            }
            _ => {
                llm_emit_async(2, payload, 0, 0);
            }
        }
        raw::llm_drop(name_ptr);
    }
}
