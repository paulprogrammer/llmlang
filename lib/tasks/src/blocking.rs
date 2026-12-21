use std::collections::VecDeque;
use std::ffi::{c_long, c_ulong, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::scheduler::{
    env_long, llm_in_task, llm_task_current, llm_task_park, llm_task_prepare_park, llm_task_wake,
    LlmTask,
};
use crate::sys;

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

struct BlockingState {
    queue: VecDeque<BlockingJob>,
    started: bool,
    shutdown: bool,
    alive: usize,
    handles: Vec<JoinHandle<()>>,
}

static G_BLK_STATE: Mutex<BlockingState> = Mutex::new(BlockingState {
    queue: VecDeque::new(),
    started: false,
    shutdown: false,
    alive: 0,
    handles: Vec::new(),
});
static G_BLK_CV: Condvar = Condvar::new();
static G_BLK_DONE_CV: Condvar = Condvar::new();

fn blocking_worker() {
    sys::block_async_signals();
    loop {
        let job = {
            let mut st = G_BLK_STATE.lock().unwrap_or_else(|e| e.into_inner());
            while st.queue.is_empty() && !st.shutdown {
                st = G_BLK_CV.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            match st.queue.pop_front() {
                Some(j) => j,
                None if st.shutdown => {
                    st.alive = st.alive.saturating_sub(1);
                    if st.alive == 0 {
                        G_BLK_DONE_CV.notify_all();
                    }
                    break;
                }
                None => continue,
            }
        };
        (job.run)(job.arg);
        if !job.task.is_null() {
            llm_task_wake(job.task, job.token);
        }
    }
}

fn ensure_blocking_pool_locked(st: &mut BlockingState) -> bool {
    if st.shutdown {
        return false;
    }
    if !st.started {
        let n = env_long("LLM_BLOCKING_THREADS", 4, 1, 256) as usize;
        for _ in 0..n {
            if let Ok(h) = std::thread::Builder::new().spawn(blocking_worker) {
                st.alive += 1;
                st.handles.push(h);
            }
        }
        st.started = true;
    }
    true
}

/// Drains queued and in-flight blocking worker jobs up to `timeout_ms`.
/// Returns `true` if all workers drained cleanly, or `false` on timeout.
pub fn shutdown_blocking_pool(timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut st = G_BLK_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if !st.started && st.alive == 0 {
        st.shutdown = false;
        return true;
    }
    st.shutdown = true;
    G_BLK_CV.notify_all();
    while st.alive > 0 {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let (next, res) = G_BLK_DONE_CV
            .wait_timeout(st, rem)
            .unwrap_or_else(|e| e.into_inner());
        st = next;
        if res.timed_out() && st.alive > 0 {
            break;
        }
    }
    let drained = st.alive == 0;
    let handles = std::mem::take(&mut st.handles);
    if drained {
        st.started = false;
        st.shutdown = false;
    }
    drop(st);

    if drained {
        for h in handles {
            let _ = h.join();
        }
    }
    // On timeout, dropping `handles` detaches wedged workers so process exit does not deadlock.
    drained
}

/// Runs `f` on the blocking pool (disk I/O, DNS); inside a task the task parks.
pub fn blocking<F: FnOnce() -> R, R>(f: F) -> R {
    if llm_in_task() == 0 {
        return f();
    }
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
        let mut st = G_BLK_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !ensure_blocking_pool_locked(&mut st) {
            drop(st);
            let f = slot.f.take().unwrap();
            return f();
        }
        st.queue.push_back(job);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    static TEST_MUTEX: Mutex<()> = Mutex::new(());

    fn enqueue_test_job(run: fn(*mut c_void), arg: *mut c_void) {
        let mut st = G_BLK_STATE.lock().unwrap_or_else(|e| e.into_inner());
        assert!(ensure_blocking_pool_locked(&mut st));
        st.queue.push_back(BlockingJob {
            run,
            arg,
            task: std::ptr::null_mut(),
            token: 0,
        });
        G_BLK_CV.notify_one();
    }

    #[test]
    fn shutdown_drains_queued_blocking_work() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let done = Arc::new(AtomicBool::new(false));
        let ptr = Arc::into_raw(Arc::clone(&done)) as *mut c_void;
        fn job_fn(p: *mut c_void) {
            std::thread::sleep(Duration::from_millis(25));
            let flag = unsafe { Arc::from_raw(p as *const AtomicBool) };
            flag.store(true, Ordering::Release);
        }
        enqueue_test_job(job_fn, ptr);
        assert!(shutdown_blocking_pool(2000));
        assert!(done.load(Ordering::Acquire));
    }

    #[test]
    fn shutdown_respects_bounded_timeout() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let ptr = Arc::into_raw(Arc::clone(&release)) as *mut c_void;
        fn slow_job(p: *mut c_void) {
            let pair = unsafe { Arc::from_raw(p as *const (Mutex<bool>, Condvar)) };
            let mut g = pair.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*g {
                g = pair.1.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        }
        enqueue_test_job(slow_job, ptr);
        std::thread::sleep(Duration::from_millis(20));

        let t0 = Instant::now();
        let drained = shutdown_blocking_pool(60);
        let elapsed = t0.elapsed();
        assert!(!drained);
        assert!(elapsed < Duration::from_millis(500), "took {:?}", elapsed);

        // Unblock the sleeping test worker cleanly and reset pool state for subsequent tests.
        {
            let mut g = release.0.lock().unwrap_or_else(|e| e.into_inner());
            *g = true;
            release.1.notify_all();
        }
        let mut st = G_BLK_STATE.lock().unwrap_or_else(|e| e.into_inner());
        while st.alive > 0 {
            st = G_BLK_DONE_CV.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.started = false;
        st.shutdown = false;
    }

    #[test]
    fn blocking_outside_task_runs_inline() {
        extern "C" fn dbl(p: *mut c_void) -> c_long {
            (p as c_long) * 2
        }
        assert_eq!(llm_rt_blocking(dbl, 21 as *mut c_void), 42);
    }
}
