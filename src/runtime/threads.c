#include "common.h"
#include <errno.h>

// Defined as global constants in the LLVM module
extern const long llm_max_threads;
extern const long llm_queue_size;

typedef struct llm_task_handle llm_task_handle_t;

typedef struct {
    void* (*fn)(void*);
    void* arg;
    llm_task_handle_t* handle;
} llm_work_item_t;

typedef struct {
    llm_work_item_t* queue;
    int head, tail, count;
    pthread_mutex_t mutex;
    pthread_cond_t cond;
    pthread_cond_t done_cond;
    pthread_t* threads;
    int workers_alive;
    int shutdown;
} llm_pool_t;

static llm_pool_t* pool = NULL;

struct llm_task_handle {
    void* result;
    pthread_mutex_t mutex;
    pthread_cond_t cond;
    int done;
    // A coroutine joining from inside a task parks instead of blocking its
    // carrier thread (core-tasks); the completing worker wakes it.
    LlmTask* waiter;
    unsigned long waiter_token;
};

static void llm_complete(llm_task_handle_t* h, void* result) {
    pthread_mutex_lock(&h->mutex);
    h->result = result;
    h->done = 1;
    LlmTask* waiter = h->waiter;
    unsigned long token = h->waiter_token;
    pthread_cond_signal(&h->cond);
    pthread_mutex_unlock(&h->mutex);
    if (waiter) llm_task_wake(waiter, token);
}

static void complete_on_unwind(llm_work_item_t** w) {
    if (*w) llm_complete((*w)->handle, NULL);
}

static void llm_do_work() {
    pthread_mutex_lock(&pool->mutex);
    if (pool->count == 0) {
        pthread_mutex_unlock(&pool->mutex);
        return;
    }
    llm_work_item_t work = pool->queue[pool->head];
    pool->head = (pool->head + 1) % llm_queue_size;
    pool->count--;
    pthread_mutex_unlock(&pool->mutex);

    // A work item can run on a joiner's stack (llm_join helps): if it
    // panics there, the unwind passes through here on its way to the
    // joiner's trap. Complete the handle (result 0) first, or anything
    // else waiting on it waits forever.
    llm_work_item_t* unfinished __attribute__((cleanup(complete_on_unwind))) = &work;
    void* result = work.fn(work.arg);
    unfinished = NULL;
    llm_complete(work.handle, result);
}

void* llm_worker(void* arg) {
    (void)arg;
    while (1) {
        pthread_mutex_lock(&pool->mutex);
        while (pool->count == 0 && !pool->shutdown) {
            pthread_cond_wait(&pool->cond, &pool->mutex);
        }
        if (pool->count == 0 && pool->shutdown) {
            pool->workers_alive--;
            pthread_cond_broadcast(&pool->done_cond);
            pthread_mutex_unlock(&pool->mutex);
            break;
        }
        pthread_mutex_unlock(&pool->mutex);
        llm_do_work();
    }
    return NULL;
}

void llm_init_pool() {
    if (pool) return;
    pool = calloc(1, sizeof(llm_pool_t));
    pool->queue = calloc(llm_queue_size, sizeof(llm_work_item_t));
    pool->threads = calloc(llm_max_threads, sizeof(pthread_t));
    
    pthread_mutex_init(&pool->mutex, NULL);
    pthread_cond_init(&pool->cond, NULL);
    pthread_cond_init(&pool->done_cond, NULL);
    pool->workers_alive = (int)llm_max_threads;
    for (int i = 0; i < llm_max_threads; i++) {
        pthread_create(&pool->threads[i], NULL, llm_worker, NULL);
    }
}

long llm_fork(long fn_ptr, long arg_ptr) {
    if (!pool) llm_init_pool();

    llm_task_handle_t* handle = calloc(1, sizeof(llm_task_handle_t));
    pthread_mutex_init(&handle->mutex, NULL);
    pthread_cond_init(&handle->cond, NULL);

    pthread_mutex_lock(&pool->mutex);
    if (!pool->shutdown && pool->count < llm_queue_size) {
        llm_work_item_t* work = &pool->queue[pool->tail];
        work->fn = (void* (*)(void*))fn_ptr;
        work->arg = (void*)arg_ptr;
        work->handle = handle;
        pool->tail = (pool->tail + 1) % llm_queue_size;
        pool->count++;
        pthread_cond_signal(&pool->cond);
        pthread_mutex_unlock(&pool->mutex);
    } else {
        pthread_mutex_unlock(&pool->mutex);
        handle->result = ((void* (*)(void*))fn_ptr)((void*)arg_ptr);
        handle->done = 1;
    }
    return (long)handle;
}

long llm_join(long handle_ptr) {
    llm_task_handle_t* handle = (llm_task_handle_t*)handle_ptr;

    if (llm_in_task()) {
        // Never help the pool from a coroutine: a helper could pick up a
        // long-running item and stall every task on this carrier.
        pthread_mutex_lock(&handle->mutex);
        if (!handle->done) {
            handle->waiter = llm_task_current();
            handle->waiter_token = llm_task_prepare_park();
            pthread_mutex_unlock(&handle->mutex);
            while (!llm_task_park(0)) {}
            pthread_mutex_lock(&handle->mutex);
        }
        void* res = handle->result;
        pthread_mutex_unlock(&handle->mutex);
        pthread_mutex_destroy(&handle->mutex);
        pthread_cond_destroy(&handle->cond);
        free(handle);
        return (long)res;
    }
    
    while (1) {
        pthread_mutex_lock(&handle->mutex);
        if (handle->done) {
            void* res = handle->result;
            pthread_mutex_unlock(&handle->mutex);
            
            pthread_mutex_destroy(&handle->mutex);
            pthread_cond_destroy(&handle->cond);
            free(handle);
            return (long)res;
        }
        pthread_mutex_unlock(&handle->mutex);
        
        // Help the pool while waiting to avoid deadlock: if every worker is
        // itself blocked in llm_join on a queued child, nobody would ever
        // run that child unless the joiner pitches in.
        llm_do_work();

        // llm_do_work() already found nothing to do above whenever the pool
        // is idle, so a real completion of *our* handle only arrives via
        // its own pthread_cond_signal; the timeout here is just a bound on
        // how long we can go without re-checking the pool, not the thing
        // that wakes us on success. 5ms (vs. the previous 1ms) cuts the
        // lock/unlock churn on pool->mutex roughly 5x under heavy nested
        // fork/join without meaningfully delaying deadlock-avoidance help.
        pthread_mutex_lock(&handle->mutex);
        if (!handle->done) {
            struct timespec timeout;
            clock_gettime(CLOCK_REALTIME, &timeout);
            timeout.tv_nsec += 5000000; // 5ms
            if (timeout.tv_nsec >= 1000000000) {
                timeout.tv_nsec -= 1000000000;
                timeout.tv_sec += 1;
            }
            pthread_cond_timedwait(&handle->cond, &handle->mutex, &timeout);
        }
        pthread_mutex_unlock(&handle->mutex);
    }
}

static long llm_env_shutdown_timeout_ms(void) {
    const char* raw = getenv("LLM_SHUTDOWN_TIMEOUT_MS");
    if (!raw || !*raw) return 5000;
    char* end = NULL;
    long val = strtol(raw, &end, 10);
    if (end == raw || *end != '\0' || val < 0) return 5000;
    if (val > 600000) return 600000;
    return val;
}

void llm_shutdown_pool(long timeout_ms) {
    llm_pool_t* p = pool;
    if (!p) return;
    if (timeout_ms < 0) timeout_ms = 0;

    pthread_mutex_lock(&p->mutex);
    p->shutdown = 1;
    pthread_cond_broadcast(&p->cond);

    if (timeout_ms > 0 && p->workers_alive > 0) {
        struct timespec deadline;
        clock_gettime(CLOCK_REALTIME, &deadline);
        deadline.tv_sec += timeout_ms / 1000;
        deadline.tv_nsec += (timeout_ms % 1000) * 1000000L;
        if (deadline.tv_nsec >= 1000000000L) {
            deadline.tv_sec += 1;
            deadline.tv_nsec -= 1000000000L;
        }
        while (p->workers_alive > 0) {
            int rc = pthread_cond_timedwait(&p->done_cond, &p->mutex, &deadline);
            if (rc == ETIMEDOUT) break;
        }
    }
    int still_alive = (p->workers_alive > 0);
    pthread_mutex_unlock(&p->mutex);

    if (!still_alive) {
        for (int i = 0; i < llm_max_threads; i++) {
            pthread_join(p->threads[i], NULL);
        }
        pthread_mutex_destroy(&p->mutex);
        pthread_cond_destroy(&p->cond);
        pthread_cond_destroy(&p->done_cond);
        free(p->queue);
        free(p->threads);
        free(p);
        pool = NULL;
    } else {
        for (int i = 0; i < llm_max_threads; i++) {
            pthread_detach(p->threads[i]);
        }
    }
}

__attribute__((weak)) void llm_runtime_shutdown(void) {
    llm_shutdown_pool(llm_env_shutdown_timeout_ms());
}
