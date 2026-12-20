use std::collections::VecDeque;
use std::ffi::{c_long, c_ulong, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Condvar, Mutex, Once};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocking_outside_task_runs_inline() {
        extern "C" fn dbl(p: *mut c_void) -> c_long {
            (p as c_long) * 2
        }
        assert_eq!(llm_rt_blocking(dbl, 21 as *mut c_void), 42);
    }
}
