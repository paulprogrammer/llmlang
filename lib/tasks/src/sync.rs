use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ffi::{c_int, c_long, c_ulong, c_void};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::raw;
use crate::scheduler::{
    llm_in_task, llm_task_current, llm_task_park, llm_task_prepare_park, llm_task_wake, LlmTask,
};
use crate::sys;

// ---------------------------------------------------------------------------
// Safe Rust task-aware Mutex & WaitQueue (zero unsafe)
// ---------------------------------------------------------------------------

/// Standard mutex wrapper paired with [`TaskWaitQueue`].
pub struct TaskMutex<T>(Mutex<T>);

impl<T> TaskMutex<T> {
    pub const fn new(value: T) -> Self {
        TaskMutex(Mutex::new(value))
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

enum RustWaiter {
    Task { task: usize, token: c_ulong },
    Thread(Arc<(Mutex<bool>, Condvar)>),
}

/// Safe task-aware FIFO wait queue paired with a [`TaskMutex`].
pub struct TaskWaitQueue {
    waiters: Mutex<VecDeque<RustWaiter>>,
}

impl TaskWaitQueue {
    pub const fn new() -> Self {
        TaskWaitQueue { waiters: Mutex::new(VecDeque::new()) }
    }

    /// Releases `guard` on `lock` while waiting (parking the current task or
    /// blocking an OS thread) and re-acquires `lock` before returning
    /// `(guard, signaled)`.
    pub fn wait<'a, T>(
        &self,
        lock: &'a TaskMutex<T>,
        guard: MutexGuard<'a, T>,
        deadline_ns: i64,
    ) -> (MutexGuard<'a, T>, bool) {
        if llm_in_task() != 0 {
            let task = llm_task_current() as usize;
            let token = llm_task_prepare_park();
            {
                let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
                q.push_back(RustWaiter::Task { task, token });
            }
            drop(guard);
            let _ = llm_task_park(deadline_ns as c_long);
            let guard = lock.lock();
            let removed = {
                let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
                let pos = q
                    .iter()
                    .position(|w| matches!(w, RustWaiter::Task { task: t, token: tk } if *t == task && *tk == token));
                if let Some(i) = pos {
                    q.remove(i);
                }
                if q.is_empty() {
                    *q = VecDeque::new();
                }
                pos.is_some()
            };
            return (guard, !removed);
        }

        let entry = Arc::new((Mutex::new(false), Condvar::new()));
        {
            let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(RustWaiter::Thread(Arc::clone(&entry)));
        }
        drop(guard);
        {
            let mut sig = entry.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*sig {
                if deadline_ns > 0 {
                    let rem = deadline_ns - (sys::monotonic_ns() as i64);
                    if rem <= 0 {
                        break;
                    }
                    let (g, _) = entry
                        .1
                        .wait_timeout(sig, Duration::from_nanos(rem as u64))
                        .unwrap_or_else(|e| e.into_inner());
                    sig = g;
                } else {
                    sig = entry.1.wait(sig).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        let guard = lock.lock();
        let signaled = *entry.0.lock().unwrap_or_else(|e| e.into_inner());
        let removed = if signaled {
            false
        } else {
            let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            let pos = q
                .iter()
                .position(|w| matches!(w, RustWaiter::Thread(p) if Arc::ptr_eq(p, &entry)));
            if let Some(i) = pos {
                q.remove(i);
            }
            if q.is_empty() {
                *q = VecDeque::new();
            }
            pos.is_some()
        };
        (guard, signaled || !removed)
    }

    /// Wakes one waiter (FIFO). Caller must hold the associated [`TaskMutex`].
    pub fn signal<T>(&self, _guard: &MutexGuard<'_, T>) -> bool {
        let waiter = {
            let mut q = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            let w = q.pop_front();
            if q.is_empty() {
                *q = VecDeque::new();
            }
            w
        };
        match waiter {
            Some(RustWaiter::Task { task, token }) => {
                llm_task_wake(task as *mut LlmTask, token);
                true
            }
            Some(RustWaiter::Thread(entry)) => {
                let mut sig = entry.0.lock().unwrap_or_else(|e| e.into_inner());
                *sig = true;
                entry.1.notify_one();
                true
            }
            None => false,
        }
    }

    /// Wakes all waiters. Caller must hold the associated [`TaskMutex`].
    pub fn broadcast<T>(&self, guard: &MutexGuard<'_, T>) {
        while self.signal(guard) {}
    }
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

// SAFETY: caller holds `(*q).mu` and `target` points to a stack/heap `LlmWaiter`.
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
                    ts.tv_sec = ((ts.tv_sec as i64) + d / 1_000_000_000 + ns / 1_000_000_000) as _;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waitq_between_os_threads() {
        let sh = Arc::new((TaskMutex::new(false), TaskWaitQueue::new()));
        let sh2 = sh.clone();
        let th = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut ready = sh2.0.lock();
            *ready = true;
            sh2.1.signal(&ready);
        });
        let mut ready = sh.0.lock();
        let dl = sys::monotonic_ns() as i64 + 2_000_000_000;
        while !*ready {
            let ok;
            (ready, ok) = sh.1.wait(&sh.0, ready, dl);
            assert!(ok);
        }
        drop(ready);
        th.join().unwrap();
    }

    #[test]
    fn waitq_timeout_returns_false() {
        let m = TaskMutex::new(());
        let q = TaskWaitQueue::new();
        let g = m.lock();
        let dl = sys::monotonic_ns() as i64 + 5_000_000;
        let (_g, signaled) = q.wait(&m, g, dl);
        assert!(!signaled);
    }
}
