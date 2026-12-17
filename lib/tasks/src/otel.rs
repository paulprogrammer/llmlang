//! OTel per-task/per-thread span context and asynchronous telemetry emission queue.

use crate::{current_task_otel_stack, llm_monotonic_ns};
use llm_rt_sys as rt;
use llm_rt_sys::raw;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{c_char, c_long};
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread::JoinHandle;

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

static NEXT_THREAD_TAG: AtomicI64 = AtomicI64::new(1);

thread_local! {
    static THREAD_OTEL_STACK: RefCell<OtelStack> = const { RefCell::new(OtelStack::new()) };
    static THREAD_TAG: c_long = NEXT_THREAD_TAG.fetch_add(1, Ordering::Relaxed) as c_long;
}

static G_OTEL_SPAN_SEQ: AtomicI64 = AtomicI64::new(0);

#[inline]
fn otel_get_ids() -> (c_long, c_long) {
    let mut trace_id: c_long = 0;
    let mut span_id: c_long = 0;
    // SAFETY: writes into two valid stack `c_long` out-parameters.
    unsafe { raw::llm_otel_get_ids(&mut trace_id, &mut span_id) };
    (trace_id, span_id)
}

#[inline]
fn otel_set_ids(trace_id: c_long, span_id: c_long) {
    // SAFETY: updates the current thread/task OTel IDs in C TLS.
    unsafe { raw::llm_otel_set_ids(trace_id, span_id) };
}

#[no_mangle]
pub extern "C" fn llm_otel_enter_span() -> c_long {
    let (mut trace_id, span_id) = otel_get_ids();

    // SAFETY: `current_task_otel_stack` returns the current carrier task's stack, exclusively owned on this thread.
    if let Some(stack) = unsafe { current_task_otel_stack() } {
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
    let tid = THREAD_TAG.with(|&t| t);
    let new_span_id = (r ^ tid).wrapping_add(seq);
    otel_set_ids(trace_id, new_span_id);
    new_span_id
}

#[no_mangle]
pub extern "C" fn llm_otel_exit_span() {
    // SAFETY: `current_task_otel_stack` returns the current carrier task's stack on this thread.
    let prev = if let Some(stack) = unsafe { current_task_otel_stack() } {
        stack.pop()
    } else {
        THREAD_OTEL_STACK.with(|s| s.borrow_mut().pop())
    };
    let (trace_id, span_id) = match prev {
        Some(f) => (f.trace_id, f.span_id),
        None => (0, 0),
    };
    otel_set_ids(trace_id, span_id);
}

#[no_mangle]
pub extern "C" fn llm_otel_get_context() -> c_long {
    let (trace_id, span_id) = otel_get_ids();
    let s = format!("{}:{}", trace_id, span_id);
    rt::new_string(&s) as c_long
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
}

struct EmissionState {
    queue: VecDeque<EmissionTask>,
    shutdown: bool,
    worker: Option<JoinHandle<()>>,
}

static G_EMISSION: Mutex<EmissionState> = Mutex::new(EmissionState {
    queue: VecDeque::new(),
    shutdown: false,
    worker: None,
});
static G_EMISSION_CV: Condvar = Condvar::new();
static G_OTEL_HTTP_WARNED: AtomicBool = AtomicBool::new(false);

fn run_emission_task(task: EmissionTask) {
    if task.ty == 1 || task.ty == 3 {
        let res = if rt::has_http_client() {
            rt::call_http_client(task.arg1 as i64, task.arg2 as i64, task.arg3 as i64)
        } else {
            if !G_OTEL_HTTP_WARNED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "otel: HTTP export needs the fetch component (I otel or oe links it); printing spans"
                );
            }
            if task.arg3 != 0 {
                // SAFETY: `task.arg3` is an owned runtime NUL-terminated string.
                if let Some(bytes) = unsafe { rt::cstr_bytes(task.arg3 as *const c_char) } {
                    let mut out = std::io::stdout().lock();
                    let _ = out.write_all(bytes);
                    let _ = out.write_all(b"\n");
                }
            }
            0
        };
        rt::drop_value(res);
        rt::drop_value(task.arg1 as i64);
        rt::drop_value(task.arg2 as i64);
        if task.arg3 != 0 {
            rt::drop_value(task.arg3 as i64);
        }
    } else if task.ty == 2 {
        if task.arg1 != 0 {
            // SAFETY: `task.arg1` is an owned runtime NUL-terminated string.
            if let Some(bytes) = unsafe { rt::cstr_bytes(task.arg1 as *const c_char) } {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.write_all(b"\n");
                let _ = out.flush();
            }
            rt::drop_value(task.arg1 as i64);
        }
    } else if task.ty == 4 {
        if task.arg1 != 0 && task.arg2 != 0 {
            // SAFETY: `task.arg1` and `task.arg2` are owned runtime NUL-terminated strings.
            if let (Some(path), Some(msg)) = (
                unsafe { rt::cstr_str(task.arg1 as *const c_char) },
                unsafe { rt::cstr_bytes(task.arg2 as *const c_char) },
            ) {
                if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
                    let _ = f.write_all(msg);
                    let _ = f.write_all(b"\n");
                }
            }
            rt::drop_value(task.arg1 as i64);
            rt::drop_value(task.arg2 as i64);
        }
    }
}

fn emission_flusher_thread() {
    loop {
        let task = {
            let mut st = G_EMISSION.lock().unwrap_or_else(|e| e.into_inner());
            while st.queue.is_empty() && !st.shutdown {
                st = G_EMISSION_CV.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            match st.queue.pop_front() {
                Some(t) => t,
                None if st.shutdown => break,
                None => continue,
            }
        };
        run_emission_task(task);
    }
}

#[no_mangle]
pub extern "C" fn llm_emit_async(ty: c_long, arg1: c_long, arg2: c_long, arg3: c_long) -> c_long {
    let mut st = G_EMISSION.lock().unwrap_or_else(|e| e.into_inner());
    if st.worker.is_none() {
        st.shutdown = false;
        if let Ok(handle) = std::thread::Builder::new().spawn(emission_flusher_thread) {
            st.worker = Some(handle);
        }
    }
    st.queue.push_back(EmissionTask { ty, arg1, arg2, arg3 });
    G_EMISSION_CV.notify_one();
    0
}

#[no_mangle]
pub extern "C" fn llm_emit_wait_all() {
    let handle = {
        let mut st = G_EMISSION.lock().unwrap_or_else(|e| e.into_inner());
        let Some(h) = st.worker.take() else {
            return;
        };
        st.shutdown = true;
        G_EMISSION_CV.notify_one();
        h
    };
    let _ = handle.join();
    // Release VecDeque backing memory so Valgrind sees 0 bytes in use at exit.
    let mut st = G_EMISSION.lock().unwrap_or_else(|e| e.into_inner());
    if st.queue.is_empty() {
        st.queue = VecDeque::new();
    }
    st.shutdown = false;
}

#[no_mangle]
pub extern "C" fn llm_otel_emit_span(name_ptr: c_long, start: c_long, end: c_long) {
    let (trace_id, span_id) = otel_get_ids();
    // SAFETY: `name_ptr` is an llmlang string argument (or integer/null).
    let name = unsafe { rt::arg_cstr_bytes(name_ptr as i64) }
        .map(String::from_utf8_lossy)
        .unwrap_or_default();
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
}
