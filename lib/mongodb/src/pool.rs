use llm_db::DbError;
use llm_rt_sys as rt;
use llm_rt_sys::util::env_long;
use std::sync::{Arc, Mutex, OnceLock};

use crate::bson::BsonDoc;
use crate::config::MongoConfig;
use crate::wire::{check_cmd_ok, MongoWireConn};

pub(crate) struct MongoConn {
    pub wire: MongoWireConn,
    pub pool: Arc<MongoPool>,
    pub idle_since_ns: i64,
}

pub(crate) struct PoolState {
    pub idle: Vec<MongoConn>,
    pub open: i32,
    pub in_use: i32,
    pub waiting: i32,
    pub created: i64,
    pub timeouts: i64,
}

pub(crate) struct MongoPool {
    pub url: String,
    pub cfg: MongoConfig,
    pub state: rt::TaskMutex<PoolState>,
    pub waiters: rt::TaskWaitQueue,
    pub max: i32,
    pub acquire_timeout_ms: i64,
    pub connect_timeout_ms: i64,
    pub command_timeout_ms: i64,
    pub idle_timeout_ns: i64,
    pub max_rows: usize,
}

fn pools() -> &'static Mutex<Vec<Arc<MongoPool>>> {
    static POOLS: OnceLock<Mutex<Vec<Arc<MongoPool>>>> = OnceLock::new();
    POOLS.get_or_init(|| Mutex::new(Vec::new()))
}

pub(crate) fn pool_get(url: &str, cfg: MongoConfig) -> Arc<MongoPool> {
    let mut guard = pools().lock().unwrap_or_else(|e| e.into_inner());
    for p in guard.iter() {
        if p.url == url {
            return Arc::clone(p);
        }
    }
    let pool = Arc::new(MongoPool {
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
        max: env_long("MONGODB_POOL_SIZE", 10, 1, 10000) as i32,
        acquire_timeout_ms: env_long("MONGODB_ACQUIRE_TIMEOUT_MS", 5000, 0, 600000),
        connect_timeout_ms: env_long("MONGODB_CONNECT_TIMEOUT_MS", 5000, 100, 600000),
        command_timeout_ms: env_long("MONGODB_COMMAND_TIMEOUT_MS", 30000, 100, 600000),
        idle_timeout_ns: env_long("MONGODB_IDLE_TIMEOUT_S", 300, 1, 86400) * 1_000_000_000,
        max_rows: env_long("MONGODB_MAX_ROWS", 100000, 1, 100_000_000) as usize,
    });
    guard.push(Arc::clone(&pool));
    pool
}

pub(crate) fn pool_acquire(pool: &Arc<MongoPool>) -> Result<MongoConn, DbError> {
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
            let res = MongoWireConn::connect(&pool.cfg, pool);
            let mut st = pool.state.lock();
            match res {
                Ok(wire) => {
                    st.created += 1;
                    return Ok(MongoConn {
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
                    "mongodb: pool exhausted: all {} connections busy for {} ms (MONGODB_POOL_SIZE)",
                    pool.max, pool.acquire_timeout_ms
                ),
            ));
        }
    }
}

pub(crate) fn pool_release(mut c: MongoConn) {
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

pub(crate) fn with_leased_conn<R>(
    pool_res: &Result<Arc<MongoPool>, DbError>,
    f: impl FnOnce(&mut MongoWireConn, &Arc<MongoPool>, i64) -> Result<R, DbError>,
) -> Result<R, DbError> {
    let pool = pool_res.as_ref().map_err(Clone::clone)?;
    let mut c = pool_acquire(pool)?;
    let deadline = rt::monotonic_ns() + pool.command_timeout_ms.saturating_mul(1_000_000);
    let res = f(&mut c.wire, pool, deadline);
    pool_release(c);
    res
}

pub(crate) fn run_checked_command(
    pool_res: &Result<Arc<MongoPool>, DbError>,
    doc: &BsonDoc,
) -> Result<BsonDoc, DbError> {
    with_leased_conn(pool_res, |wire, _pool, deadline| {
        let reply = wire.run_command(doc, deadline)?;
        check_cmd_ok(&reply)?;
        Ok(reply)
    })
}
