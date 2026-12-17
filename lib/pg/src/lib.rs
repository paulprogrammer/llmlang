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
use llm_rt_sys::raw::{DatabaseDriver, LlmDbView, SyncDatabaseDriver};

#[cfg(test)]
extern crate llm_db;
#[cfg(test)]
extern crate llm_memory;
use std::ffi::{c_char, c_int, c_long, c_uint, CStr, CString};
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};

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

/// Encapsulated RAII wrappers over libpq's asynchronous C API.
#[allow(non_snake_case)]
#[cfg_attr(test, allow(unused_unsafe))]
mod pq {
    use super::*;
    use std::ffi::c_void;

    #[repr(C)]
    struct PGconn {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct PGresult {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct PQconninfoOption {
        keyword: *mut c_char,
        envvar: *mut c_char,
        compiled: *mut c_char,
        val: *mut c_char,
        label: *mut c_char,
        dispchar: *mut c_char,
        dispsize: c_int,
    }

    #[cfg(not(test))]
    extern "C" {
        fn PQconninfoParse(conninfo: *const c_char, errmsg: *mut *mut c_char) -> *mut PQconninfoOption;
        fn PQconninfoFree(conn_options: *mut PQconninfoOption);
        fn PQfreemem(ptr: *mut c_void);
        fn PQconnectStartParams(
            keywords: *const *const c_char,
            values: *const *const c_char,
            expand_dbname: c_int,
        ) -> *mut PGconn;
        fn PQconnectPoll(conn: *mut PGconn) -> c_int;
        fn PQstatus(conn: *const PGconn) -> c_int;
        fn PQtransactionStatus(conn: *const PGconn) -> c_int;
        fn PQsocket(conn: *const PGconn) -> c_int;
        fn PQsetnonblocking(conn: *mut PGconn, arg: c_int) -> c_int;
        fn PQerrorMessage(conn: *const PGconn) -> *const c_char;
        fn PQfinish(conn: *mut PGconn);
        fn PQsendQueryParams(
            conn: *mut PGconn,
            command: *const c_char,
            n_params: c_int,
            param_types: *const Oid,
            param_values: *const *const c_char,
            param_lengths: *const c_int,
            param_formats: *const c_int,
            result_format: c_int,
        ) -> c_int;
        fn PQflush(conn: *mut PGconn) -> c_int;
        fn PQconsumeInput(conn: *mut PGconn) -> c_int;
        fn PQisBusy(conn: *mut PGconn) -> c_int;
        fn PQgetResult(conn: *mut PGconn) -> *mut PGresult;
        fn PQresultStatus(res: *const PGresult) -> c_int;
        fn PQresultErrorField(res: *const PGresult, fieldcode: c_int) -> *const c_char;
        fn PQresultErrorMessage(res: *const PGresult) -> *const c_char;
        fn PQclear(res: *mut PGresult);
        fn PQntuples(res: *const PGresult) -> c_int;
        fn PQnfields(res: *const PGresult) -> c_int;
        fn PQftype(res: *const PGresult, column_number: c_int) -> Oid;
        fn PQgetisnull(res: *const PGresult, row_number: c_int, column_number: c_int) -> c_int;
        fn PQgetvalue(res: *const PGresult, row_number: c_int, column_number: c_int) -> *const c_char;
        fn PQunescapeBytea(from: *const u8, to_length: *mut usize) -> *mut u8;
        fn PQcmdTuples(res: *mut PGresult) -> *const c_char;
        fn PQcmdStatus(res: *mut PGresult) -> *const c_char;
    }

    #[cfg(test)]
    mod stubs {
        use super::*;
        pub fn PQconninfoParse(_: *const c_char, _: *mut *mut c_char) -> *mut PQconninfoOption { panic!("libpq stub") }
        pub fn PQconninfoFree(_: *mut PQconninfoOption) { panic!("libpq stub") }
        pub fn PQfreemem(_: *mut c_void) { panic!("libpq stub") }
        pub fn PQconnectStartParams(_: *const *const c_char, _: *const *const c_char, _: c_int) -> *mut PGconn { panic!("libpq stub") }
        pub fn PQconnectPoll(_: *mut PGconn) -> c_int { panic!("libpq stub") }
        pub fn PQstatus(_: *const PGconn) -> c_int { panic!("libpq stub") }
        pub fn PQtransactionStatus(_: *const PGconn) -> c_int { panic!("libpq stub") }
        pub fn PQsocket(_: *const PGconn) -> c_int { panic!("libpq stub") }
        pub fn PQsetnonblocking(_: *mut PGconn, _: c_int) -> c_int { panic!("libpq stub") }
        pub fn PQerrorMessage(_: *const PGconn) -> *const c_char { panic!("libpq stub") }
        pub fn PQfinish(_: *mut PGconn) { panic!("libpq stub") }
        pub fn PQsendQueryParams(_: *mut PGconn, _: *const c_char, _: c_int, _: *const Oid, _: *const *const c_char, _: *const c_int, _: *const c_int, _: c_int) -> c_int { panic!("libpq stub") }
        pub fn PQflush(_: *mut PGconn) -> c_int { panic!("libpq stub") }
        pub fn PQconsumeInput(_: *mut PGconn) -> c_int { panic!("libpq stub") }
        pub fn PQisBusy(_: *mut PGconn) -> c_int { panic!("libpq stub") }
        pub fn PQgetResult(_: *mut PGconn) -> *mut PGresult { panic!("libpq stub") }
        pub fn PQresultStatus(_: *const PGresult) -> c_int { panic!("libpq stub") }
        pub fn PQresultErrorField(_: *const PGresult, _: c_int) -> *const c_char { panic!("libpq stub") }
        pub fn PQresultErrorMessage(_: *const PGresult) -> *const c_char { panic!("libpq stub") }
        pub fn PQclear(_: *mut PGresult) { panic!("libpq stub") }
        pub fn PQntuples(_: *const PGresult) -> c_int { panic!("libpq stub") }
        pub fn PQnfields(_: *const PGresult) -> c_int { panic!("libpq stub") }
        pub fn PQftype(_: *const PGresult, _: c_int) -> Oid { panic!("libpq stub") }
        pub fn PQgetisnull(_: *const PGresult, _: c_int, _: c_int) -> c_int { panic!("libpq stub") }
        pub fn PQgetvalue(_: *const PGresult, _: c_int, _: c_int) -> *const c_char { panic!("libpq stub") }
        pub fn PQunescapeBytea(_: *const u8, _: *mut usize) -> *mut u8 { panic!("libpq stub") }
        pub fn PQcmdTuples(_: *mut PGresult) -> *const c_char { panic!("libpq stub") }
        pub fn PQcmdStatus(_: *mut PGresult) -> *const c_char { panic!("libpq stub") }
    }
    #[cfg(test)]
    use stubs::*;

    pub struct PqConnInfo(*mut PQconninfoOption);

    impl PqConnInfo {
        pub fn parse(url: &CStr) -> Result<Self, String> {
            let mut perr: *mut c_char = std::ptr::null_mut();
            // SAFETY: `url` is NUL-terminated; libpq allocates `opts` or `perr`.
            let opts = unsafe { PQconninfoParse(url.as_ptr(), &mut perr) };
            if opts.is_null() {
                let msg = if perr.is_null() {
                    "parse error".to_string()
                } else {
                    // SAFETY: `perr` was allocated by libpq and is freed via `PQfreemem`.
                    let s = unsafe { rt::cstr_lossy(perr) };
                    unsafe { PQfreemem(perr as *mut c_void) };
                    s
                };
                return Err(msg);
            }
            Ok(PqConnInfo(opts))
        }

        /// Returns `(keyword, value)` pairs for all non-null options (up to `limit`).
        pub fn entries(&self, limit: usize) -> Vec<(&CStr, &CStr)> {
            let mut out = Vec::new();
            let mut i = 0usize;
            loop {
                // SAFETY: `PQconninfoParse` returns a sentinel-terminated array (null `keyword`).
                let o = unsafe { &*self.0.add(i) };
                if o.keyword.is_null() || out.len() >= limit {
                    break;
                }
                i += 1;
                if o.val.is_null() {
                    continue;
                }
                // SAFETY: both `keyword` and `val` are NUL-terminated strings alive for `&self`.
                let k = unsafe { CStr::from_ptr(o.keyword) };
                let v = unsafe { CStr::from_ptr(o.val) };
                out.push((k, v));
            }
            out
        }
    }

    impl Drop for PqConnInfo {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `PQconninfoParse`.
                unsafe { PQconninfoFree(self.0) };
            }
        }
    }

    pub struct PqConn(*mut PGconn);
    // SAFETY: A `PqConn` is moved between threads only while idle in the pool (synchronized).
    unsafe impl Send for PqConn {}

    impl PqConn {
        pub fn connect_start_params(kw: &[*const c_char], val: &[*const c_char]) -> Option<Self> {
            debug_assert!(kw.last() == Some(&std::ptr::null()) && val.last() == Some(&std::ptr::null()));
            // SAFETY: both arrays are null-terminated and contain valid C strings.
            let c = unsafe { PQconnectStartParams(kw.as_ptr(), val.as_ptr(), 0) };
            if c.is_null() { None } else { Some(PqConn(c)) }
        }

        pub fn status(&self) -> c_int {
            // SAFETY: `self.0` is a live `PGconn`.
            unsafe { PQstatus(self.0) }
        }

        pub fn transaction_status(&self) -> c_int {
            // SAFETY: `self.0` is a live `PGconn`.
            unsafe { PQtransactionStatus(self.0) }
        }

        pub fn socket(&self) -> c_int {
            // SAFETY: `self.0` is a live `PGconn`.
            unsafe { PQsocket(self.0) }
        }

        pub fn set_nonblocking(&mut self, nb: bool) {
            // SAFETY: `self.0` is a live `PGconn`.
            unsafe { PQsetnonblocking(self.0, c_int::from(nb)) };
        }

        pub fn error_message(&self) -> String {
            // SAFETY: `self.0` is a live `PGconn`.
            unsafe { rt::cstr_lossy(PQerrorMessage(self.0)) }
        }

        pub fn connect_poll(&mut self) -> c_int {
            // SAFETY: `self.0` is a live `PGconn`.
            unsafe { PQconnectPoll(self.0) }
        }

        pub fn is_alive(&self) -> bool {
            if self.status() != CONNECTION_OK {
                return false;
            }
            let mut p = libc::pollfd {
                fd: self.socket(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `p` is a valid 1-element `pollfd` array.
            unsafe { libc::poll(&mut p, 1, 0) == 0 }
        }

        pub fn send_query_params(
            &mut self,
            sql: &CStr,
            types: &[Oid],
            values: &[*const c_char],
            lengths: &[c_int],
            formats: &[c_int],
        ) -> bool {
            let n = values.len();
            // SAFETY: `self.0` is live; arrays all have length `n` (or null when `n == 0`).
            unsafe {
                PQsendQueryParams(
                    self.0,
                    sql.as_ptr(),
                    n as c_int,
                    if n == 0 { std::ptr::null() } else { types.as_ptr() },
                    if n == 0 { std::ptr::null() } else { values.as_ptr() },
                    if n == 0 { std::ptr::null() } else { lengths.as_ptr() },
                    if n == 0 { std::ptr::null() } else { formats.as_ptr() },
                    0,
                ) != 0
            }
        }

        pub fn flush(&mut self) -> c_int {
            // SAFETY: `self.0` is live.
            unsafe { PQflush(self.0) }
        }

        pub fn consume_input(&mut self) -> bool {
            // SAFETY: `self.0` is live.
            unsafe { PQconsumeInput(self.0) != 0 }
        }

        pub fn is_busy(&self) -> bool {
            // SAFETY: `self.0` is live.
            unsafe { PQisBusy(self.0) != 0 }
        }

        pub fn get_result(&mut self) -> Option<PqResult> {
            // SAFETY: `self.0` is live; returned result is owned until `PQclear`.
            let r = unsafe { PQgetResult(self.0) };
            if r.is_null() { None } else { Some(PqResult(r)) }
        }
    }

    impl Drop for PqConn {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by `PqConn`.
                unsafe { PQfinish(self.0) };
            }
        }
    }

    pub struct PqResult(*mut PGresult);

    impl PqResult {
        pub fn status(&self) -> c_int {
            // SAFETY: `self.0` is a live `PGresult`.
            unsafe { PQresultStatus(self.0) }
        }

        pub fn sqlstate(&self) -> String {
            // SAFETY: `self.0` is live.
            let s = unsafe { rt::cstr_lossy(PQresultErrorField(self.0, PG_DIAG_SQLSTATE)) };
            if s.is_empty() { "?????".to_string() } else { s }
        }

        pub fn error_message(&self) -> String {
            // SAFETY: `self.0` is live.
            unsafe { rt::cstr_lossy(PQresultErrorMessage(self.0)) }
        }

        pub fn ntuples(&self) -> c_int {
            // SAFETY: `self.0` is live.
            unsafe { PQntuples(self.0) }
        }

        pub fn nfields(&self) -> c_int {
            // SAFETY: `self.0` is live.
            unsafe { PQnfields(self.0) }
        }

        pub fn ftype(&self, col: c_int) -> Oid {
            // SAFETY: `self.0` is live.
            unsafe { PQftype(self.0, col) }
        }

        pub fn is_null(&self, row: c_int, col: c_int) -> bool {
            // SAFETY: `self.0` is live.
            unsafe { PQgetisnull(self.0, row, col) != 0 }
        }

        pub fn value_bytes(&self, row: c_int, col: c_int) -> &[u8] {
            // SAFETY: `PQgetvalue` returns a NUL-terminated text representation alive for `&self`.
            unsafe { rt::cstr_bytes(PQgetvalue(self.0, row, col)).unwrap_or(&[]) }
        }

        pub fn unescape_bytea(&self, row: c_int, col: c_int) -> i64 {
            // SAFETY: `PQgetvalue` is NUL-terminated; `PQunescapeBytea` result is freed with `PQfreemem`.
            unsafe {
                let v = PQgetvalue(self.0, row, col) as *const u8;
                let mut len = 0usize;
                let raw_bytes = PQunescapeBytea(v, &mut len);
                if raw_bytes.is_null() {
                    return rt::new_bytes(&[]);
                }
                let slice = std::slice::from_raw_parts(raw_bytes, len);
                let out = rt::new_bytes(slice);
                PQfreemem(raw_bytes as *mut c_void);
                out
            }
        }

        pub fn cmd_tuples(&mut self) -> i64 {
            // SAFETY: `self.0` is live.
            let s = unsafe { rt::cstr_str(PQcmdTuples(self.0)) }.unwrap_or("");
            s.parse::<i64>().unwrap_or(0)
        }

        pub fn cmd_status(&mut self) -> String {
            // SAFETY: `self.0` is live.
            unsafe { rt::cstr_lossy(PQcmdStatus(self.0)) }
        }
    }

    impl Drop for PqResult {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by `PqResult`.
                unsafe { PQclear(self.0) };
            }
        }
    }
}

use pq::{PqConn, PqConnInfo, PqResult};

struct PgConn {
    pg: PqConn,
    pool: Arc<PgPool>,
    idle_since_ns: i64,
    broken: bool,
}

struct PoolState {
    idle: Vec<PgConn>,
    open: c_int,
    in_use: c_int,
    waiting: c_int,
    created: i64,
    timeouts: i64,
}

struct PgPool {
    url: CString,
    state: rt::TaskMutex<PoolState>,
    waiters: rt::TaskWaitQueue,
    max: c_int,
    acquire_timeout_ms: i64,
    connect_timeout_ms: i64,
    statement_timeout_ms: i64,
    idle_timeout_ns: i64,
    max_rows: i64,
}

fn pools() -> &'static Mutex<Vec<Arc<PgPool>>> {
    static POOLS: OnceLock<Mutex<Vec<Arc<PgPool>>>> = OnceLock::new();
    POOLS.get_or_init(|| Mutex::new(Vec::new()))
}

struct PgHandle {
    pool: Option<Arc<PgPool>>,
    lease: Option<PgConn>,
    tx_open: bool,
    err_code: c_int,
    err: Option<CString>,
}

impl Drop for PgHandle {
    fn drop(&mut self) {
        if let Some(mut lease) = self.lease.take() {
            if self.tx_open && !lease.broken {
                let _ = run_stmt(self, &mut lease, "ROLLBACK", 0);
            }
            pool_release(lease);
        }
    }
}

impl PgHandle {
    fn set_err(&mut self, code: c_int, msg: &str) {
        let trimmed = msg.trim_end_matches(|c| c == '\n' || c == ' ');
        let clean = trimmed.replace('\0', " ");
        self.err = Some(CString::new(clean).unwrap());
        self.err_code = code;
    }

    fn err_str(&self) -> &str {
        self.err.as_ref().and_then(|s| s.to_str().ok()).unwrap_or("")
    }
}

fn env_long(name: &str, dflt: i64, lo: i64, hi: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n >= lo && n <= hi)
        .unwrap_or(dflt)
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
    let mut addrs: Vec<String> = Vec::new();
    for sa in (host, 0u16).to_socket_addrs().map_err(|e| e.to_string())? {
        let one = sa.ip().to_string();
        if !addrs.contains(&one) {
            addrs.push(one);
            if addrs.len() == 4 {
                break;
            }
        }
    }
    if addrs.is_empty() {
        return Err("no addresses resolved".to_string());
    }
    let hosts_joined = vec![host; addrs.len()].join(",");
    let addrs_joined = addrs.join(",");
    Ok((
        CString::new(hosts_joined).unwrap(),
        CString::new(addrs_joined).unwrap(),
    ))
}

fn pg_open(pool: &PgPool, h: &mut PgHandle) -> Option<PqConn> {
    let opts = match PqConnInfo::parse(&pool.url) {
        Ok(o) => o,
        Err(msg) => {
            h.set_err(400, &format!("pg: invalid connection URL: {}", msg));
            return None;
        }
    };

    let entries = opts.entries(58);
    let mut kw: Vec<*const c_char> = Vec::with_capacity(64);
    let mut val: Vec<*const c_char> = Vec::with_capacity(64);
    let mut host: Option<String> = None;
    let mut host_idx: Option<usize> = None;
    let mut has_hostaddr = false;
    let mut has_options = false;
    let mut has_appname = false;
    let mut has_gss = false;

    for (k, v) in &entries {
        let kb = k.to_bytes();
        if kb == b"host" {
            host = Some(v.to_string_lossy().into_owned());
            host_idx = Some(kw.len());
        } else if kb == b"hostaddr" {
            has_hostaddr = true;
        } else if kb == b"options" {
            has_options = true;
        } else if kb == b"application_name" {
            has_appname = true;
        } else if kb == b"gssencmode" {
            has_gss = true;
        }
        kw.push(k.as_ptr());
        val.push(v.as_ptr());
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
                    return None;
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

    let mut conn = match PqConn::connect_start_params(&kw, &val) {
        Some(c) => c,
        None => {
            h.set_err(503, "pg: out of memory");
            return None;
        }
    };
    drop((opt_cstr, owned_hosts, owned_addrs, entries));
    drop(opts);

    let deadline = rt::monotonic_ns() + pool.connect_timeout_ms.saturating_mul(1_000_000);
    let mut st = PGRES_POLLING_WRITING;
    while conn.status() != CONNECTION_BAD {
        if st == PGRES_POLLING_OK {
            break;
        }
        let ev = if st == PGRES_POLLING_READING { rt::LLM_WAIT_READ } else { rt::LLM_WAIT_WRITE };
        if rt::wait_fd(conn.socket(), ev, deadline) == 0 {
            h.set_err(503, &format!("pg: connect timed out after {} ms", pool.connect_timeout_ms));
            return None;
        }
        st = conn.connect_poll();
        if st == PGRES_POLLING_FAILED {
            break;
        }
    }
    if conn.status() != CONNECTION_OK {
        let msg = conn.error_message();
        h.set_err(503, &format!("pg: connection failed: {}", msg));
        return None;
    }
    conn.set_nonblocking(true);
    Some(conn)
}

// --- pool -------------------------------------------------------------------

fn pool_get(url: &CStr) -> Arc<PgPool> {
    let mut guard = pools().lock().unwrap_or_else(|e| e.into_inner());
    for p in guard.iter() {
        if p.url.as_c_str() == url {
            return Arc::clone(p);
        }
    }
    let pool = Arc::new(PgPool {
        url: url.to_owned(),
        state: rt::TaskMutex::new(PoolState {
            idle: Vec::new(),
            open: 0,
            in_use: 0,
            waiting: 0,
            created: 0,
            timeouts: 0,
        }),
        waiters: rt::TaskWaitQueue::new(),
        max: env_long("PG_POOL_SIZE", 10, 1, 10000) as c_int,
        acquire_timeout_ms: env_long("PG_ACQUIRE_TIMEOUT_MS", 5000, 0, 600000),
        connect_timeout_ms: env_long("PG_CONNECT_TIMEOUT_MS", 5000, 100, 600000),
        statement_timeout_ms: env_long("PG_STATEMENT_TIMEOUT_MS", 30000, 0, 86400000),
        idle_timeout_ns: env_long("PG_IDLE_TIMEOUT_S", 300, 1, 86400) * 1_000_000_000,
        max_rows: env_long("PG_MAX_ROWS", 100000, 1, 100000000),
    });
    guard.push(Arc::clone(&pool));
    pool
}

fn pool_acquire(pool: &Arc<PgPool>, h: &mut PgHandle) -> Option<PgConn> {
    let deadline = rt::monotonic_ns() + pool.acquire_timeout_ms.saturating_mul(1_000_000);
    let mut st = pool.state.lock();
    loop {
        while let Some(c) = st.idle.pop() {
            let now = rt::monotonic_ns();
            if now - c.idle_since_ns > pool.idle_timeout_ns || !c.pg.is_alive() {
                st.open -= 1;
                drop(st);
                drop(c); // closes outside the pool lock
                st = pool.state.lock();
                continue;
            }
            st.in_use += 1;
            return Some(c);
        }
        if st.open < pool.max {
            st.open += 1;
            st.in_use += 1;
            drop(st);
            let pg = pg_open(pool, h);
            let mut st = pool.state.lock();
            let Some(pg) = pg else {
                st.open -= 1;
                st.in_use -= 1;
                pool.waiters.signal(&st);
                return None;
            };
            st.created += 1;
            return Some(PgConn {
                pg,
                pool: Arc::clone(pool),
                idle_since_ns: 0,
                broken: false,
            });
        }
        st.waiting += 1;
        let ok = pool.waiters.wait(&mut st, deadline);
        st.waiting -= 1;
        if !ok && rt::monotonic_ns() >= deadline {
            st.timeouts += 1;
            drop(st);
            h.set_err(
                503,
                &format!(
                    "pg: pool exhausted: all {} connections busy for {} ms (PG_POOL_SIZE)",
                    pool.max, pool.acquire_timeout_ms
                ),
            );
            return None;
        }
    }
}

fn pool_release(mut c: PgConn) {
    let pool = Arc::clone(&c.pool);
    let healthy = !c.broken
        && c.pg.status() == CONNECTION_OK
        && c.pg.transaction_status() == PQTRANS_IDLE;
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

fn build_params(params_soa: i64, n: usize, used: &[bool; PG_USED_CAP]) -> PgParams {
    let mut values = vec![std::ptr::null(); n];
    let mut lengths = vec![0 as c_int; n];
    let mut formats = vec![0 as c_int; n];
    let mut types = vec![0 as Oid; n];
    let mut owned: Vec<CString> = Vec::new();

    for i in 0..n {
        let v = rt::db_param(params_soa, i as i32);
        match rt::db_param_kind(v) {
            rt::DB_PARAM_NULL => {}
            rt::DB_PARAM_BYTES => {
                // SAFETY: `v` is a live Bytes parameter from the caller's SoA.
                let bytes = unsafe { rt::arg_bytes(v) }.unwrap_or(&[]);
                values[i] = bytes.as_ptr() as *const c_char;
                lengths[i] = bytes.len() as c_int;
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

    PgParams { values, lengths, formats, types, _owned: owned }
}

// --- running a statement ----------------------------------------------------

fn run_stmt(h: &mut PgHandle, c: &mut PgConn, sql: &str, params_soa: i64) -> Option<PqResult> {
    let (rewritten, n, used) = scan_sql(sql);
    if n > 0 && params_soa == 0 {
        h.set_err(
            400,
            &format!(
                "pg: statement has {} parameters but no parameter shape was passed",
                n
            ),
        );
        return None;
    }
    let Ok(c_text) = CString::new(rewritten) else {
        h.set_err(400, "pg: SQL contains NUL byte");
        return None;
    };
    let pp = build_params(params_soa, n, &used);
    let sent = c
        .pg
        .send_query_params(&c_text, &pp.types, &pp.values, &pp.lengths, &pp.formats);
    drop((pp, c_text));

    let st = c.pool.statement_timeout_ms;
    let deadline = if st > 0 {
        rt::monotonic_ns() + (st + 10_000).saturating_mul(1_000_000)
    } else {
        0
    };

    let transport_err = |h: &mut PgHandle, c: &PgConn| -> Option<PqResult> {
        h.set_err(503, &format!("pg: connection lost: {}", c.pg.error_message()));
        None
    };
    let timeout_err = |h: &mut PgHandle, c: &mut PgConn| -> Option<PqResult> {
        h.set_err(504, &format!("pg: no response from the server within {} ms", st + 10_000));
        c.broken = true;
        None
    };

    if !sent {
        return transport_err(h, c);
    }
    loop {
        let f = c.pg.flush();
        if f == 0 {
            break;
        }
        if f < 0 {
            return transport_err(h, c);
        }
        let w = rt::wait_fd(c.pg.socket(), rt::LLM_WAIT_READ | rt::LLM_WAIT_WRITE, deadline);
        if w == 0 {
            return timeout_err(h, c);
        }
        if (w & rt::LLM_WAIT_READ) != 0 && !c.pg.consume_input() {
            return transport_err(h, c);
        }
    }

    let mut keep: Option<PqResult> = None;
    loop {
        while c.pg.is_busy() {
            let w = rt::wait_fd(c.pg.socket(), rt::LLM_WAIT_READ, deadline);
            if w == 0 {
                return timeout_err(h, c);
            }
            if !c.pg.consume_input() {
                return transport_err(h, c);
            }
        }
        let Some(r) = c.pg.get_result() else {
            break;
        };
        let s = r.status();
        let is_err = s == PGRES_FATAL_ERROR || s == PGRES_BAD_RESPONSE;
        match keep {
            None => keep = Some(r),
            Some(ref existing) if is_err && existing.status() != PGRES_FATAL_ERROR => keep = Some(r),
            _ => {} // `r` is dropped (`PQclear`)
        }
    }

    let Some(keep) = keep else {
        h.set_err(500, "pg: no result");
        return None;
    };
    let s = keep.status();
    if s == PGRES_FATAL_ERROR || s == PGRES_BAD_RESPONSE || s == PGRES_NONFATAL_ERROR {
        let state = keep.sqlstate();
        let emsg = keep.error_message();
        h.set_err(map_sqlstate(&state), &format!("pg: {}: {}", state, emsg));
        return None;
    }
    if s == PGRES_COPY_IN || s == PGRES_COPY_OUT || s == PGRES_COPY_BOTH {
        h.set_err(400, "pg: COPY is not supported");
        c.broken = true;
        return None;
    }
    Some(keep)
}

fn run_leased(h: &mut PgHandle, sql: &str, params_soa: i64) -> Option<PqResult> {
    let pool = h.pool.as_ref().map(Arc::clone)?;
    if let Some(mut lease) = h.lease.take() {
        if !h.tx_open {
            h.lease = Some(lease);
            h.set_err(409, "pg: transaction already committed or rolled back");
            return None;
        }
        let r = run_stmt(h, &mut lease, sql, params_soa);
        h.lease = Some(lease);
        return r;
    }

    let mut c = pool_acquire(&pool, h)?;
    let mut r = run_stmt(h, &mut c, sql, params_soa);
    if !c.broken {
        let ts = c.pg.transaction_status();
        if ts == PQTRANS_INTRANS || ts == PQTRANS_INERROR {
            r = None;
            let _ = run_stmt(h, &mut c, "ROLLBACK", 0);
            h.set_err(
                400,
                "pg: transaction control outside a transaction handle; use I pg begin",
            );
        }
    }
    pool_release(c);
    r
}

fn cell_is_int(r: &PqResult, col: c_int) -> bool {
    matches!(r.ftype(col), INT2OID | INT4OID | INT8OID | OIDOID | BOOLOID)
}

fn cell_value(r: &PqResult, row: c_int, col: c_int) -> c_long {
    if r.is_null(row, col) {
        return rt::db_null() as c_long;
    }
    match r.ftype(col) {
        INT2OID | INT4OID | INT8OID | OIDOID => {
            let s = std::str::from_utf8(r.value_bytes(row, col)).unwrap_or("");
            s.trim().parse::<i64>().unwrap_or(0) as c_long
        }
        BOOLOID => i64::from(r.value_bytes(row, col).first() == Some(&b't')) as c_long,
        BYTEAOID => r.unescape_bytea(row, col) as c_long,
        _ => rt::new_string_bytes(r.value_bytes(row, col)) as c_long,
    }
}

// --- driver entry points --------------------------------------------------

extern "C" fn pg_connect_impl(url: *const c_char) -> c_long {
    rt::guard("pg_connect", 0, || {
        let mut h = Box::new(PgHandle {
            pool: None,
            lease: None,
            tx_open: false,
            err_code: 0,
            err: None,
        });
        // SAFETY: `url` is checked for null.
        let url_cstr = unsafe {
            if url.is_null() { c"" } else { CStr::from_ptr(url) }
        };
        let b = url_cstr.to_bytes();
        if !b.starts_with(b"postgresql://") && !b.starts_with(b"postgres://") {
            h.set_err(400, "pg: URL must start with postgresql:// or postgres://");
            return Box::into_raw(h) as i64;
        }
        h.pool = Some(pool_get(url_cstr));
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
        // SAFETY: `hv`, `sql`, and `fields_csv` are provided by `llm-db`.
        let (h, sql_s, csv) = unsafe {
            (
                &mut *(hv as *mut PgHandle),
                rt::cstr_str(sql).unwrap_or(""),
                rt::cstr_str(fields_csv).unwrap_or(""),
            )
        };
        let Some(r) = run_leased(h, sql_s, params_soa as i64) else {
            return 0;
        };
        let nfields = if csv.is_empty() {
            0
        } else {
            csv.bytes().filter(|&b| b == b',').count() + 1
        };
        let rows = r.ntuples() as i64;
        let max_rows = h.pool.as_ref().map(|p| p.max_rows).unwrap_or(100000);
        if rows > max_rows {
            h.set_err(
                413,
                &format!("pg: {} rows exceed PG_MAX_ROWS={}; add LIMIT/OFFSET", rows, max_rows),
            );
            return 0;
        }
        let ncols = r.nfields();
        let mut out = rt::DbRowsBuilder::new(nfields as i32);
        let mut row = vec![0 as c_long; nfields];
        let mut owned = vec![0u8; nfields];
        for i in 0..(rows as c_int) {
            for c in 0..nfields {
                let ci = c as c_int;
                row[c] = if ci < ncols {
                    cell_value(&r, i, ci)
                } else {
                    rt::db_null() as c_long
                };
                owned[c] = u8::from(!(ci < ncols && !r.is_null(i, ci) && cell_is_int(&r, ci)));
            }
            out.push_row(&row, &owned);
        }
        out.finish()
    }) as c_long
}

extern "C" fn pg_exec_impl(hv: c_long, sql: *const c_char, params_soa: c_long) -> c_long {
    rt::guard("pg_exec", -1, || {
        if hv == 0 || sql.is_null() {
            return -1;
        }
        // SAFETY: `hv` and `sql` are provided by `llm-db`.
        let (h, sql_s) = unsafe { (&mut *(hv as *mut PgHandle), rt::cstr_str(sql).unwrap_or("")) };
        let Some(mut r) = run_leased(h, sql_s, params_soa as i64) else {
            return -1;
        };
        r.cmd_tuples()
    }) as c_long
}

extern "C" fn pg_close_impl(hv: c_long) {
    if hv == 0 {
        return;
    }
    // SAFETY: `hv` was allocated by `pg_connect_impl` or `pg_begin` via `Box::into_raw`.
    let _ = std::panic::catch_unwind(|| drop(unsafe { Box::from_raw(hv as *mut PgHandle) }));
}

extern "C" fn pg_error_impl(hv: c_long) -> *const c_char {
    if hv == 0 {
        return c"".as_ptr();
    }
    // SAFETY: `hv` is a live `PgHandle`.
    let h = unsafe { &*(hv as *const PgHandle) };
    h.err.as_ref().map(|s| s.as_ptr()).unwrap_or(c"".as_ptr())
}

extern "C" fn pg_error_code_impl(hv: c_long) -> c_int {
    if hv == 0 {
        return 500;
    }
    // SAFETY: `hv` is a live `PgHandle`.
    let h = unsafe { &*(hv as *const PgHandle) };
    if h.err_code != 0 { h.err_code } else { 500 }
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
    rt::register_db_driver(&PG_DRIVER);
    rt::register_db_driver(&PG_ALIAS_DRIVER);
}

// --- llmlang interface (pg.llmi) -----------------------------------------

#[no_mangle]
pub extern "C" fn pg_enabled() -> i64 {
    1
}

unsafe fn handle_of<'a>(db: i64, want_tx: bool) -> Option<&'a mut PgHandle> {
    if !rt::is_type(db, rt::RT_TYPE_DB) {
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
        // SAFETY: `db` is validated by `handle_of`.
        let Some(pool_h) = (unsafe { handle_of(db, false) }) else {
            rt::set_error(400, "pg begin: expected a postgresql connection from db connect");
            return 0;
        };
        let Some(pool) = pool_h.pool.as_ref().map(Arc::clone) else {
            rt::set_error(pool_h.err_code, pool_h.err_str());
            return 0;
        };
        let mut h = Box::new(PgHandle {
            pool: Some(Arc::clone(&pool)),
            lease: None,
            tx_open: false,
            err_code: 0,
            err: None,
        });
        let Some(mut lease) = pool_acquire(&pool, &mut h) else {
            rt::set_error(h.err_code, h.err_str());
            return 0;
        };
        if run_stmt(&mut h, &mut lease, "BEGIN", 0).is_none() {
            rt::set_error(h.err_code, h.err_str());
            pool_release(lease);
            return 0;
        }
        h.lease = Some(lease);
        h.tx_open = true;
        rt::clear_error();
        rt::wrap_db_conn(&PG_TX_DRIVER, Box::into_raw(h) as i64)
    })
}

fn finish_tx(tx: i64, verb: &str) -> i64 {
    // SAFETY: `tx` is validated by `handle_of`.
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
    let Some(mut lease) = h.lease.take() else {
        rt::set_error(409, &format!("pg {}: transaction already finished", verb));
        return 0;
    };
    let res = run_stmt(h, &mut lease, if is_commit { "COMMIT" } else { "ROLLBACK" }, 0);
    h.lease = Some(lease);
    let Some(mut r) = res else {
        rt::set_error(h.err_code, h.err_str());
        return 0;
    };
    // COMMIT of a transaction that hit an error reports ROLLBACK.
    let rolled_back = is_commit && r.cmd_status() == "ROLLBACK";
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
        // SAFETY: `db` is validated by `handle_of`.
        let h = unsafe { handle_of(db, false).or_else(|| handle_of(db, true)) };
        let Some(h) = h else {
            rt::set_error(400, "pg stats: expected a postgresql connection");
            return 0;
        };
        let Some(pool) = h.pool.as_ref() else {
            rt::set_error(h.err_code, h.err_str());
            return 0;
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
