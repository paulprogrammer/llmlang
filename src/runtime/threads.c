#include "common.h"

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
    pthread_t* threads;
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

    void* result = work.fn(work.arg);
    llm_complete(work.handle, result);
}

void* llm_worker(void* arg) {
    while (1) {
        pthread_mutex_lock(&pool->mutex);
        while (pool->count == 0 && !pool->shutdown) {
            pthread_cond_wait(&pool->cond, &pool->mutex);
        }
        if (pool->shutdown) {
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
    if (pool->count < llm_queue_size) {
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
        
        // Help the pool while waiting to avoid deadlock
        llm_do_work();
        
        // If we still aren't done, wait a tiny bit or just loop
        pthread_mutex_lock(&handle->mutex);
        if (!handle->done) {
            // For now, a short cond_wait is safest
            struct timespec timeout;
            clock_gettime(CLOCK_REALTIME, &timeout);
            timeout.tv_nsec += 1000000; // 1ms
            if (timeout.tv_nsec >= 1000000000) {
                timeout.tv_nsec -= 1000000000;
                timeout.tv_sec += 1;
            }
            pthread_cond_timedwait(&handle->cond, &handle->mutex, &timeout);
        }
        pthread_mutex_unlock(&handle->mutex);
    }
}
