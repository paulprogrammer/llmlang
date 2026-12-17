//! pg: PostgreSQL driver (database driver v2) over libpq's asynchronous API.
//!
//! Every libpq socket wait goes through `llm_wait_fd`, so a slow query parks
//! only its own task. The one blocking step libpq would otherwise take (DNS in
//! `PQconnectStart`) runs on the blocking pool: we resolve the host ourselves
//! and pass the address as `hostaddr`, which keeps TLS certificate checks
//! against the original host name.
//!
//! Pools are process-wide and keyed by connection URL, because llmlang
//! handlers connect per request. `PG_POOL_SIZE` is therefore the database
//! concurrency limit for the whole process: request number size+1 waits up to
//! `PG_ACQUIRE_TIMEOUT_MS` for a connection, then fails with 503.
//!
//! Outside a transaction each statement leases a connection for exactly that
//! statement. `I pg begin` pins one connection to a transaction handle;
//! dropping the handle without commit rolls back.

use llm_rt_sys as rt;
use llm_rt_sys::raw::{self, DatabaseDriver, DbRows, LlmDbView, LlmWaitQueue, SyncDatabaseDriver};

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;
use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr, CString};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Mutex, OnceLock};

type Oid = c_uint;

const BOOLOID: Oid = 16;
const BYTEAOID: Oid = 17;
const INT8OID: Oid = 20;
const INT2OID: Oid = 21;
const INT4OID: Oid = 23;
const TEXTOID: Oid = 25;
const OIDOID: Oid = 26;

const CONNECTION_OK: c_int = 0;
const CONNECTION_BAD: c_int = 1;

const PGRES_POLLING_FAILED: c_int = 0;
const PGRES_POLLING_READING: c_int = 1;
const PGRES_POLLING_WRITING: c_int = 2;
const PGRES_POLLING_OK: c_int = 3;

const PQTRANS_IDLE: c_int = 0;
const PQTRANS_INTRANS: c_int = 2;
const PQTRANS_INERROR: c_int = 3;

const PGRES_COPY_OUT: c_int = 3;
const PGRES_COPY_IN: c_int = 4;
const PGRES_BAD_RESPONSE: c_int = 5;
const PGRES_NONFATAL_ERROR: c_int = 6;
const PGRES_FATAL_ERROR: c_int = 7;
const PGRES_COPY_BOTH: c_int = 8;

const PG_DIAG_SQLSTATE: c_int = b'C' as c_int;

const PG_USED_CAP: usize = 256;

#[allow(non_snake_case)]
mod ffi {
    use std::ffi::{c_char, c_int, c_uint, c_void};

    pub type Oid = c_uint;

    #[repr(C)]
    pub struct PGconn {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct PGresult {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct PQconninfoOption {
        pub keyword: *mut c_char,
        pub envvar: *mut c_char,
        pub compiled: *mut c_char,
        pub val: *mut c_char,
        pub label: *mut c_char,
        pub dispchar: *mut c_char,
        pub dispsize: c_int,
    }

    #[cfg(not(test))]
    extern "C" {
        pub fn PQconninfoParse(
            conninfo: *const c_char,
            errmsg: *mut *mut c_char,
        ) -> *mut PQconninfoOption;
        pub fn PQconninfoFree(conn_options: *mut PQconninfoOption);
        pub fn PQfreemem(ptr: *mut c_void);
        pub fn PQconnectStartParams(
            keywords: *const *const c_char,
            values: *const *const c_char,
            expand_dbname: c_int,
        ) -> *mut PGconn;
        pub fn PQconnectPoll(conn: *mut PGconn) -> c_int;
        pub fn PQstatus(conn: *const PGconn) -> c_int;
        pub fn PQtransactionStatus(conn: *const PGconn) -> c_int;
        pub fn PQsocket(conn: *const PGconn) -> c_int;
        pub fn PQsetnonblocking(conn: *mut PGconn, arg: c_int) -> c_int;
        pub fn PQerrorMessage(conn: *const PGconn) -> *const c_char;
        pub fn PQfinish(conn: *mut PGconn);
        pub fn PQsendQueryParams(
            conn: *mut PGconn,
            command: *const c_char,
            n_params: c_int,
            param_types: *const Oid,
            param_values: *const *const c_char,
            param_lengths: *const c_int,
            param_formats: *const c_int,
            result_format: c_int,
        ) -> c_int;
        pub fn PQflush(conn: *mut PGconn) -> c_int;
        pub fn PQconsumeInput(conn: *mut PGconn) -> c_int;
        pub fn PQisBusy(conn: *mut PGconn) -> c_int;
        pub fn PQgetResult(conn: *mut PGconn) -> *mut PGresult;
        pub fn PQresultStatus(res: *const PGresult) -> c_int;
        pub fn PQresultErrorField(res: *const PGresult, fieldcode: c_int) -> *const c_char;
        pub fn PQresultErrorMessage(res: *const PGresult) -> *const c_char;
        pub fn PQclear(res: *mut PGresult);
        pub fn PQntuples(res: *const PGresult) -> c_int;
        pub fn PQnfields(res: *const PGresult) -> c_int;
        pub fn PQftype(res: *const PGresult, column_number: c_int) -> Oid;
        pub fn PQgetisnull(res: *const PGresult, row_number: c_int, column_number: c_int) -> c_int;
        pub fn PQgetvalue(
            res: *const PGresult,
            row_number: c_int,
            column_number: c_int,
        ) -> *const c_char;
        pub fn PQunescapeBytea(from: *const u8, to_length: *mut usize) -> *mut u8;
        pub fn PQcmdTuples(res: *mut PGresult) -> *const c_char;
        pub fn PQcmdStatus(res: *mut PGresult) -> *const c_char;
    }

    #[cfg(test)]
    pub unsafe fn PQconninfoParse(_: *const c_char, _: *mut *mut c_char) -> *mut PQconninfoOption { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQconninfoFree(_: *mut PQconninfoOption) { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQfreemem(_: *mut c_void) { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQconnectStartParams(_: *const *const c_char, _: *const *const c_char, _: c_int) -> *mut PGconn { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQconnectPoll(_: *mut PGconn) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQstatus(_: *const PGconn) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQtransactionStatus(_: *const PGconn) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQsocket(_: *const PGconn) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQsetnonblocking(_: *mut PGconn, _: c_int) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQerrorMessage(_: *const PGconn) -> *const c_char { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQfinish(_: *mut PGconn) { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQsendQueryParams(_: *mut PGconn, _: *const c_char, _: c_int, _: *const Oid, _: *const *const c_char, _: *const c_int, _: *const c_int, _: c_int) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQflush(_: *mut PGconn) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQconsumeInput(_: *mut PGconn) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQisBusy(_: *mut PGconn) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQgetResult(_: *mut PGconn) -> *mut PGresult { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQresultStatus(_: *const PGresult) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQresultErrorField(_: *const PGresult, _: c_int) -> *const c_char { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQresultErrorMessage(_: *const PGresult) -> *const c_char { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQclear(_: *mut PGresult) { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQntuples(_: *const PGresult) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQnfields(_: *const PGresult) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQftype(_: *const PGresult, _: c_int) -> Oid { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQgetisnull(_: *const PGresult, _: c_int, _: c_int) -> c_int { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQgetvalue(_: *const PGresult, _: c_int, _: c_int) -> *const c_char { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQunescapeBytea(_: *const u8, _: *mut usize) -> *mut u8 { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQcmdTuples(_: *mut PGresult) -> *const c_char { panic!("libpq stub") }
    #[cfg(test)]
    pub unsafe fn PQcmdStatus(_: *mut PGresult) -> *const c_char { panic!("libpq stub") }
}

struct PgConn {
    pg: *mut ffi::PGconn,
    pool: *mut PgPool,
    idle_since_ns: i64,
    broken: bool,
    next: *mut PgConn,
}

struct PgPool {
    url: CString,
    m: libc::pthread_mutex_t,
    waiters: LlmWaitQueue,
    idle: *mut PgConn,
    open: c_int,
    in_use: c_int,
    waiting: c_int,
    max: c_int,
    acquire_timeout_ms: i64,
    connect_timeout_ms: i64,
    statement_timeout_ms: i64,
    idle_timeout_ns: i64,
    max_rows: i64,
    created: i64,
    timeouts: i64,
}

#[derive(Copy, Clone)]
struct PoolPtr(*mut PgPool);
unsafe impl Send for PoolPtr {}
unsafe impl Sync for PoolPtr {}

fn pools() -> &'static Mutex<Vec<PoolPtr>> {
    static POOLS: OnceLock<Mutex<Vec<PoolPtr>>> = OnceLock::new();
    POOLS.get_or_init(|| Mutex::new(Vec::new()))
}

struct PgHandle {
    pool: *mut PgPool,
    lease: *mut PgConn,
    tx_open: bool,
    err_code: c_int,
    err: Option<CString>,
}

impl PgHandle {
    fn set_err(&mut self, code: c_int, msg: &str) {
        let trimmed = msg.trim_end_matches(|c| c == '\n' || c == ' ');
        let clean = trimmed.replace('\0', " ");
        self.err = Some(CString::new(clean).unwrap());
        self.err_code = code;
    }

    fn err_str(&self) -> &str {
        self.err
            .as_ref()
            .and_then(|s| s.to_str().ok())
            .unwrap_or("")
    }
}

fn env_long(name: &str, dflt: i64, lo: i64, hi: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n >= lo && n <= hi)
        .unwrap_or(dflt)
}

fn cstr_lossy(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

// --- SQLSTATE to HTTP-style code --------------------------------------------

fn map_sqlstate(st: &str) -> c_int {
    if st.len() != 5 {
        return 500;
    }
    if st.starts_with("23") {
        return 409; // integrity constraint
    }
    if st == "40001" || st == "40P01" {
        return 503; // serialization, deadlock: retry
    }
    if st == "57014" {
        return 504; // statement timeout / canceled
    }
    if st == "55P03" {
        return 503; // lock not available
    }
    if st.starts_with("08") || st.starts_with("53") || st.starts_with("57P") {
        return 503;
    }
    if st.starts_with("28") {
        return 503; // auth failure: config, not caller
    }
    if st.starts_with("42") || st.starts_with("22") || st.starts_with("2F") {
        return 400;
    }
    if st == "25P02" {
        return 409; // in failed transaction
    }
    500
}

// --- connecting -------------------------------------------------------------

fn resolve_host_sync(host: &str) -> Result<(CString, CString), String> {
    let c_host = CString::new(host).map_err(|_| "invalid host".to_string())?;
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    let rc = unsafe { libc::getaddrinfo(c_host.as_ptr(), std::ptr::null(), &hints, &mut res) };
    if rc != 0 {
        let msg = cstr_lossy(unsafe { libc::gai_strerror(rc) });
        return Err(msg);
    }
    let mut addrs: Vec<String> = Vec::new();
    let mut ai = res;
    while !ai.is_null() && addrs.len() < 4 {
        let info = unsafe { &*ai };
        let one = if info.ai_family == libc::AF_INET {
            let sa = info.ai_addr as *const libc::sockaddr_in;
            Some(Ipv4Addr::from(u32::from_be(unsafe { (*sa).sin_addr.s_addr })).to_string())
        } else if info.ai_family == libc::AF_INET6 {
            let sa = info.ai_addr as *const libc::sockaddr_in6;
            Some(Ipv6Addr::from(unsafe { (*sa).sin6_addr.s6_addr }).to_string())
        } else {
            None
        };
        if let Some(one) = one {
            if !addrs.contains(&one) {
                addrs.push(one);
            }
        }
        ai = info.ai_next;
    }
    unsafe { libc::freeaddrinfo(res) };
    let hosts_joined = vec![host; addrs.len()].join(",");
    let addrs_joined = addrs.join(",");
    Ok((
        CString::new(hosts_joined).unwrap(),
        CString::new(addrs_joined).unwrap(),
    ))
}

fn pg_open(pool: &PgPool, h: &mut PgHandle) -> *mut ffi::PGconn {
    let mut perr: *mut c_char = std::ptr::null_mut();
    let opts = unsafe { ffi::PQconninfoParse(pool.url.as_ptr(), &mut perr) };
    if opts.is_null() {
        let msg = if perr.is_null() {
            "parse error".to_string()
        } else {
            cstr_lossy(perr)
        };
        h.set_err(400, &format!("pg: invalid connection URL: {}", msg));
        if !perr.is_null() {
            unsafe { ffi::PQfreemem(perr as *mut c_void) };
        }
        return std::ptr::null_mut();
    }

    let mut kw: Vec<*const c_char> = Vec::with_capacity(64);
    let mut val: Vec<*const c_char> = Vec::with_capacity(64);
    let mut host: Option<String> = None;
    let mut host_idx: Option<usize> = None;
    let mut has_hostaddr = false;
    let mut has_options = false;
    let mut has_appname = false;
    let mut has_gss = false;

    let mut i = 0usize;
    loop {
        let o = unsafe { &*opts.add(i) };
        if o.keyword.is_null() || kw.len() >= 58 {
            break;
        }
        i += 1;
        if o.val.is_null() {
            continue;
        }
        let k = unsafe { CStr::from_ptr(o.keyword) }.to_bytes();
        if k == b"host" {
            host = Some(cstr_lossy(o.val));
            host_idx = Some(kw.len());
        } else if k == b"hostaddr" {
            has_hostaddr = true;
        } else if k == b"options" {
            has_options = true;
        } else if k == b"application_name" {
            has_appname = true;
        } else if k == b"gssencmode" {
            has_gss = true;
        }
        kw.push(o.keyword);
        val.push(o.val);
    }

    let mut owned_hosts: Option<CString> = None;
    let mut owned_addrs: Option<CString> = None;
    if let Some(ref host_s) = host {
        if !has_hostaddr
            && !host_s.starts_with('/')
            && !host_s.contains(',')
            && host_s.parse::<IpAddr>().is_err()
            && host_s.len() < 256
        {
            let host_owned = host_s.clone();
            match rt::blocking(move || resolve_host_sync(&host_owned)) {
                Ok((hosts_c, addrs_c)) => {
                    if let Some(idx) = host_idx {
                        val[idx] = hosts_c.as_ptr();
                    }
                    kw.push(c"hostaddr".as_ptr());
                    val.push(addrs_c.as_ptr());
                    owned_hosts = Some(hosts_c);
                    owned_addrs = Some(addrs_c);
                }
                Err(msg) => {
                    h.set_err(503, &format!("pg: cannot resolve host '{}': {}", host_s, msg));
                    unsafe { ffi::PQconninfoFree(opts) };
                    return std::ptr::null_mut();
                }
            }
        }
    }

    let opt_cstr = if !has_options && pool.statement_timeout_ms > 0 {
        let s = CString::new(format!("-c statement_timeout={}", pool.statement_timeout_ms)).unwrap();
        kw.push(c"options".as_ptr());
        val.push(s.as_ptr());
        Some(s)
    } else {
        None
    };
    if !has_appname {
        kw.push(c"application_name".as_ptr());
        val.push(c"llmlang".as_ptr());
    }
    // GSSAPI negotiation can block in Kerberos library calls; opt in only.
    if !has_gss {
        kw.push(c"gssencmode".as_ptr());
        val.push(c"disable".as_ptr());
    }
    kw.push(std::ptr::null());
    val.push(std::ptr::null());

    let c = unsafe { ffi::PQconnectStartParams(kw.as_ptr(), val.as_ptr(), 0) };
    drop(opt_cstr);
    drop(owned_hosts);
    drop(owned_addrs);
    unsafe { ffi::PQconninfoFree(opts) };

    if c.is_null() {
        h.set_err(503, "pg: out of memory");
        return std::ptr::null_mut();
    }

    let deadline =
        unsafe { raw::llm_monotonic_ns() as i64 } + pool.connect_timeout_ms.saturating_mul(1_000_000);
    let mut st = PGRES_POLLING_WRITING;
    while unsafe { ffi::PQstatus(c) } != CONNECTION_BAD {
        if st == PGRES_POLLING_OK {
            break;
        }
        let ev = if st == PGRES_POLLING_READING {
            rt::LLM_WAIT_READ
        } else {
            rt::LLM_WAIT_WRITE
        };
        let w = unsafe { raw::llm_wait_fd(ffi::PQsocket(c), ev, deadline as c_long) };
        if w == 0 {
            h.set_err(
                503,
                &format!("pg: connect timed out after {} ms", pool.connect_timeout_ms),
            );
            unsafe { ffi::PQfinish(c) };
            return std::ptr::null_mut();
        }
        st = unsafe { ffi::PQconnectPoll(c) };
        if st == PGRES_POLLING_FAILED {
            break;
        }
    }
    if unsafe { ffi::PQstatus(c) } != CONNECTION_OK {
        let msg = cstr_lossy(unsafe { ffi::PQerrorMessage(c) });
        h.set_err(503, &format!("pg: connection failed: {}", msg));
        unsafe { ffi::PQfinish(c) };
        return std::ptr::null_mut();
    }
    unsafe { ffi::PQsetnonblocking(c, 1) };
    c
}

// --- pool -------------------------------------------------------------------

fn conn_alive(pg: *mut ffi::PGconn) -> bool {
    if unsafe { ffi::PQstatus(pg) } != CONNECTION_OK {
        return false;
    }
    let mut p = libc::pollfd {
        fd: unsafe { ffi::PQsocket(pg) },
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut p, 1, 0) == 0 }
}

fn pool_get(url: &CStr) -> *mut PgPool {
    let mut guard = pools().lock().unwrap_or_else(|e| e.into_inner());
    for p in guard.iter() {
        let pool = unsafe { &*p.0 };
        if pool.url.as_c_str() == url {
            return p.0;
        }
    }
    let mut m: libc::pthread_mutex_t = unsafe { std::mem::zeroed() };
    unsafe { libc::pthread_mutex_init(&mut m, std::ptr::null()) };
    let pool = Box::into_raw(Box::new(PgPool {
        url: url.to_owned(),
        m,
        waiters: LlmWaitQueue {
            head: std::ptr::null_mut(),
            tail: std::ptr::null_mut(),
        },
        idle: std::ptr::null_mut(),
        open: 0,
        in_use: 0,
        waiting: 0,
        max: env_long("PG_POOL_SIZE", 10, 1, 10000) as c_int,
        acquire_timeout_ms: env_long("PG_ACQUIRE_TIMEOUT_MS", 5000, 0, 600000),
        connect_timeout_ms: env_long("PG_CONNECT_TIMEOUT_MS", 5000, 100, 600000),
        statement_timeout_ms: env_long("PG_STATEMENT_TIMEOUT_MS", 30000, 0, 86400000),
        idle_timeout_ns: env_long("PG_IDLE_TIMEOUT_S", 300, 1, 86400) * 1_000_000_000,
        max_rows: env_long("PG_MAX_ROWS", 100000, 1, 100000000),
        created: 0,
        timeouts: 0,
    }));
    guard.push(PoolPtr(pool));
    pool
}

fn pool_acquire(p: *mut PgPool, h: &mut PgHandle) -> *mut PgConn {
    let pool = unsafe { &mut *p };
    let deadline =
        unsafe { raw::llm_monotonic_ns() as i64 } + pool.acquire_timeout_ms.saturating_mul(1_000_000);
    unsafe { libc::pthread_mutex_lock(&mut pool.m) };
    loop {
        while !pool.idle.is_null() {
            let c_ptr = pool.idle;
            let c = unsafe { &mut *c_ptr };
            pool.idle = c.next;
            c.next = std::ptr::null_mut();
            let now = unsafe { raw::llm_monotonic_ns() as i64 };
            if now - c.idle_since_ns > pool.idle_timeout_ns || !conn_alive(c.pg) {
                pool.open -= 1;
                unsafe { libc::pthread_mutex_unlock(&mut pool.m) };
                unsafe {
                    ffi::PQfinish(c.pg);
                    drop(Box::from_raw(c_ptr));
                    libc::pthread_mutex_lock(&mut pool.m);
                }
                continue;
            }
            pool.in_use += 1;
            unsafe { libc::pthread_mutex_unlock(&mut pool.m) };
            return c_ptr;
        }
        if pool.open < pool.max {
            pool.open += 1;
            pool.in_use += 1;
            unsafe { libc::pthread_mutex_unlock(&mut pool.m) };
            let pg = pg_open(pool, h);
            unsafe { libc::pthread_mutex_lock(&mut pool.m) };
            if pg.is_null() {
                pool.open -= 1;
                pool.in_use -= 1;
                unsafe {
                    raw::llm_waitq_signal(&mut pool.waiters);
                    libc::pthread_mutex_unlock(&mut pool.m);
                }
                return std::ptr::null_mut();
            }
            pool.created += 1;
            unsafe { libc::pthread_mutex_unlock(&mut pool.m) };
            return Box::into_raw(Box::new(PgConn {
                pg,
                pool: p,
                idle_since_ns: 0,
                broken: false,
                next: std::ptr::null_mut(),
            }));
        }
        pool.waiting += 1;
        let ok = unsafe { raw::llm_waitq_wait(&mut pool.waiters, &mut pool.m, deadline as c_long) };
        pool.waiting -= 1;
        if ok == 0 && unsafe { raw::llm_monotonic_ns() as i64 } >= deadline {
            pool.timeouts += 1;
            let max = pool.max;
            let timeout_ms = pool.acquire_timeout_ms;
            unsafe { libc::pthread_mutex_unlock(&mut pool.m) };
            h.set_err(
                503,
                &format!(
                    "pg: pool exhausted: all {} connections busy for {} ms (PG_POOL_SIZE)",
                    max, timeout_ms
                ),
            );
            return std::ptr::null_mut();
        }
    }
}

fn pool_release(c_ptr: *mut PgConn) {
    let c = unsafe { &mut *c_ptr };
    let pool = unsafe { &mut *c.pool };
    let healthy = !c.broken
        && unsafe { ffi::PQstatus(c.pg) } == CONNECTION_OK
        && unsafe { ffi::PQtransactionStatus(c.pg) } == PQTRANS_IDLE;
    unsafe { libc::pthread_mutex_lock(&mut pool.m) };
    pool.in_use -= 1;
    if healthy {
        c.idle_since_ns = unsafe { raw::llm_monotonic_ns() as i64 };
        c.next = pool.idle;
        pool.idle = c_ptr;
    } else {
        pool.open -= 1;
    }
    unsafe {
        raw::llm_waitq_signal(&mut pool.waiters);
        libc::pthread_mutex_unlock(&mut pool.m);
    }
    if !healthy {
        unsafe {
            ffi::PQfinish(c.pg);
            drop(Box::from_raw(c_ptr));
        }
    }
}

// --- placeholders and parameters ---------------------------------------------

/// Rewrites SQLite-style `?` placeholders to `$n` (outside literals, quoted
/// identifiers, comments and dollar quotes) so the same SQL runs on both
/// drivers. Numbered `?N` becomes `$N`. SQL that already uses `$n` is left
/// alone (escape hatch for jsonb's `?` operators).
fn scan_sql(sql: &str) -> (String, usize, [bool; PG_USED_CAP]) {
    let bytes = sql.as_bytes();
    let n = bytes.len();
    let mut used = [false; PG_USED_CAP];
    let mut has_dollar_param = false;
    let mut maxn = 0usize;
    let mut q = 0usize;
    let mut q_numbered = 0usize;

    let mut out = String::new();
    for pass in 0..2 {
        if pass == 1 {
            out = String::with_capacity(n + 16);
        }
        let mut i = 0usize;
        while i < n {
            let ch = bytes[i];
            let start = i;
            if ch == b'\'' || ch == b'"' {
                i += 1;
                while i < n && !(bytes[i] == ch && (i + 1 >= n || bytes[i + 1] != ch)) {
                    i += if bytes[i] == ch { 2 } else { 1 };
                }
                i += 1;
            } else if ch == b'-' && i + 1 < n && bytes[i + 1] == b'-' {
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if ch == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            } else if ch == b'$' && i + 1 < n && bytes[i + 1].is_ascii_digit() {
                let mut k = 0usize;
                i += 1;
                while i < n && bytes[i].is_ascii_digit() {
                    k = k * 10 + (bytes[i] - b'0') as usize;
                    i += 1;
                }
                has_dollar_param = true;
                if k > maxn {
                    maxn = k;
                }
                if k >= 1 && k <= PG_USED_CAP {
                    used[k - 1] = true;
                }
            } else if ch == b'$' {
                let mut t = i + 1;
                while t < n && (bytes[t] == b'_' || bytes[t].is_ascii_alphanumeric()) {
                    t += 1;
                }
                if t < n && bytes[t] == b'$' {
                    let tag = &bytes[start..=t];
                    i = t + 1;
                    while i < n && !bytes[i..].starts_with(tag) {
                        i += 1;
                    }
                    i += tag.len();
                } else {
                    i += 1;
                }
            } else if ch == b'?' && i + 1 < n && bytes[i + 1].is_ascii_digit() {
                let mut k = 0usize;
                i += 1;
                while i < n && bytes[i].is_ascii_digit() {
                    k = k * 10 + (bytes[i] - b'0') as usize;
                    i += 1;
                }
                if pass == 0 {
                    if k > q_numbered {
                        q_numbered = k;
                    }
                    if k >= 1 && k <= PG_USED_CAP {
                        used[k - 1] = true;
                    }
                } else if !has_dollar_param {
                    out.push('$');
                    out.push_str(&k.to_string());
                    continue;
                }
            } else if ch == b'?' && pass == 1 && !has_dollar_param {
                q += 1;
                out.push('$');
                out.push_str(&q.to_string());
                i += 1;
                continue;
            } else if ch == b'?' && pass == 0 {
                q += 1;
                i += 1;
            } else {
                i += 1;
            }
            if i > n {
                i = n;
            }
            if pass == 1 {
                out.push_str(&sql[start..i]);
            }
        }
        if pass == 0 && has_dollar_param {
            return (sql.to_string(), maxn, used);
        }
        if pass == 0 {
            q = 0;
        }
    }
    (out, q_numbered.max(q), used)
}

struct PgParams {
    values: Vec<*const c_char>,
    lengths: Vec<c_int>,
    formats: Vec<c_int>,
    types: Vec<Oid>,
    _owned: Vec<CString>,
}

fn build_params(params_soa: c_long, n: usize, used: &[bool; PG_USED_CAP]) -> PgParams {
    let mut values = vec![std::ptr::null(); n];
    let mut lengths = vec![0 as c_int; n];
    let mut formats = vec![0 as c_int; n];
    let mut types = vec![0 as Oid; n];
    let mut owned: Vec<CString> = Vec::new();

    for i in 0..n {
        let v = unsafe { raw::db_param(params_soa, i as c_int) };
        match unsafe { raw::db_param_kind(v) } {
            rt::DB_PARAM_NULL => {}
            rt::DB_PARAM_BYTES => {
                let mut p: *const u8 = std::ptr::null();
                let mut len: usize = 0;
                llm_bytes::llm_bytes_view(v, &mut p, &mut len);
                values[i] = p as *const c_char;
                lengths[i] = len as c_int;
                formats[i] = 1;
                types[i] = BYTEAOID;
            }
            rt::DB_PARAM_TEXT => {
                values[i] = v as *const c_char;
            }
            _ => {
                let s = CString::new(v.to_string()).unwrap();
                values[i] = s.as_ptr();
                owned.push(s);
            }
        }
    }

    // Named parameters number by field position, so a statement may skip some
    // ($2 without $1). Send skipped slots as NULL text so the server can infer.
    let numbered = (0..n.min(PG_USED_CAP)).any(|i| used[i]);
    if numbered {
        for i in 0..n.min(PG_USED_CAP) {
            if !used[i] {
                values[i] = std::ptr::null();
                lengths[i] = 0;
                formats[i] = 0;
                types[i] = TEXTOID;
            }
        }
    }

    PgParams {
        values,
        lengths,
        formats,
        types,
        _owned: owned,
    }
}

// --- running a statement ----------------------------------------------------

fn run_stmt(
    h: &mut PgHandle,
    c: &mut PgConn,
    sql: &str,
    params_soa: c_long,
) -> *mut ffi::PGresult {
    let (rewritten, n, used) = scan_sql(sql);
    if n > 0 && params_soa == 0 {
        h.set_err(
            400,
            &format!(
                "pg: statement has {} parameters but no parameter shape was passed",
                n
            ),
        );
        return std::ptr::null_mut();
    }
    let Ok(c_text) = CString::new(rewritten) else {
        h.set_err(400, "pg: SQL contains NUL byte");
        return std::ptr::null_mut();
    };
    let pp = build_params(params_soa, n, &used);
    let pg = c.pg;
    let sent = unsafe {
        ffi::PQsendQueryParams(
            pg,
            c_text.as_ptr(),
            n as c_int,
            if n == 0 { std::ptr::null() } else { pp.types.as_ptr() },
            if n == 0 { std::ptr::null() } else { pp.values.as_ptr() },
            if n == 0 { std::ptr::null() } else { pp.lengths.as_ptr() },
            if n == 0 { std::ptr::null() } else { pp.formats.as_ptr() },
            0,
        )
    };
    drop(pp);
    drop(c_text);

    let st = unsafe { (*c.pool).statement_timeout_ms };
    let deadline: c_long = if st > 0 {
        (unsafe { raw::llm_monotonic_ns() as i64 } + (st + 10_000).saturating_mul(1_000_000))
            as c_long
    } else {
        0
    };

    let transport_err = |h: &mut PgHandle, pg: *mut ffi::PGconn| -> *mut ffi::PGresult {
        let msg = cstr_lossy(unsafe { ffi::PQerrorMessage(pg) });
        h.set_err(503, &format!("pg: connection lost: {}", msg));
        std::ptr::null_mut()
    };
    let timeout_err = |h: &mut PgHandle, c: &mut PgConn| -> *mut ffi::PGresult {
        h.set_err(
            504,
            &format!("pg: no response from the server within {} ms", st + 10_000),
        );
        c.broken = true;
        std::ptr::null_mut()
    };

    if sent == 0 {
        return transport_err(h, pg);
    }
    loop {
        let f = unsafe { ffi::PQflush(pg) };
        if f == 0 {
            break;
        }
        if f < 0 {
            return transport_err(h, pg);
        }
        let w = unsafe {
            raw::llm_wait_fd(
                ffi::PQsocket(pg),
                rt::LLM_WAIT_READ | rt::LLM_WAIT_WRITE,
                deadline,
            )
        };
        if w == 0 {
            return timeout_err(h, c);
        }
        if (w & rt::LLM_WAIT_READ) != 0 && unsafe { ffi::PQconsumeInput(pg) } == 0 {
            return transport_err(h, pg);
        }
    }

    let mut keep: *mut ffi::PGresult = std::ptr::null_mut();
    loop {
        while unsafe { ffi::PQisBusy(pg) } != 0 {
            let w = unsafe { raw::llm_wait_fd(ffi::PQsocket(pg), rt::LLM_WAIT_READ, deadline) };
            if w == 0 {
                if !keep.is_null() {
                    unsafe { ffi::PQclear(keep) };
                }
                return timeout_err(h, c);
            }
            if unsafe { ffi::PQconsumeInput(pg) } == 0 {
                if !keep.is_null() {
                    unsafe { ffi::PQclear(keep) };
                }
                return transport_err(h, pg);
            }
        }
        let r = unsafe { ffi::PQgetResult(pg) };
        if r.is_null() {
            break;
        }
        let s = unsafe { ffi::PQresultStatus(r) };
        let is_err = s == PGRES_FATAL_ERROR || s == PGRES_BAD_RESPONSE;
        if keep.is_null() || is_err {
            if !keep.is_null() && unsafe { ffi::PQresultStatus(keep) } == PGRES_FATAL_ERROR {
                unsafe { ffi::PQclear(r) };
            } else {
                if !keep.is_null() {
                    unsafe { ffi::PQclear(keep) };
                }
                keep = r;
            }
        } else {
            unsafe { ffi::PQclear(r) };
        }
    }

    if keep.is_null() {
        h.set_err(500, "pg: no result");
        return std::ptr::null_mut();
    }
    let s = unsafe { ffi::PQresultStatus(keep) };
    if s == PGRES_FATAL_ERROR || s == PGRES_BAD_RESPONSE || s == PGRES_NONFATAL_ERROR {
        let state_p = unsafe { ffi::PQresultErrorField(keep, PG_DIAG_SQLSTATE) };
        let state = if state_p.is_null() {
            "?????".to_string()
        } else {
            cstr_lossy(state_p)
        };
        let emsg = cstr_lossy(unsafe { ffi::PQresultErrorMessage(keep) });
        h.set_err(map_sqlstate(&state), &format!("pg: {}: {}", state, emsg));
        unsafe { ffi::PQclear(keep) };
        return std::ptr::null_mut();
    }
    if s == PGRES_COPY_IN || s == PGRES_COPY_OUT || s == PGRES_COPY_BOTH {
        h.set_err(400, "pg: COPY is not supported");
        unsafe { ffi::PQclear(keep) };
        c.broken = true;
        return std::ptr::null_mut();
    }
    keep
}

fn run_leased(h: &mut PgHandle, sql: &str, params_soa: c_long) -> *mut ffi::PGresult {
    if h.pool.is_null() {
        return std::ptr::null_mut();
    }
    let mut c_ptr = h.lease;
    if !c_ptr.is_null() && !h.tx_open {
        h.set_err(409, "pg: transaction already committed or rolled back");
        return std::ptr::null_mut();
    }
    if c_ptr.is_null() {
        c_ptr = pool_acquire(h.pool, h);
        if c_ptr.is_null() {
            return std::ptr::null_mut();
        }
    }
    let c = unsafe { &mut *c_ptr };
    let mut r = run_stmt(h, c, sql, params_soa);
    if h.lease.is_null() && !c.broken {
        let ts = unsafe { ffi::PQtransactionStatus(c.pg) };
        if ts == PQTRANS_INTRANS || ts == PQTRANS_INERROR {
            if !r.is_null() {
                unsafe { ffi::PQclear(r) };
                r = std::ptr::null_mut();
            }
            let rb = run_stmt(h, c, "ROLLBACK", 0);
            if !rb.is_null() {
                unsafe { ffi::PQclear(rb) };
            }
            h.set_err(
                400,
                "pg: transaction control outside a transaction handle; use I pg begin",
            );
        }
    }
    if h.lease.is_null() {
        pool_release(c_ptr);
    }
    r
}

fn cell_is_int(r: *const ffi::PGresult, col: c_int) -> bool {
    matches!(
        unsafe { ffi::PQftype(r, col) },
        INT2OID | INT4OID | INT8OID | OIDOID | BOOLOID
    )
}

fn cell_value(r: *const ffi::PGresult, row: c_int, col: c_int) -> c_long {
    if unsafe { ffi::PQgetisnull(r, row, col) } != 0 {
        return unsafe { raw::llm_db_null() };
    }
    let v = unsafe { ffi::PQgetvalue(r, row, col) };
    match unsafe { ffi::PQftype(r, col) } {
        INT2OID | INT4OID | INT8OID | OIDOID => unsafe {
            libc::strtol(v, std::ptr::null_mut(), 10)
        },
        BOOLOID => i64::from(unsafe { *v as u8 == b't' }) as c_long,
        BYTEAOID => unsafe {
            let mut len = 0usize;
            let raw_bytes = ffi::PQunescapeBytea(v as *const u8, &mut len);
            let b = llm_bytes::llm_bytes_from(raw_bytes as *const c_void, len) as c_long;
            ffi::PQfreemem(raw_bytes as *mut c_void);
            b
        },
        _ => unsafe { raw::llm_rt_strdup(v) as c_long },
    }
}

// --- driver entry points --------------------------------------------------

extern "C" fn pg_connect_impl(url: *const c_char) -> c_long {
    rt::guard("pg_connect", 0, || {
        let mut h = Box::new(PgHandle {
            pool: std::ptr::null_mut(),
            lease: std::ptr::null_mut(),
            tx_open: false,
            err_code: 0,
            err: None,
        });
        let url_cstr = if url.is_null() {
            c""
        } else {
            unsafe { CStr::from_ptr(url) }
        };
        let b = url_cstr.to_bytes();
        if !b.starts_with(b"postgresql://") && !b.starts_with(b"postgres://") {
            h.set_err(400, "pg: URL must start with postgresql:// or postgres://");
            return Box::into_raw(h) as i64;
        }
        h.pool = pool_get(url_cstr);
        Box::into_raw(h) as i64
    }) as c_long
}

extern "C" fn pg_query_impl(
    hv: c_long,
    sql: *const c_char,
    fields_csv: *const c_char,
    params_soa: c_long,
) -> c_long {
    rt::guard("pg_query", 0, || {
        if hv == 0 || sql.is_null() {
            return 0;
        }
        let h = unsafe { &mut *(hv as *mut PgHandle) };
        let sql_s = unsafe { CStr::from_ptr(sql) }.to_str().unwrap_or("");
        let r = run_leased(h, sql_s, params_soa);
        if r.is_null() {
            return 0;
        }
        let csv = if fields_csv.is_null() {
            ""
        } else {
            unsafe { CStr::from_ptr(fields_csv) }.to_str().unwrap_or("")
        };
        let nfields = if csv.is_empty() {
            0
        } else {
            csv.bytes().filter(|&b| b == b',').count() + 1
        };
        let rows = unsafe { ffi::PQntuples(r) as i64 };
        let max_rows = unsafe { (*h.pool).max_rows };
        if rows > max_rows {
            h.set_err(
                413,
                &format!("pg: {} rows exceed PG_MAX_ROWS={}; add LIMIT/OFFSET", rows, max_rows),
            );
            unsafe { ffi::PQclear(r) };
            return 0;
        }
        let ncols = unsafe { ffi::PQnfields(r) };
        let mut out = DbRows {
            nfields: 0,
            count: 0,
            cap: 0,
            cells: std::ptr::null_mut(),
            owned_vals: std::ptr::null_mut(),
            n_owned: 0,
            cap_owned: 0,
        };
        unsafe { raw::db_rows_init(&mut out, nfields as c_int) };
        let mut row = vec![0 as c_long; nfields];
        let mut owned = vec![0u8; nfields];
        for i in 0..(rows as c_int) {
            for c in 0..nfields {
                let ci = c as c_int;
                row[c] = if ci < ncols {
                    cell_value(r, i, ci)
                } else {
                    unsafe { raw::llm_db_null() }
                };
                owned[c] = u8::from(
                    !(ci < ncols
                        && unsafe { ffi::PQgetisnull(r, i, ci) } == 0
                        && cell_is_int(r, ci)),
                );
            }
            unsafe { raw::db_rows_add(&mut out, row.as_ptr(), owned.as_ptr()) };
        }
        unsafe { ffi::PQclear(r) };
        unsafe { raw::db_rows_finish(&mut out) as i64 }
    }) as c_long
}

extern "C" fn pg_exec_impl(hv: c_long, sql: *const c_char, params_soa: c_long) -> c_long {
    rt::guard("pg_exec", -1, || {
        if hv == 0 || sql.is_null() {
            return -1;
        }
        let h = unsafe { &mut *(hv as *mut PgHandle) };
        let sql_s = unsafe { CStr::from_ptr(sql) }.to_str().unwrap_or("");
        let r = run_leased(h, sql_s, params_soa);
        if r.is_null() {
            return -1;
        }
        let n = unsafe { ffi::PQcmdTuples(r) };
        let affected = if !n.is_null() && unsafe { *n != 0 } {
            unsafe { libc::strtol(n, std::ptr::null_mut(), 10) as i64 }
        } else {
            0
        };
        unsafe { ffi::PQclear(r) };
        affected
    }) as c_long
}

extern "C" fn pg_close_impl(hv: c_long) {
    if hv == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        let mut h = unsafe { Box::from_raw(hv as *mut PgHandle) };
        if !h.lease.is_null() {
            let lease_ptr = h.lease;
            let lease = unsafe { &mut *lease_ptr };
            if h.tx_open && !lease.broken {
                let r = run_stmt(&mut h, lease, "ROLLBACK", 0);
                if !r.is_null() {
                    unsafe { ffi::PQclear(r) };
                }
            }
            pool_release(lease_ptr);
        }
    });
}

extern "C" fn pg_error_impl(hv: c_long) -> *const c_char {
    if hv == 0 {
        return c"".as_ptr();
    }
    let h = unsafe { &*(hv as *const PgHandle) };
    h.err.as_ref().map(|s| s.as_ptr()).unwrap_or(c"".as_ptr())
}

extern "C" fn pg_error_code_impl(hv: c_long) -> c_int {
    if hv == 0 {
        return 500;
    }
    let h = unsafe { &*(hv as *const PgHandle) };
    if h.err_code != 0 {
        h.err_code
    } else {
        500
    }
}

static PG_DRIVER: SyncDatabaseDriver = SyncDatabaseDriver::new(DatabaseDriver {
    name: c"postgresql".as_ptr(),
    connect: Some(pg_connect_impl),
    query: Some(pg_query_impl),
    exec: Some(pg_exec_impl),
    close: Some(pg_close_impl),
    get_error: Some(pg_error_impl),
    error_code: Some(pg_error_code_impl),
    next: std::ptr::null_mut(),
});

static PG_ALIAS_DRIVER: SyncDatabaseDriver = SyncDatabaseDriver::new(DatabaseDriver {
    name: c"postgres".as_ptr(),
    connect: Some(pg_connect_impl),
    query: Some(pg_query_impl),
    exec: Some(pg_exec_impl),
    close: Some(pg_close_impl),
    get_error: Some(pg_error_impl),
    error_code: Some(pg_error_code_impl),
    next: std::ptr::null_mut(),
});

static PG_TX_DRIVER: SyncDatabaseDriver = SyncDatabaseDriver::new(DatabaseDriver {
    name: c"postgresql-tx".as_ptr(),
    connect: None,
    query: Some(pg_query_impl),
    exec: Some(pg_exec_impl),
    close: Some(pg_close_impl),
    get_error: Some(pg_error_impl),
    error_code: Some(pg_error_code_impl),
    next: std::ptr::null_mut(),
});

#[no_mangle]
pub extern "C" fn pg_register() {
    unsafe {
        raw::db_register_driver(PG_DRIVER.as_mut_ptr());
        raw::db_register_driver(PG_ALIAS_DRIVER.as_mut_ptr());
    }
}

// --- llmlang interface (pg.llmi) -----------------------------------------

#[no_mangle]
pub extern "C" fn pg_enabled() -> i64 {
    1
}

unsafe fn handle_of<'a>(db: i64, want_tx: bool) -> Option<&'a mut PgHandle> {
    if raw::llm_rt_is_type(db as c_long, rt::RT_TYPE_DB) == 0 {
        return None;
    }
    let view = &*(db as *const LlmDbView);
    let matches = if want_tx {
        view.driver == PG_TX_DRIVER.as_mut_ptr()
    } else {
        view.driver == PG_DRIVER.as_mut_ptr() || view.driver == PG_ALIAS_DRIVER.as_mut_ptr()
    };
    if !matches || view.conn == 0 {
        return None;
    }
    Some(&mut *(view.conn as *mut PgHandle))
}

#[no_mangle]
pub extern "C" fn pg_begin(db: i64) -> i64 {
    rt::guard("pg_begin", 0, || {
        if db == 0 && rt::error_code() != 0 {
            return 0;
        }
        let Some(pool_h) = (unsafe { handle_of(db, false) }) else {
            rt::set_error(400, "pg begin: expected a postgresql connection from db connect");
            return 0;
        };
        if pool_h.pool.is_null() {
            rt::set_error(pool_h.err_code, pool_h.err_str());
            return 0;
        }
        let mut h = Box::new(PgHandle {
            pool: pool_h.pool,
            lease: std::ptr::null_mut(),
            tx_open: false,
            err_code: 0,
            err: None,
        });
        let lease = pool_acquire(h.pool, &mut h);
        if lease.is_null() {
            rt::set_error(h.err_code, h.err_str());
            pg_close_impl(Box::into_raw(h) as c_long);
            return 0;
        }
        h.lease = lease;
        h.tx_open = true;
        let r = run_stmt(&mut h, unsafe { &mut *lease }, "BEGIN", 0);
        if r.is_null() {
            rt::set_error(h.err_code, h.err_str());
            h.tx_open = false;
            pg_close_impl(Box::into_raw(h) as c_long);
            return 0;
        }
        unsafe { ffi::PQclear(r) };
        rt::clear_error();
        unsafe { raw::llm_db_wrap(PG_TX_DRIVER.as_mut_ptr(), Box::into_raw(h) as c_long) as i64 }
    })
}

fn finish_tx(tx: i64, verb: &str) -> i64 {
    let Some(h) = (unsafe { handle_of(tx, true) }) else {
        rt::set_error(400, &format!("pg {}: expected a transaction from pg begin", verb));
        return 0;
    };
    if !h.tx_open {
        rt::set_error(409, &format!("pg {}: transaction already finished", verb));
        return 0;
    }
    h.tx_open = false;
    let is_commit = verb.starts_with('c');
    let lease = unsafe { &mut *h.lease };
    let r = run_stmt(h, lease, if is_commit { "COMMIT" } else { "ROLLBACK" }, 0);
    if r.is_null() {
        rt::set_error(h.err_code, h.err_str());
        return 0;
    }
    // COMMIT of a transaction that hit an error reports ROLLBACK.
    let status = cstr_lossy(unsafe { ffi::PQcmdStatus(r) });
    let rolled_back = is_commit && status == "ROLLBACK";
    unsafe { ffi::PQclear(r) };
    if rolled_back {
        rt::set_error(409, "pg commit: transaction had failed and was rolled back");
        return 0;
    }
    rt::clear_error();
    1
}

#[no_mangle]
pub extern "C" fn pg_commit(tx: i64) -> i64 {
    rt::guard("pg_commit", 0, || finish_tx(tx, "commit"))
}

#[no_mangle]
pub extern "C" fn pg_rollback(tx: i64) -> i64 {
    rt::guard("pg_rollback", 0, || finish_tx(tx, "rollback"))
}

#[no_mangle]
pub extern "C" fn pg_stats(db: i64) -> i64 {
    rt::guard("pg_stats", 0, || {
        let h = unsafe { handle_of(db, false).or_else(|| handle_of(db, true)) };
        let Some(h) = h else {
            rt::set_error(400, "pg stats: expected a postgresql connection");
            return 0;
        };
        if h.pool.is_null() {
            rt::set_error(h.err_code, h.err_str());
            return 0;
        }
        let pool = unsafe { &mut *h.pool };
        unsafe { libc::pthread_mutex_lock(&mut pool.m) };
        let mut idle = 0i32;
        let mut cur = pool.idle;
        while !cur.is_null() {
            idle += 1;
            cur = unsafe { (*cur).next };
        }
        let json = format!(
            "{{\"max\":{},\"open\":{},\"idle\":{},\"in_use\":{},\"waiting\":{},\"created\":{},\"timeouts\":{}}}",
            pool.max, pool.open, idle, pool.in_use, pool.waiting, pool.created, pool.timeouts
        );
        unsafe { libc::pthread_mutex_unlock(&mut pool.m) };
        rt::new_string(&json)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlstate_mapping() {
        assert_eq!(map_sqlstate("23505"), 409);
        assert_eq!(map_sqlstate("40001"), 503);
        assert_eq!(map_sqlstate("40P01"), 503);
        assert_eq!(map_sqlstate("57014"), 504);
        assert_eq!(map_sqlstate("55P03"), 503);
        assert_eq!(map_sqlstate("08006"), 503);
        assert_eq!(map_sqlstate("28P01"), 503);
        assert_eq!(map_sqlstate("42601"), 400);
        assert_eq!(map_sqlstate("25P02"), 409);
        assert_eq!(map_sqlstate("XX000"), 500);
        assert_eq!(map_sqlstate("bad"), 500);
    }

    #[test]
    fn scan_sql_rewrites_and_preserves_quotes_and_dollar_params() {
        let (out, n, _) = scan_sql("SELECT * FROM t WHERE a = ? AND b = '?' AND c = ?");
        assert_eq!(out, "SELECT * FROM t WHERE a = $1 AND b = '?' AND c = $2");
        assert_eq!(n, 2);

        let (out, n, used) = scan_sql("SELECT ?3, ?1 -- ?2\n/* ?4 */");
        assert_eq!(out, "SELECT $3, $1 -- ?2\n/* ?4 */");
        assert_eq!(n, 3);
        assert!(used[0]);
        assert!(!used[1]);
        assert!(used[2]);

        // Dollar-quoted strings and existing $n (jsonb ? escape hatch)
        let sql = "SELECT data ? 'k', $tag$?$tag$ FROM t WHERE id = $1";
        let (out, n, used) = scan_sql(sql);
        assert_eq!(out, sql);
        assert_eq!(n, 1);
        assert!(used[0]);
    }
}
