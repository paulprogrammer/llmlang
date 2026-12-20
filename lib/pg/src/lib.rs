//! pg: pure-Rust PostgreSQL driver (database driver v2) speaking the v3 wire
//! protocol (`postgres-protocol`) over `rt::net::TaskStream` + OpenSSL 3.
//!
//! Every socket read/write/connect and TLS handshake parks only its own
//! llmlang task on `rt::wait_fd`, and DNS resolution runs on `rt::blocking`,
//! so carrier threads never block on database I/O.
//!
//! Pools are process-wide and keyed by connection URL, because llmlang
//! handlers connect per request. `PG_POOL_SIZE` is therefore the database
//! concurrency limit for the whole process: request number size+1 waits up to
//! `PG_ACQUIRE_TIMEOUT_MS` for a connection, then fails with 503.
//!
//! Outside a transaction each statement leases a connection for exactly that
//! statement. `I pg begin` pins one connection to a transaction handle;
//! dropping the handle without commit rolls back.

use llm_db::{
    register_rust_driver, with_rust_conn, wrap_rust_conn, DbConn, DbDriver, DbError, DbParams,
};
use llm_rt_sys as rt;
use std::any::Any;
use std::sync::Arc;

#[cfg(test)]
extern crate llm_memory;

mod config;
mod pool;
mod sql;
mod wire;

use config::parse_pg_url;
use pool::{pool_acquire, pool_get, pool_release, PgConn, PgPool};
use sql::{build_soa, run_stmt, StmtResult};

// --- DbConn handles (pool + pinned transaction) -----------------------------

struct PgPoolHandle {
    pool: Result<Arc<PgPool>, DbError>,
}

impl PgPoolHandle {
    fn run(&self, sql: &str, params: &DbParams<'_>, collect_rows: bool) -> Result<StmtResult, DbError> {
        let pool = self.pool.as_ref().map_err(Clone::clone)?;
        let mut c = pool_acquire(pool)?;
        let res = run_stmt(&mut c, sql, params, collect_rows);
        if !c.wire.broken && (c.wire.tx_status == b'T' || c.wire.tx_status == b'E') {
            let empty = DbParams::empty();
            let _ = run_stmt(&mut c, "ROLLBACK", &empty, false);
            pool_release(c);
            return Err(DbError::new(
                400,
                "pg: transaction control outside a transaction handle; use I pg begin",
            ));
        }
        pool_release(c);
        res
    }
}

impl DbConn for PgPoolHandle {
    fn query(&self, sql: &str, fields_csv: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let res = self.run(sql, params, true)?;
        Ok(build_soa(&res, fields_csv))
    }

    fn exec(&self, sql: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let res = self.run(sql, params, false)?;
        Ok(res.cmd_tuples)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct TxState {
    lease: Option<PgConn>,
    open: bool,
}

struct PgTxHandle {
    pool: Arc<PgPool>,
    state: rt::TaskMutex<TxState>,
}

impl PgTxHandle {
    fn run(&self, sql: &str, params: &DbParams<'_>, collect_rows: bool) -> Result<StmtResult, DbError> {
        let mut lease = {
            let mut st = self.state.lock();
            if !st.open {
                return Err(DbError::new(
                    409,
                    "pg: transaction already committed or rolled back",
                ));
            }
            st.lease.take().ok_or_else(|| {
                DbError::new(409, "pg: transaction already committed or rolled back")
            })?
        };
        let res = run_stmt(&mut lease, sql, params, collect_rows);
        {
            let mut st = self.state.lock();
            st.lease = Some(lease);
        }
        res
    }

    fn finish(&self, is_commit: bool, verb: &str) -> Result<(), DbError> {
        let mut lease = {
            let mut st = self.state.lock();
            if !st.open {
                return Err(DbError::new(
                    409,
                    format!("pg {}: transaction already finished", verb),
                ));
            }
            st.open = false;
            st.lease
                .take()
                .ok_or_else(|| DbError::new(409, format!("pg {}: transaction already finished", verb)))?
        };
        let empty = DbParams::empty();
        let res = run_stmt(
            &mut lease,
            if is_commit { "COMMIT" } else { "ROLLBACK" },
            &empty,
            false,
        );
        pool_release(lease);
        let r = res?;
        // COMMIT of a transaction that hit an error reports ROLLBACK.
        if is_commit && r.cmd_tag == "ROLLBACK" {
            return Err(DbError::new(
                409,
                "pg commit: transaction had failed and was rolled back",
            ));
        }
        Ok(())
    }
}

impl Drop for PgTxHandle {
    fn drop(&mut self) {
        let mut st = self.state.lock();
        let open = st.open;
        st.open = false;
        let lease = st.lease.take();
        drop(st);
        if let Some(mut c) = lease {
            if open && !c.wire.broken {
                let empty = DbParams::empty();
                let _ = run_stmt(&mut c, "ROLLBACK", &empty, false);
            }
            pool_release(c);
        }
    }
}

impl DbConn for PgTxHandle {
    fn query(&self, sql: &str, fields_csv: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let res = self.run(sql, params, true)?;
        Ok(build_soa(&res, fields_csv))
    }

    fn exec(&self, sql: &str, params: &DbParams<'_>) -> Result<i64, DbError> {
        let res = self.run(sql, params, false)?;
        Ok(res.cmd_tuples)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

// --- DbDriver registration --------------------------------------------------

struct PgDriver(&'static str);

impl DbDriver for PgDriver {
    fn name(&self) -> &'static str {
        self.0
    }

    fn connect(&self, conn_str: &str) -> Result<Arc<dyn DbConn>, DbError> {
        let pool = match parse_pg_url(conn_str) {
            Ok(cfg) => Ok(pool_get(conn_str, cfg)),
            Err(e) => Err(DbError::new(400, e)),
        };
        Ok(Arc::new(PgPoolHandle { pool }))
    }
}

static PG_DRIVER: PgDriver = PgDriver("postgresql");
static PG_ALIAS_DRIVER: PgDriver = PgDriver("postgres");

#[no_mangle]
pub extern "C" fn pg_register() {
    register_rust_driver(&PG_DRIVER);
    register_rust_driver(&PG_ALIAS_DRIVER);
}

// --- llmlang interface (pg.llmi) --------------------------------------------

#[no_mangle]
pub extern "C" fn pg_enabled() -> i64 {
    1
}

#[no_mangle]
pub extern "C" fn pg_begin(db: i64) -> i64 {
    rt::guard("pg_begin", 0, || {
        if db == 0 && rt::error_code() != 0 {
            return 0;
        }
        let Some(pool_res) = with_rust_conn::<PgPoolHandle, _>(db, |h| h.pool.clone()) else {
            rt::set_error(400, "pg begin: expected a postgresql connection from db connect");
            return 0;
        };
        let pool = match pool_res {
            Ok(p) => p,
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                return 0;
            }
        };
        let mut lease = match pool_acquire(&pool) {
            Ok(c) => c,
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                return 0;
            }
        };
        let empty = DbParams::empty();
        if let Err(e) = run_stmt(&mut lease, "BEGIN", &empty, false) {
            rt::set_error(e.code, &e.msg);
            pool_release(lease);
            return 0;
        }
        rt::clear_error();
        wrap_rust_conn(Arc::new(PgTxHandle {
            pool,
            state: rt::TaskMutex::new(TxState {
                lease: Some(lease),
                open: true,
            }),
        }))
    })
}

fn finish_tx(tx: i64, is_commit: bool, verb: &str) -> i64 {
    let Some(res) = with_rust_conn::<PgTxHandle, _>(tx, |h| h.finish(is_commit, verb)) else {
        rt::set_error(400, &format!("pg {}: expected a transaction from pg begin", verb));
        return 0;
    };
    match res {
        Ok(()) => {
            rt::clear_error();
            1
        }
        Err(e) => {
            rt::set_error(e.code, &e.msg);
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn pg_commit(tx: i64) -> i64 {
    rt::guard("pg_commit", 0, || finish_tx(tx, true, "commit"))
}

#[no_mangle]
pub extern "C" fn pg_rollback(tx: i64) -> i64 {
    rt::guard("pg_rollback", 0, || finish_tx(tx, false, "rollback"))
}

#[no_mangle]
pub extern "C" fn pg_stats(db: i64) -> i64 {
    rt::guard("pg_stats", 0, || {
        let pool_res = with_rust_conn::<PgPoolHandle, _>(db, |h| h.pool.clone())
            .or_else(|| with_rust_conn::<PgTxHandle, _>(db, |h| Ok(Arc::clone(&h.pool))));
        let Some(pool_res) = pool_res else {
            rt::set_error(400, "pg stats: expected a postgresql connection");
            return 0;
        };
        let pool = match pool_res {
            Ok(p) => p,
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                return 0;
            }
        };
        let st = pool.state.lock();
        let json = format!(
            "{{\"max\":{},\"open\":{},\"idle\":{},\"in_use\":{},\"waiting\":{},\"created\":{},\"timeouts\":{}}}",
            pool.max, st.open, st.idle.len(), st.in_use, st.waiting, st.created, st.timeouts
        );
        drop(st);
        rt::new_string(&json)
    })
}
