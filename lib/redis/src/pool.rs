use llm_db::DbError;
use llm_rt_sys as rt;
use llm_rt_sys::util::env_long;
use std::sync::{Arc, Mutex, OnceLock};

use crate::config::RedisConfig;
use crate::wire::{RedisWireConn, RespValue};

pub(crate) struct RedisConn {
    pub wire: RedisWireConn,
    pub pool: Arc<RedisPool>,
    pub idle_since_ns: i64,
}

pub(crate) struct PoolState {
    pub idle: Vec<RedisConn>,
    pub open: i32,
    pub in_use: i32,
    pub waiting: i32,
    pub created: i64,
    pub timeouts: i64,
}

pub(crate) struct RedisPool {
    pub url: String,
    pub cfg: RedisConfig,
    pub state: rt::TaskMutex<PoolState>,
    pub waiters: rt::TaskWaitQueue,
    pub max: i32,
    pub acquire_timeout_ms: i64,
    pub connect_timeout_ms: i64,
    pub command_timeout_ms: i64,
    pub idle_timeout_ns: i64,
    pub max_bulk_bytes: usize,
}

fn pools() -> &'static Mutex<Vec<Arc<RedisPool>>> {
    static POOLS: OnceLock<Mutex<Vec<Arc<RedisPool>>>> = OnceLock::new();
    POOLS.get_or_init(|| Mutex::new(Vec::new()))
}

pub(crate) fn pool_get(url: &str, cfg: RedisConfig) -> Arc<RedisPool> {
    let mut guard = pools().lock().unwrap_or_else(|e| e.into_inner());
    for p in guard.iter() {
        if p.url == url {
            return Arc::clone(p);
        }
    }
    let pool = Arc::new(RedisPool {
        url: url.to_string(),
        cfg,
        state: rt::TaskMutex::new(PoolState {
            idle: Vec::new(),
            open: 0,
            in_use: 0,
            waiting: 0,
            created: 0,
            timeouts: 0,
        }),
        waiters: rt::TaskWaitQueue::new(),
        max: env_long("REDIS_POOL_SIZE", 10, 1, 10000) as i32,
        acquire_timeout_ms: env_long("REDIS_ACQUIRE_TIMEOUT_MS", 5000, 0, 600000),
        connect_timeout_ms: env_long("REDIS_CONNECT_TIMEOUT_MS", 5000, 100, 600000),
        command_timeout_ms: env_long("REDIS_COMMAND_TIMEOUT_MS", 15000, 100, 600000),
        idle_timeout_ns: env_long("REDIS_IDLE_TIMEOUT_S", 300, 1, 86400) * 1_000_000_000,
        max_bulk_bytes: env_long("REDIS_MAX_BULK_BYTES", 64 * 1024 * 1024, 1024, 512 * 1024 * 1024)
            as usize,
    });
    guard.push(Arc::clone(&pool));
    pool
}

pub(crate) fn pool_acquire(pool: &Arc<RedisPool>) -> Result<RedisConn, DbError> {
    let deadline = rt::monotonic_ns() + pool.acquire_timeout_ms.saturating_mul(1_000_000);
    let mut st = pool.state.lock();
    loop {
        while let Some(c) = st.idle.pop() {
            let now = rt::monotonic_ns();
            if now - c.idle_since_ns > pool.idle_timeout_ns || !c.wire.is_alive() {
                st.open -= 1;
                drop(st);
                drop(c);
                st = pool.state.lock();
                continue;
            }
            st.in_use += 1;
            return Ok(c);
        }
        if st.open < pool.max {
            st.open += 1;
            st.in_use += 1;
            drop(st);
            let res = RedisWireConn::connect(&pool.cfg, pool);
            let mut st = pool.state.lock();
            match res {
                Ok(wire) => {
                    st.created += 1;
                    return Ok(RedisConn {
                        wire,
                        pool: Arc::clone(pool),
                        idle_since_ns: 0,
                    });
                }
                Err(e) => {
                    st.open -= 1;
                    st.in_use -= 1;
                    pool.waiters.signal(&st);
                    return Err(e);
                }
            }
        }
        st.waiting += 1;
        let ok;
        (st, ok) = pool.waiters.wait(&pool.state, st, deadline);
        st.waiting -= 1;
        if !ok && rt::monotonic_ns() >= deadline {
            st.timeouts += 1;
            drop(st);
            return Err(DbError::new(
                503,
                format!(
                    "redis: pool exhausted: all {} connections busy for {} ms (REDIS_POOL_SIZE)",
                    pool.max, pool.acquire_timeout_ms
                ),
            ));
        }
    }
}

pub(crate) fn pool_release(mut c: RedisConn) {
    let pool = Arc::clone(&c.pool);
    let healthy = !c.wire.broken;
    let mut st = pool.state.lock();
    st.in_use -= 1;
    let dead = if healthy {
        c.idle_since_ns = rt::monotonic_ns();
        st.idle.push(c);
        None
    } else {
        st.open -= 1;
        Some(c)
    };
    pool.waiters.signal(&st);
    drop(st);
    drop(dead);
}

pub(crate) fn run_pool_command(
    pool_res: &Result<Arc<RedisPool>, DbError>,
    args: &[&[u8]],
) -> Result<RespValue, DbError> {
    let pool = pool_res.as_ref().map_err(Clone::clone)?;
    let mut c = pool_acquire(pool)?;
    let deadline = rt::monotonic_ns() + pool.command_timeout_ms.saturating_mul(1_000_000);
    let res = c.wire.command(args, deadline, pool.max_bulk_bytes);
    pool_release(c);
    res
}
