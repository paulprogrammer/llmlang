//! Typed bounded FIFO channels backed by atomic-refcounted `LlmRtHeader`
//! handles and task/thread-aware wait queues (`TaskMutex` + `TaskWaitQueue`).
//!
//! Blocking sends and receives park coroutine carrier tasks without pinning
//! the carrier OS thread, and wait on a `Condvar` when called from OS threads
//! or compute-pool workers. Panicking sibling tasks in an enclosing `par`/`fan`
//! scope wake any blocked channel operations immediately with error code `499`.

use std::collections::VecDeque;
use std::ffi::{c_int, c_long};
use std::mem::size_of;
use std::sync::{Arc, OnceLock};

use llm_memory::{
    drop_val, rt_alloc, rt_probe_and_dup, rt_register_type_bytes,
};

use crate::scheduler::llm_monotonic_ns;
use crate::scope;
use crate::sync::{TaskMutex, TaskWaitQueue};

const MAX_CHAN_CAP: c_long = 1_048_576;

#[repr(C)]
struct LlmChanBox {
    inner: *const ChannelInner,
}

struct ChanState {
    buf: VecDeque<c_long>,
    cap: usize,
    closed: bool,
}

pub(crate) struct ChannelInner {
    elem_is_ref: bool,
    state: TaskMutex<ChanState>,
    not_full: TaskWaitQueue,
    not_empty: TaskWaitQueue,
}

impl Drop for ChannelInner {
    fn drop(&mut self) {
        if self.elem_is_ref {
            let mut st = self.state.lock();
            while let Some(v) = st.buf.pop_front() {
                if v != 0 {
                    drop_val(v);
                }
            }
        }
    }
}

impl ChannelInner {
    pub(crate) fn wake_all(&self) {
        let st = self.state.lock();
        self.not_full.broadcast(&st);
        self.not_empty.broadcast(&st);
    }
}

static CHAN_RT_TYPE: OnceLock<u32> = OnceLock::new();

extern "C" fn llm_drop_chan(obj: c_long) {
    if obj == 0 {
        return;
    }
    // SAFETY: `obj` is a live `chan` payload whose refcount reached zero.
    let inner = unsafe {
        let box_ptr = obj as *mut LlmChanBox;
        let inner_ptr = (*box_ptr).inner;
        (*box_ptr).inner = std::ptr::null();
        if inner_ptr.is_null() {
            return;
        }
        Arc::from_raw(inner_ptr)
    };
    {
        let mut st = inner.state.lock();
        st.closed = true;
        inner.not_full.broadcast(&st);
        inner.not_empty.broadcast(&st);
    }
    drop(inner);
}

#[inline]
pub fn chan_rt_type() -> u32 {
    *CHAN_RT_TYPE.get_or_init(|| rt_register_type_bytes(b"chan\0", Some(llm_drop_chan)))
}

struct ChanRefGuard {
    ptr: c_long,
    owned: bool,
}

impl Drop for ChanRefGuard {
    fn drop(&mut self) {
        if self.owned {
            drop_val(self.ptr);
        }
    }
}

fn chan_from_handle(ch: c_long) -> Option<Arc<ChannelInner>> {
    if ch == 0 {
        return None;
    }
    let (ty, owned) = rt_probe_and_dup(ch)?;
    let _guard = ChanRefGuard { ptr: ch, owned };
    if ty != chan_rt_type() {
        return None;
    }
    // SAFETY: `probe_and_dup` verified `ch` is a live `chan` handle pinned by `_guard`.
    unsafe {
        let inner_ptr = (*(ch as *const LlmChanBox)).inner;
        if inner_ptr.is_null() {
            return None;
        }
        Arc::increment_strong_count(inner_ptr);
        Some(Arc::from_raw(inner_ptr))
    }
}

fn compute_deadline_ns(timeout_ms: c_long) -> i64 {
    if timeout_ms <= 0 {
        return 0;
    }
    let delta = (timeout_ms as i128).saturating_mul(1_000_000);
    let dl = (llm_monotonic_ns() as i128).saturating_add(delta);
    dl.clamp(1, i64::MAX as i128) as i64
}

fn chan_new_inner(cap: c_long, elem_is_ref: c_int) -> Result<c_long, &'static str> {
    if !(1..=MAX_CHAN_CAP).contains(&cap) {
        return Err("channel capacity must be between 1 and 1048576");
    }
    let ty = chan_rt_type();
    let payload = rt_alloc(size_of::<LlmChanBox>(), ty) as *mut LlmChanBox;
    if payload.is_null() {
        return Err("out of memory allocating channel");
    }
    let inner = Arc::new(ChannelInner {
        elem_is_ref: elem_is_ref != 0,
        state: TaskMutex::new(ChanState {
            buf: VecDeque::with_capacity((cap as usize).min(256)),
            cap: cap as usize,
            closed: false,
        }),
        not_full: TaskWaitQueue::new(),
        not_empty: TaskWaitQueue::new(),
    });
    // SAFETY: `payload` points to newly allocated `LlmChanBox` bytes.
    unsafe {
        (*payload).inner = Arc::into_raw(inner);
    }
    scope::clear_error();
    Ok(payload as c_long)
}

#[no_mangle]
pub extern "C-unwind" fn llm_chan_new(cap: c_long, elem_is_ref: c_int) -> c_long {
    match chan_new_inner(cap, elem_is_ref) {
        Ok(h) => h,
        Err(msg) => scope::raise_static_panic(msg),
    }
}

#[no_mangle]
pub extern "C" fn llm_chan_send(ch: c_long, val: c_long, timeout_ms: c_long) -> c_long {
    let Some(inner) = chan_from_handle(ch) else {
        scope::set_error(400, c"invalid channel handle");
        return 0;
    };
    let deadline_ns = compute_deadline_ns(timeout_ms);
    let mut registered = false;
    let mut st = inner.state.lock();
    loop {
        if scope::is_current_scope_cancelled() {
            drop(st);
            if inner.elem_is_ref && val != 0 {
                drop_val(val);
            }
            scope::set_error(499, c"scope cancelled");
            return 0;
        }
        if st.closed {
            drop(st);
            if inner.elem_is_ref && val != 0 {
                drop_val(val);
            }
            scope::set_error(410, c"channel closed");
            return 0;
        }
        if st.buf.len() < st.cap {
            st.buf.push_back(val);
            inner.not_empty.signal(&st);
            drop(st);
            scope::clear_error();
            return 1;
        }
        if timeout_ms == 0 {
            drop(st);
            if inner.elem_is_ref && val != 0 {
                drop_val(val);
            }
            scope::set_error(408, c"channel timeout");
            return 0;
        }
        if deadline_ns > 0 && (llm_monotonic_ns() as i64) >= deadline_ns {
            drop(st);
            if inner.elem_is_ref && val != 0 {
                drop_val(val);
            }
            scope::set_error(408, c"channel timeout");
            return 0;
        }
        if !registered {
            if !scope::register_cancel_channel(Arc::downgrade(&inner)) {
                continue;
            }
            registered = true;
        }
        let (next_st, _) = inner.not_full.wait(&inner.state, st, deadline_ns);
        st = next_st;
    }
}

#[no_mangle]
pub extern "C" fn llm_chan_recv(ch: c_long, timeout_ms: c_long) -> c_long {
    let Some(inner) = chan_from_handle(ch) else {
        scope::set_error(400, c"invalid channel handle");
        return 0;
    };
    let deadline_ns = compute_deadline_ns(timeout_ms);
    let mut registered = false;
    let mut st = inner.state.lock();
    loop {
        if let Some(v) = st.buf.pop_front() {
            inner.not_full.signal(&st);
            drop(st);
            scope::clear_error();
            return v;
        }
        if scope::is_current_scope_cancelled() {
            drop(st);
            scope::set_error(499, c"scope cancelled");
            return 0;
        }
        if st.closed {
            drop(st);
            scope::set_error(410, c"channel closed");
            return 0;
        }
        if timeout_ms == 0 {
            drop(st);
            scope::set_error(408, c"channel timeout");
            return 0;
        }
        if deadline_ns > 0 && (llm_monotonic_ns() as i64) >= deadline_ns {
            drop(st);
            scope::set_error(408, c"channel timeout");
            return 0;
        }
        if !registered {
            if !scope::register_cancel_channel(Arc::downgrade(&inner)) {
                continue;
            }
            registered = true;
        }
        let (next_st, _) = inner.not_empty.wait(&inner.state, st, deadline_ns);
        st = next_st;
    }
}

#[no_mangle]
pub extern "C" fn llm_chan_close(ch: c_long) -> c_long {
    let Some(inner) = chan_from_handle(ch) else {
        scope::set_error(400, c"invalid channel handle");
        return 0;
    };
    let mut st = inner.state.lock();
    let changed = if !st.closed {
        st.closed = true;
        inner.not_full.broadcast(&st);
        inner.not_empty.broadcast(&st);
        1
    } else {
        0
    };
    drop(st);
    scope::clear_error();
    changed
}

#[no_mangle]
pub extern "C" fn llm_chan_len(ch: c_long) -> c_long {
    let Some(inner) = chan_from_handle(ch) else {
        return 0;
    };
    let len = inner.state.lock().buf.len() as c_long;
    len
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn channel_fifo_nonblocking_close_and_drain() {
        let ch = llm_chan_new(2, 0);
        assert!(ch != 0);
        assert_eq!(llm_chan_len(ch), 0);

        assert_eq!(llm_chan_send(ch, 10, 0), 1);
        assert_eq!(llm_chan_send(ch, 20, 0), 1);
        assert_eq!(llm_chan_len(ch), 2);
        assert_eq!(llm_chan_send(ch, 30, 0), 0);
        assert_eq!(scope::test_last_error_code(), 408);

        assert_eq!(llm_chan_close(ch), 1);
        assert_eq!(llm_chan_close(ch), 0);
        assert_eq!(llm_chan_send(ch, 30, -1), 0);
        assert_eq!(scope::test_last_error_code(), 410);

        assert_eq!(llm_chan_recv(ch, 0), 10);
        assert_eq!(llm_chan_recv(ch, 0), 20);
        assert_eq!(llm_chan_len(ch), 0);
        assert_eq!(llm_chan_recv(ch, -1), 0);
        assert_eq!(scope::test_last_error_code(), 410);

        drop_val(ch);
    }

    #[test]
    fn channel_timed_recv_and_send() {
        let ch = llm_chan_new(1, 0);
        assert_eq!(llm_chan_recv(ch, 5), 0);
        assert_eq!(scope::test_last_error_code(), 408);

        assert_eq!(llm_chan_send(ch, 99, 5), 1);
        assert_eq!(llm_chan_send(ch, 100, 5), 0);
        assert_eq!(scope::test_last_error_code(), 408);

        assert_eq!(llm_chan_recv(ch, 5), 99);
        assert_eq!(scope::test_last_error_code(), 0);
        drop_val(ch);
    }

    #[test]
    fn channel_backpressure_across_threads() {
        let ch = llm_chan_new(2, 0);
        let produced = Arc::new(AtomicUsize::new(0));
        let p2 = Arc::clone(&produced);
        let t = std::thread::spawn(move || {
            for i in 1..=200 {
                assert_eq!(llm_chan_send(ch, i, -1), 1);
                p2.fetch_add(1, Ordering::Relaxed);
            }
            llm_chan_close(ch);
        });
        let mut sum = 0;
        loop {
            let v = llm_chan_recv(ch, -1);
            if scope::test_last_error_code() == 410 {
                break;
            }
            assert_eq!(scope::test_last_error_code(), 0);
            sum += v;
        }
        t.join().unwrap();
        assert_eq!(produced.load(Ordering::Relaxed), 200);
        assert_eq!(sum, (200 * 201) / 2);
        drop_val(ch);
    }

    #[test]
    fn channel_drop_releases_buffered_owned_strings() {
        let s1 = llm_memory::alloc_string_bytes(b"unconsumed-1") as c_long;
        let s2 = llm_memory::alloc_string_bytes(b"unconsumed-2") as c_long;
        assert!(llm_memory::rt_is_type(s1, llm_memory::RT_TYPE_STRING));
        assert!(llm_memory::rt_is_type(s2, llm_memory::RT_TYPE_STRING));
        let ch = llm_chan_new(4, 1);
        assert_eq!(llm_chan_send(ch, s1, 0), 1);
        assert_eq!(llm_chan_send(ch, s2, 0), 1);
        drop_val(ch);
        assert!(!llm_memory::rt_is_type(s1, llm_memory::RT_TYPE_STRING));
        assert!(!llm_memory::rt_is_type(s2, llm_memory::RT_TYPE_STRING));
    }
}
