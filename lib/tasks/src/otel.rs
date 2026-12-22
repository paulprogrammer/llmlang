//! OTel per-task/per-thread span context and asynchronous telemetry emission queue.

use crate::{http_client_hook, llm_monotonic_ns, raw, with_current_task_otel_stack};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_long;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

fn new_rt_string(s: &str) -> c_long {
    let b = s.as_bytes();
    let cut = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    llm_memory::alloc_string_bytes(&b[..cut]) as c_long
}

pub const LLM_OTEL_STACK_DEPTH: usize = 256;

#[derive(Clone, Copy, Default)]
pub struct OtelFrame {
    pub trace_id: c_long,
    pub span_id: c_long,
}

pub struct OtelStack {
    frames: Vec<OtelFrame>,
}

impl OtelStack {
    pub const fn new() -> Self {
        OtelStack { frames: Vec::new() }
    }

    pub fn push(&mut self, trace_id: c_long, span_id: c_long) {
        if self.frames.len() < LLM_OTEL_STACK_DEPTH {
            self.frames.push(OtelFrame { trace_id, span_id });
        }
    }

    pub fn pop(&mut self) -> Option<OtelFrame> {
        self.frames.pop()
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

    if with_current_task_otel_stack(|stack| stack.push(trace_id, span_id)).is_none() {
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
    let prev = match with_current_task_otel_stack(|stack| stack.pop()) {
        Some(frame) => frame,
        None => THREAD_OTEL_STACK.with(|s| s.borrow_mut().pop()),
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
    new_rt_string(&s)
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
    alive: bool,
    worker: Option<JoinHandle<()>>,
}

static G_EMISSION: Mutex<EmissionState> = Mutex::new(EmissionState {
    queue: VecDeque::new(),
    shutdown: false,
    alive: false,
    worker: None,
});
static G_EMISSION_CV: Condvar = Condvar::new();
static G_EMISSION_DONE_CV: Condvar = Condvar::new();
static G_OTEL_HTTP_WARNED: AtomicBool = AtomicBool::new(false);

fn run_emission_task(task: EmissionTask) {
    if task.ty == 1 || task.ty == 3 {
        let res = if let Some(client) = http_client_hook() {
            client(task.arg1, task.arg2, task.arg3)
        } else {
            if !G_OTEL_HTTP_WARNED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "otel: HTTP export needs the fetch component (I otel or oe links it); printing spans"
                );
            }
            if task.arg3 != 0 {
                llm_memory::with_arg_cstr_bytes(task.arg3 as i64, |bytes| {
                    let mut out = std::io::stdout().lock();
                    let _ = out.write_all(bytes);
                    let _ = out.write_all(b"\n");
                });
            }
            0
        };
        llm_memory::drop_val(res);
        llm_memory::drop_val(task.arg1);
        llm_memory::drop_val(task.arg2);
        if task.arg3 != 0 {
            llm_memory::drop_val(task.arg3);
        }
    } else if task.ty == 2 {
        if task.arg1 != 0 {
            llm_memory::with_arg_cstr_bytes(task.arg1 as i64, |bytes| {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.write_all(b"\n");
                let _ = out.flush();
            });
            llm_memory::drop_val(task.arg1);
        }
    } else if task.ty == 4 {
        if task.arg1 != 0 && task.arg2 != 0 {
            llm_memory::with_arg_cstr_str(task.arg1 as i64, |path| {
                llm_memory::with_arg_cstr_bytes(task.arg2 as i64, |msg| {
                    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
                        let _ = f.write_all(msg);
                        let _ = f.write_all(b"\n");
                    }
                });
            });
            llm_memory::drop_val(task.arg1);
            llm_memory::drop_val(task.arg2);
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
                None if st.shutdown => {
                    st.alive = false;
                    G_EMISSION_DONE_CV.notify_all();
                    break;
                }
                None => continue,
            }
        };
        run_emission_task(task);
    }
}

fn json_escape_into(out: &mut String, s: &str) {
    use std::fmt::Write;
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

fn emission_queue_max() -> usize {
    std::env::var("LLM_OTEL_QUEUE_MAX")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map(|v| v.clamp(1, 1_048_576))
        .unwrap_or(16384)
}

fn drop_emission_task_args(ty: c_long, arg1: c_long, arg2: c_long, arg3: c_long) {
    if ty == 1 || ty == 3 {
        if arg1 != 0 {
            llm_memory::drop_val(arg1);
        }
        if arg2 != 0 {
            llm_memory::drop_val(arg2);
        }
        if arg3 != 0 {
            llm_memory::drop_val(arg3);
        }
    } else if ty == 2 {
        if arg1 != 0 {
            llm_memory::drop_val(arg1);
        }
    } else if ty == 4 {
        if arg1 != 0 {
            llm_memory::drop_val(arg1);
        }
        if arg2 != 0 {
            llm_memory::drop_val(arg2);
        }
    }
}

fn emit_async_owned(ty: c_long, arg1: c_long, arg2: c_long, arg3: c_long) -> c_long {
    let max_q = emission_queue_max();
    let mut st = G_EMISSION.lock().unwrap_or_else(|e| e.into_inner());
    if st.queue.len() >= max_q {
        drop(st);
        drop_emission_task_args(ty, arg1, arg2, arg3);
        return 0;
    }
    if st.worker.is_none() {
        st.shutdown = false;
        match std::thread::Builder::new().spawn(emission_flusher_thread) {
            Ok(handle) => {
                st.alive = true;
                st.worker = Some(handle);
            }
            Err(_) => {
                drop(st);
                drop_emission_task_args(ty, arg1, arg2, arg3);
                return 0;
            }
        }
    }
    st.queue.push_back(EmissionTask { ty, arg1, arg2, arg3 });
    G_EMISSION_CV.notify_one();
    0
}

#[no_mangle]
pub extern "C" fn llm_emit_async(ty: c_long, arg1: c_long, arg2: c_long, arg3: c_long) -> c_long {
    let (a1, a2, a3) = if ty == 1 || ty == 3 {
        (
            if arg1 != 0 { llm_memory::dup(arg1) } else { 0 },
            if arg2 != 0 { llm_memory::dup(arg2) } else { 0 },
            if arg3 != 0 { llm_memory::dup(arg3) } else { 0 },
        )
    } else if ty == 2 {
        (if arg1 != 0 { llm_memory::dup(arg1) } else { 0 }, 0, 0)
    } else if ty == 4 {
        (
            if arg1 != 0 { llm_memory::dup(arg1) } else { 0 },
            if arg2 != 0 { llm_memory::dup(arg2) } else { 0 },
            0,
        )
    } else {
        (arg1, arg2, arg3)
    };
    emit_async_owned(ty, a1, a2, a3)
}

pub(crate) fn shutdown_otel(timeout_ms: Option<u64>) -> bool {
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    let mut st = G_EMISSION.lock().unwrap_or_else(|e| e.into_inner());
    if st.worker.is_none() && !st.alive {
        st.shutdown = false;
        return true;
    }
    st.shutdown = true;
    G_EMISSION_CV.notify_one();
    while st.alive {
        match deadline {
            None => {
                st = G_EMISSION_DONE_CV.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (next, res) = G_EMISSION_DONE_CV
                    .wait_timeout(st, rem)
                    .unwrap_or_else(|e| e.into_inner());
                st = next;
                if res.timed_out() && st.alive {
                    break;
                }
            }
        }
    }
    let drained = !st.alive;
    let handle = st.worker.take();
    if drained {
        if st.queue.is_empty() {
            st.queue = VecDeque::new();
        }
        st.shutdown = false;
    }
    drop(st);

    if drained {
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
    drained
}

#[no_mangle]
pub extern "C" fn llm_emit_wait_all() {
    let _ = shutdown_otel(None);
}

#[no_mangle]
pub extern "C" fn llm_otel_emit_span(name_ptr: c_long, start: c_long, end: c_long) {
    let (trace_id, span_id) = otel_get_ids();
    let name = llm_memory::with_arg_cstr_bytes(name_ptr as i64, |b| {
        String::from_utf8_lossy(b).into_owned()
    })
    .unwrap_or_default();
    let mut escaped_name = String::with_capacity(name.len());
    json_escape_into(&mut escaped_name, &name);
    let json = format!(
        "{{\"trace_id\":\"{}\",\"span_id\":\"{}\",\"name\":\"{}\",\"start_time\":{},\"end_time\":{}}}",
        trace_id, span_id, escaped_name, start, end
    );
    let payload = new_rt_string(&json);
    match std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT") {
        Ok(endpoint) if !endpoint.is_empty() => {
            emit_async_owned(3, new_rt_string("POST"), new_rt_string(&endpoint), payload);
        }
        _ => {
            emit_async_owned(2, payload, 0, 0);
        }
    }
}
