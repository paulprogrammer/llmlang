use llm_db::DbError;
use llm_rt_sys as rt;
use llm_rt_sys::util::env_long;
use std::sync::{Arc, Mutex, OnceLock};

use crate::config::PgConfig;
use crate::wire::PgWireConn;

// --- pool -------------------------------------------------------------------

pub(crate) struct PgConn {
    pub wire: PgWireConn,
    pub pool: Arc<PgPool>,
    pub idle_since_ns: i64,
}

pub(crate) struct PoolState {
    pub idle: Vec<PgConn>,
    pub open: i32,
    pub in_use: i32,
    pub waiting: i32,
    pub created: i64,
    pub timeouts: i64,
}

pub(crate) struct PgPool {
    pub url: String,
    pub cfg: PgConfig,
    pub state: rt::TaskMutex<PoolState>,
    pub waiters: rt::TaskWaitQueue,
    pub max: i32,
    pub acquire_timeout_ms: i64,
    pub connect_timeout_ms: i64,
    pub statement_timeout_ms: i64,
    pub idle_timeout_ns: i64,
    pub max_rows: i64,
}

fn pools() -> &'static Mutex<Vec<Arc<PgPool>>> {
    static POOLS: OnceLock<Mutex<Vec<Arc<PgPool>>>> = OnceLock::new();
    POOLS.get_or_init(|| Mutex::new(Vec::new()))
}

pub(crate) fn pool_get(url: &str, cfg: PgConfig) -> Arc<PgPool> {
    let mut guard = pools().lock().unwrap_or_else(|e| e.into_inner());
    for p in guard.iter() {
        if p.url == url {
            return Arc::clone(p);
        }
    }
    let pool = Arc::new(PgPool {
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
        max: env_long("PG_POOL_SIZE", 10, 1, 10000) as i32,
        acquire_timeout_ms: env_long("PG_ACQUIRE_TIMEOUT_MS", 5000, 0, 600000),
        connect_timeout_ms: env_long("PG_CONNECT_TIMEOUT_MS", 5000, 100, 600000),
        statement_timeout_ms: env_long("PG_STATEMENT_TIMEOUT_MS", 30000, 0, 86400000),
        idle_timeout_ns: env_long("PG_IDLE_TIMEOUT_S", 300, 1, 86400) * 1_000_000_000,
        max_rows: env_long("PG_MAX_ROWS", 100000, 1, 100000000),
    });
    guard.push(Arc::clone(&pool));
    pool
}

pub(crate) fn pool_acquire(pool: &Arc<PgPool>) -> Result<PgConn, DbError> {
    let deadline = rt::monotonic_ns() + pool.acquire_timeout_ms.saturating_mul(1_000_000);
    let mut st = pool.state.lock();
    loop {
        while let Some(c) = st.idle.pop() {
            let now = rt::monotonic_ns();
            if now - c.idle_since_ns > pool.idle_timeout_ns || !c.wire.is_alive() {
                st.open -= 1;
                drop(st);
                drop(c); // closes outside the pool lock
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
            let res = PgWireConn::connect(&pool.cfg, pool);
            let mut st = pool.state.lock();
            match res {
                Ok(wire) => {
                    st.created += 1;
                    return Ok(PgConn {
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
                    "pg: pool exhausted: all {} connections busy for {} ms (PG_POOL_SIZE)",
                    pool.max, pool.acquire_timeout_ms
                ),
            ));
        }
    }
}

pub(crate) fn pool_release(mut c: PgConn) {
    let pool = Arc::clone(&c.pool);
    let healthy = !c.wire.broken && c.wire.tx_status == b'I';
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
    drop(dead); // closes outside the pool lock
}
