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

use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use llm_db::{
    count_csv_fields, register_rust_driver, with_rust_conn, wrap_rust_conn, DbConn, DbDriver,
    DbError, DbParam, DbParams, RowsBuilder,
};
use llm_rt_sys as rt;
use llm_rt_sys::net::{TaskStream, TaskTcpStream, TaskUnixStream};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::ssl::{HandshakeError, SslConnector, SslFiletype, SslMethod, SslStream, SslVerifyMode};
use openssl::x509::X509VerifyResult;
use postgres_protocol::authentication::md5_hash;
use postgres_protocol::authentication::sasl::{
    ChannelBinding, ScramSha256, SCRAM_SHA_256, SCRAM_SHA_256_PLUS,
};
use postgres_protocol::message::backend::{ErrorResponseBody, Message};
use postgres_protocol::message::frontend;
use postgres_protocol::IsNull;
use std::any::Any;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(test)]
extern crate llm_memory;

const BOOLOID: u32 = 16;
const BYTEAOID: u32 = 17;
const INT8OID: u32 = 20;
const INT2OID: u32 = 21;
const INT4OID: u32 = 23;
const TEXTOID: u32 = 25;
const OIDOID: u32 = 26;

const PG_USED_CAP: usize = 256;

// --- URL & config parsing ---------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SslMode {
    Disable,
    Allow,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl SslMode {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "disable" => Ok(SslMode::Disable),
            "allow" => Ok(SslMode::Allow),
            "prefer" => Ok(SslMode::Prefer),
            "require" => Ok(SslMode::Require),
            "verify-ca" => Ok(SslMode::VerifyCa),
            "verify-full" => Ok(SslMode::VerifyFull),
            other => Err(format!("invalid sslmode '{}'", other)),
        }
    }
}

#[derive(Debug, Clone)]
struct PgConfig {
    host: String,
    hostaddr: Option<String>,
    port: u16,
    user: String,
    password: String,
    dbname: String,
    sslmode: SslMode,
    sslrootcert: Option<String>,
    sslcert: Option<String>,
    sslkey: Option<String>,
    options: Option<String>,
    application_name: String,
    connect_timeout_ms: Option<i64>,
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_pg_url(url: &str) -> Result<PgConfig, String> {
    let rest = url
        .strip_prefix("postgresql://")
        .or_else(|| url.strip_prefix("postgres://"))
        .ok_or_else(|| "pg: URL must start with postgresql:// or postgres://".to_string())?;

    let (before_q, query) = match rest.split_once('?') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    let (authority, path_db) = match before_q.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (before_q, None),
    };
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };

    let mut user = std::env::var("PGUSER")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "postgres".to_string());
    let mut password = std::env::var("PGPASSWORD").unwrap_or_default();
    if let Some(ui) = userinfo {
        match ui.split_once(':') {
            Some((u, p)) => {
                if !u.is_empty() {
                    user = percent_decode(u);
                }
                password = percent_decode(p);
            }
            None => {
                if !ui.is_empty() {
                    user = percent_decode(ui);
                }
            }
        }
    }

    let mut host = std::env::var("PGHOST").unwrap_or_else(|_| "localhost".to_string());
    let mut port: u16 = std::env::var("PGPORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5432);

    if !hostport.is_empty() {
        if let Some(after_bracket) = hostport.strip_prefix('[') {
            let (h, tail) = after_bracket
                .split_once(']')
                .ok_or_else(|| "pg: invalid IPv6 host in URL".to_string())?;
            host = percent_decode(h);
            if let Some(p_str) = tail.strip_prefix(':') {
                if !p_str.is_empty() {
                    port = p_str
                        .parse()
                        .map_err(|_| format!("pg: invalid port '{}'", p_str))?;
                }
            }
        } else if let Some((h, p_str)) = hostport.rsplit_once(':') {
            if !h.is_empty() {
                host = percent_decode(h);
            }
            if !p_str.is_empty() {
                port = p_str
                    .parse()
                    .map_err(|_| format!("pg: invalid port '{}'", p_str))?;
            }
        } else {
            host = percent_decode(hostport);
        }
    }

    let mut dbname = path_db
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .or_else(|| std::env::var("PGDATABASE").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| user.clone());

    let mut sslmode = std::env::var("PGSSLMODE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| SslMode::parse(&s))
        .transpose()?
        .unwrap_or(SslMode::Prefer);
    let mut sslrootcert = std::env::var("PGSSLROOTCERT")
        .ok()
        .filter(|s| !s.is_empty());
    let mut sslcert = std::env::var("PGSSLCERT").ok().filter(|s| !s.is_empty());
    let mut sslkey = std::env::var("PGSSLKEY").ok().filter(|s| !s.is_empty());
    let mut hostaddr: Option<String> = None;
    let mut options: Option<String> = None;
    let mut application_name = "llmlang".to_string();
    let mut connect_timeout_ms: Option<i64> = None;

    if let Some(q) = query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, percent_decode(v)),
                None => (pair, String::new()),
            };
            match k {
                "host" => host = v,
                "hostaddr" => {
                    if !v.is_empty() {
                        hostaddr = Some(v);
                    }
                }
                "port" => {
                    if !v.is_empty() {
                        port = v.parse().map_err(|_| format!("pg: invalid port '{}'", v))?;
                    }
                }
                "user" => user = v,
                "password" => password = v,
                "dbname" => dbname = v,
                "sslmode" => sslmode = SslMode::parse(&v)?,
                "sslrootcert" => {
                    if !v.is_empty() {
                        sslrootcert = Some(v);
                    }
                }
                "sslcert" => {
                    if !v.is_empty() {
                        sslcert = Some(v);
                    }
                }
                "sslkey" => {
                    if !v.is_empty() {
                        sslkey = Some(v);
                    }
                }
                "options" => {
                    if !v.is_empty() {
                        options = Some(v);
                    }
                }
                "application_name" => {
                    if !v.is_empty() {
                        application_name = v;
                    }
                }
                "connect_timeout" => {
                    if let Ok(sec) = v.parse::<i64>() {
                        if sec > 0 {
                            connect_timeout_ms = Some(sec.saturating_mul(1000));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(PgConfig {
        host,
        hostaddr,
        port,
        user,
        password,
        dbname,
        sslmode,
        sslrootcert,
        sslcert,
        sslkey,
        options,
        application_name,
        connect_timeout_ms,
    })
}

// --- SQLSTATE to HTTP-style code --------------------------------------------

fn map_sqlstate(st: &str) -> i32 {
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

// --- wire stream & TLS ------------------------------------------------------

enum PgStream {
    Plain(TaskStream),
    Tls(SslStream<TaskStream>),
}

impl PgStream {
    fn set_deadline(&self, deadline_ns: i64) {
        match self {
            PgStream::Plain(s) => s.set_deadline(deadline_ns),
            PgStream::Tls(ssl) => ssl.get_ref().set_deadline(deadline_ns),
        }
    }

    fn is_open(&self) -> bool {
        match self {
            PgStream::Plain(s) => s.is_open(),
            PgStream::Tls(ssl) => ssl.ssl().pending() == 0 && ssl.get_ref().is_open(),
        }
    }
}

impl Read for PgStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            PgStream::Plain(s) => s.read(buf),
            PgStream::Tls(ssl) => ssl.read(buf),
        }
    }
}

impl Write for PgStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            PgStream::Plain(s) => s.write(buf),
            PgStream::Tls(ssl) => ssl.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            PgStream::Plain(s) => s.flush(),
            PgStream::Tls(ssl) => ssl.flush(),
        }
    }
}

fn tls_server_end_point(ssl: &SslStream<TaskStream>) -> Option<Vec<u8>> {
    let cert = ssl.ssl().peer_certificate()?;
    let nid = cert.signature_algorithm().object().nid();
    let md = match nid {
        Nid::SHA384WITHRSAENCRYPTION | Nid::ECDSA_WITH_SHA384 => MessageDigest::sha384(),
        Nid::SHA512WITHRSAENCRYPTION | Nid::ECDSA_WITH_SHA512 => MessageDigest::sha512(),
        _ => MessageDigest::sha256(),
    };
    cert.digest(md).ok().map(|d| d.to_vec())
}

fn parse_error_body(body: &ErrorResponseBody) -> (String, String) {
    let mut sqlstate = String::new();
    let mut message = String::new();
    let mut fields = body.fields();
    while let Ok(Some(field)) = fields.next() {
        match field.type_() {
            b'C' => sqlstate = String::from_utf8_lossy(field.value_bytes()).into_owned(),
            b'M' => message = String::from_utf8_lossy(field.value_bytes()).into_owned(),
            _ => {}
        }
    }
    if sqlstate.is_empty() {
        sqlstate = "?????".to_string();
    }
    (sqlstate, message)
}

fn decode_pg_bytea(raw: &[u8]) -> Vec<u8> {
    if let Some(hex) = raw.strip_prefix(b"\\x") {
        let mut out = Vec::with_capacity(hex.len() / 2);
        let mut i = 0;
        while i + 1 < hex.len() {
            if let (Some(hi), Some(lo)) = (hex_val(hex[i]), hex_val(hex[i + 1])) {
                out.push((hi << 4) | lo);
            }
            i += 2;
        }
        return out;
    }
    // Legacy escape format (`\\` or `\ooo` octal).
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() {
            if raw[i + 1] == b'\\' {
                out.push(b'\\');
                i += 2;
                continue;
            }
            if i + 3 < raw.len()
                && (b'0'..=b'3').contains(&raw[i + 1])
                && (b'0'..=b'7').contains(&raw[i + 2])
                && (b'0'..=b'7').contains(&raw[i + 3])
            {
                let v = ((raw[i + 1] - b'0') << 6)
                    | ((raw[i + 2] - b'0') << 3)
                    | (raw[i + 3] - b'0');
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn parse_cmd_tuples(tag: &str) -> i64 {
    let mut parts = tag.split_whitespace();
    let Some(cmd) = parts.next() else {
        return 0;
    };
    match cmd {
        "INSERT" | "UPDATE" | "DELETE" | "MOVE" | "FETCH" | "COPY" | "MERGE" => parts
            .last()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0),
        _ => 0,
    }
}

struct PgWireConn {
    stream: PgStream,
    read_buf: BytesMut,
    tx_status: u8, // b'I' idle, b'T' in-tx, b'E' failed-tx
    broken: bool,
}

impl PgWireConn {
    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.stream.write_all(data)?;
        self.stream.flush()
    }

    fn next_message(&mut self) -> io::Result<Message> {
        loop {
            if let Some(msg) = Message::parse(&mut self.read_buf)? {
                return Ok(msg);
            }
            let mut tmp = [0u8; 16384];
            let n = self.stream.read(&mut tmp)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "server closed the connection unexpectedly",
                ));
            }
            self.read_buf.extend_from_slice(&tmp[..n]);
        }
    }

    fn connect(cfg: &PgConfig, pool: &PgPool) -> Result<Self, DbError> {
        let timeout_ms = cfg.connect_timeout_ms.unwrap_or(pool.connect_timeout_ms);
        let deadline = rt::monotonic_ns() + timeout_ms.saturating_mul(1_000_000);

        let mut base_stream = if cfg.host.starts_with('/') {
            let sock_path = format!("{}/.s.PGSQL.{}", cfg.host.trim_end_matches('/'), cfg.port);
            let u = TaskUnixStream::connect(Path::new(&sock_path), deadline).map_err(|e| {
                if e.kind() == io::ErrorKind::TimedOut {
                    DbError::new(503, format!("pg: connect timed out after {} ms", timeout_ms))
                } else {
                    DbError::new(503, format!("pg: connection failed: {}", e))
                }
            })?;
            TaskStream::Unix(u)
        } else {
            let lookup_host = cfg.hostaddr.as_deref().unwrap_or(&cfg.host);
            let addrs = rt::net::resolve_blocking(lookup_host, cfg.port).map_err(|e| {
                DbError::new(
                    503,
                    format!("pg: cannot resolve host '{}': {}", lookup_host, e),
                )
            })?;
            if addrs.is_empty() {
                return Err(DbError::new(
                    503,
                    format!("pg: cannot resolve host '{}': no addresses", lookup_host),
                ));
            }
            let mut last_err: Option<io::Error> = None;
            let mut tcp: Option<TaskTcpStream> = None;
            for addr in addrs {
                match TaskTcpStream::connect(addr, deadline) {
                    Ok(s) => {
                        tcp = Some(s);
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            match tcp {
                Some(s) => TaskStream::Tcp(s),
                None => {
                    let e = last_err.unwrap_or_else(|| {
                        io::Error::new(io::ErrorKind::ConnectionRefused, "connection refused")
                    });
                    if e.kind() == io::ErrorKind::TimedOut {
                        return Err(DbError::new(
                            503,
                            format!("pg: connect timed out after {} ms", timeout_ms),
                        ));
                    }
                    return Err(DbError::new(503, format!("pg: connection failed: {}", e)));
                }
            }
        };

        // Negotiate TLS on TCP connections when sslmode != disable.
        let mut tls_cb: Option<Vec<u8>> = None;
        let stream = if matches!(base_stream, TaskStream::Tcp(_)) && cfg.sslmode != SslMode::Disable
        {
            base_stream.set_deadline(deadline);
            let mut req = BytesMut::with_capacity(8);
            frontend::ssl_request(&mut req);
            base_stream
                .write_all(&req)
                .map_err(|e| DbError::new(503, format!("pg: connection failed: {}", e)))?;
            let mut reply = [0u8; 1];
            base_stream
                .read_exact(&mut reply)
                .map_err(|e| DbError::new(503, format!("pg: connection failed: {}", e)))?;
            match reply[0] {
                b'S' => {
                    let ssl = upgrade_tls(base_stream, cfg, deadline)?;
                    tls_cb = tls_server_end_point(&ssl);
                    PgStream::Tls(ssl)
                }
                b'N' => {
                    if matches!(
                        cfg.sslmode,
                        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull
                    ) {
                        return Err(DbError::new(
                            503,
                            "pg: connection failed: server does not support SSL",
                        ));
                    }
                    PgStream::Plain(base_stream)
                }
                other => {
                    return Err(DbError::new(
                        503,
                        format!("pg: connection failed: unexpected SSL response 0x{:02x}", other),
                    ));
                }
            }
        } else {
            PgStream::Plain(base_stream)
        };

        let mut conn = PgWireConn {
            stream,
            read_buf: BytesMut::with_capacity(8192),
            tx_status: b'I',
            broken: false,
        };
        conn.stream.set_deadline(deadline);

        let default_opts = if cfg.options.is_none() && pool.statement_timeout_ms > 0 {
            Some(format!("-c statement_timeout={}", pool.statement_timeout_ms))
        } else {
            None
        };
        let mut params: Vec<(&str, &str)> = vec![
            ("user", &cfg.user),
            ("database", &cfg.dbname),
            ("client_encoding", "UTF8"),
            ("application_name", &cfg.application_name),
        ];
        if let Some(ref o) = cfg.options {
            params.push(("options", o.as_str()));
        } else if let Some(ref o) = default_opts {
            params.push(("options", o.as_str()));
        }

        let mut out = BytesMut::with_capacity(128);
        frontend::startup_message(params, &mut out)
            .map_err(|e| DbError::new(400, format!("pg: invalid startup parameter: {}", e)))?;
        conn.write_all(&out).map_err(|e| map_conn_io(e, timeout_ms))?;

        let mut scram: Option<ScramSha256> = None;
        loop {
            let msg = conn.next_message().map_err(|e| map_conn_io(e, timeout_ms))?;
            match msg {
                Message::AuthenticationOk => {}
                Message::AuthenticationCleartextPassword => {
                    let mut pbuf = BytesMut::new();
                    frontend::password_message(cfg.password.as_bytes(), &mut pbuf)
                        .map_err(|e| DbError::new(400, format!("pg: invalid password: {}", e)))?;
                    conn.write_all(&pbuf)
                        .map_err(|e| map_conn_io(e, timeout_ms))?;
                }
                Message::AuthenticationMd5Password(body) => {
                    let hashed = md5_hash(
                        cfg.user.as_bytes(),
                        cfg.password.as_bytes(),
                        body.salt(),
                    );
                    let mut pbuf = BytesMut::new();
                    frontend::password_message(hashed.as_bytes(), &mut pbuf)
                        .map_err(|e| DbError::new(400, format!("pg: invalid password: {}", e)))?;
                    conn.write_all(&pbuf)
                        .map_err(|e| map_conn_io(e, timeout_ms))?;
                }
                Message::AuthenticationSasl(body) => {
                    let mut has_plus = false;
                    let mut has_plain = false;
                    let mut mechs = body.mechanisms();
                    while let Ok(Some(m)) = mechs.next() {
                        if m == SCRAM_SHA_256_PLUS {
                            has_plus = true;
                        } else if m == SCRAM_SHA_256 {
                            has_plain = true;
                        }
                    }
                    let (mech, cb) = if has_plus && tls_cb.is_some() {
                        (
                            SCRAM_SHA_256_PLUS,
                            ChannelBinding::tls_server_end_point(tls_cb.clone().unwrap()),
                        )
                    } else if has_plain {
                        let cb = if has_plus {
                            ChannelBinding::unsupported()
                        } else {
                            ChannelBinding::unrequested()
                        };
                        (SCRAM_SHA_256, cb)
                    } else {
                        return Err(DbError::new(
                            503,
                            "pg: connection failed: no supported SASL mechanism",
                        ));
                    };
                    let state = ScramSha256::new(cfg.password.as_bytes(), cb);
                    let mut pbuf = BytesMut::new();
                    frontend::sasl_initial_response(mech, state.message(), &mut pbuf)
                        .map_err(|e| DbError::new(503, format!("pg: SASL error: {}", e)))?;
                    conn.write_all(&pbuf)
                        .map_err(|e| map_conn_io(e, timeout_ms))?;
                    scram = Some(state);
                }
                Message::AuthenticationSaslContinue(body) => {
                    let Some(ref mut state) = scram else {
                        return Err(DbError::new(503, "pg: unexpected SASL continue"));
                    };
                    state
                        .update(body.data())
                        .map_err(|e| DbError::new(503, format!("pg: SASL auth failed: {}", e)))?;
                    let mut pbuf = BytesMut::new();
                    frontend::sasl_response(state.message(), &mut pbuf)
                        .map_err(|e| DbError::new(503, format!("pg: SASL error: {}", e)))?;
                    conn.write_all(&pbuf)
                        .map_err(|e| map_conn_io(e, timeout_ms))?;
                }
                Message::AuthenticationSaslFinal(body) => {
                    let Some(ref mut state) = scram else {
                        return Err(DbError::new(503, "pg: unexpected SASL final"));
                    };
                    state
                        .finish(body.data())
                        .map_err(|e| DbError::new(503, format!("pg: SASL verify failed: {}", e)))?;
                }
                Message::ErrorResponse(err) => {
                    let (sqlstate, message) = parse_error_body(&err);
                    return Err(DbError::new(
                        503,
                        format!("pg: connection failed: {}: {}", sqlstate, message),
                    ));
                }
                Message::ReadyForQuery(rfq) => {
                    conn.tx_status = rfq.status();
                    return Ok(conn);
                }
                Message::ParameterStatus(_)
                | Message::BackendKeyData(_)
                | Message::NoticeResponse(_)
                | Message::NotificationResponse(_) => {}
                _ => {
                    return Err(DbError::new(
                        503,
                        "pg: connection failed: unsupported authentication method",
                    ));
                }
            }
        }
    }

    fn is_alive(&self) -> bool {
        !self.broken && self.stream.is_open()
    }
}

impl Drop for PgWireConn {
    fn drop(&mut self) {
        if !self.broken {
            let mut out = BytesMut::with_capacity(8);
            frontend::terminate(&mut out);
            self.stream.set_deadline(rt::monotonic_ns() + 100_000_000);
            let _ = self.stream.write_all(&out);
        }
    }
}

fn map_conn_io(e: io::Error, timeout_ms: i64) -> DbError {
    if e.kind() == io::ErrorKind::TimedOut {
        DbError::new(503, format!("pg: connect timed out after {} ms", timeout_ms))
    } else {
        DbError::new(503, format!("pg: connection failed: {}", e))
    }
}

fn upgrade_tls(
    stream: TaskStream,
    cfg: &PgConfig,
    deadline: i64,
) -> Result<SslStream<TaskStream>, DbError> {
    let mut builder = SslConnector::builder(SslMethod::tls_client())
        .map_err(|e| DbError::new(503, format!("pg: TLS init failed: {}", e)))?;

    match cfg.sslmode {
        SslMode::VerifyCa | SslMode::VerifyFull => {
            builder.set_verify(SslVerifyMode::PEER);
            if let Some(ref ca) = cfg.sslrootcert {
                if ca == "system" {
                    builder
                        .set_default_verify_paths()
                        .map_err(|e| DbError::new(503, format!("pg: TLS CA store failed: {}", e)))?;
                } else {
                    builder.set_ca_file(ca).map_err(|e| {
                        DbError::new(503, format!("pg: TLS sslrootcert '{}' failed: {}", ca, e))
                    })?;
                }
            } else {
                builder
                    .set_default_verify_paths()
                    .map_err(|e| DbError::new(503, format!("pg: TLS CA store failed: {}", e)))?;
            }
        }
        _ => {
            builder.set_verify(SslVerifyMode::NONE);
        }
    }

    if let (Some(ref cert), Some(ref key)) = (&cfg.sslcert, &cfg.sslkey) {
        builder
            .set_certificate_chain_file(cert)
            .map_err(|e| DbError::new(503, format!("pg: TLS sslcert failed: {}", e)))?;
        builder
            .set_private_key_file(key, SslFiletype::PEM)
            .map_err(|e| DbError::new(503, format!("pg: TLS sslkey failed: {}", e)))?;
    }

    let connector = builder.build();
    let mut ssl_cfg = connector
        .configure()
        .map_err(|e| DbError::new(503, format!("pg: TLS configure failed: {}", e)))?;
    ssl_cfg.set_use_server_name_indication(true);
    ssl_cfg.set_verify_hostname(cfg.sslmode == SslMode::VerifyFull);

    stream.set_deadline(deadline);
    match ssl_cfg.connect(&cfg.host, stream) {
        Ok(s) => Ok(s),
        Err(HandshakeError::Failure(mid)) => {
            let vres = mid.ssl().verify_result();
            if vres != X509VerifyResult::OK {
                Err(DbError::new(
                    503,
                    format!(
                        "pg: connection failed: certificate verify failed ({})",
                        vres.error_string()
                    ),
                ))
            } else {
                Err(DbError::new(
                    503,
                    format!("pg: connection failed: TLS handshake failed: {}", mid.error()),
                ))
            }
        }
        Err(HandshakeError::SetupFailure(stack)) => Err(DbError::new(
            503,
            format!("pg: connection failed: TLS setup failed: {}", stack),
        )),
        Err(HandshakeError::WouldBlock(_)) => Err(DbError::new(
            503,
            "pg: connection failed: TLS handshake timed out",
        )),
    }
}

// --- pool -------------------------------------------------------------------

struct PgConn {
    wire: PgWireConn,
    pool: Arc<PgPool>,
    idle_since_ns: i64,
}

struct PoolState {
    idle: Vec<PgConn>,
    open: i32,
    in_use: i32,
    waiting: i32,
    created: i64,
    timeouts: i64,
}

struct PgPool {
    url: String,
    cfg: PgConfig,
    state: rt::TaskMutex<PoolState>,
    waiters: rt::TaskWaitQueue,
    max: i32,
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

fn env_long(name: &str, dflt: i64, lo: i64, hi: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n >= lo && n <= hi)
        .unwrap_or(dflt)
}

fn pool_get(url: &str, cfg: PgConfig) -> Arc<PgPool> {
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

fn pool_acquire(pool: &Arc<PgPool>) -> Result<PgConn, DbError> {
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

fn pool_release(mut c: PgConn) {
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

// --- placeholders and parameters --------------------------------------------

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

// --- executing statements ---------------------------------------------------

struct StmtResult {
    col_oids: Vec<u32>,
    rows: Vec<Vec<Option<Vec<u8>>>>,
    cmd_tag: String,
    cmd_tuples: i64,
}

fn run_stmt(
    c: &mut PgConn,
    sql: &str,
    params: &DbParams<'_>,
    collect_rows: bool,
) -> Result<StmtResult, DbError> {
    let (rewritten, n, used) = scan_sql(sql);
    if n > 0 && params.is_absent() {
        return Err(DbError::new(
            400,
            format!(
                "pg: statement has {} parameters but no parameter shape was passed",
                n
            ),
        ));
    }

    let numbered = (0..n.min(PG_USED_CAP)).any(|i| used[i]);
    let mut param_oids: Vec<u32> = Vec::with_capacity(n);
    let mut param_formats: Vec<i16> = Vec::with_capacity(n);
    let mut param_vals: Vec<Option<Vec<u8>>> = Vec::with_capacity(n);

    for i in 0..n {
        if numbered && i < PG_USED_CAP && !used[i] {
            param_oids.push(TEXTOID);
            param_formats.push(0);
            param_vals.push(None);
            continue;
        }
        match params.get(i) {
            DbParam::Null => {
                param_oids.push(0);
                param_formats.push(0);
                param_vals.push(None);
            }
            DbParam::Bytes(b) => {
                param_oids.push(BYTEAOID);
                param_formats.push(1);
                param_vals.push(Some(b));
            }
            DbParam::Text(s) => {
                param_oids.push(0);
                param_formats.push(0);
                param_vals.push(Some(s.into_bytes()));
            }
            DbParam::Int(v) => {
                param_oids.push(0);
                param_formats.push(0);
                param_vals.push(Some(v.to_string().into_bytes()));
            }
        }
    }

    let mut out = BytesMut::with_capacity(256);
    frontend::parse("", &rewritten, param_oids.iter().copied(), &mut out)
        .map_err(|_| DbError::new(400, "pg: SQL contains NUL byte"))?;
    frontend::bind(
        "",
        "",
        param_formats.iter().copied(),
        param_vals.iter(),
        |val, buf| match val {
            None => Ok(IsNull::Yes),
            Some(bytes) => {
                buf.extend_from_slice(bytes);
                Ok(IsNull::No)
            }
        },
        [0i16],
        &mut out,
    )
    .map_err(|_| DbError::new(400, "pg: failed to encode query parameters"))?;
    frontend::describe(b'P', "", &mut out)
        .map_err(|e| DbError::new(500, format!("pg: describe encode failed: {}", e)))?;
    frontend::execute("", 0, &mut out)
        .map_err(|e| DbError::new(500, format!("pg: execute encode failed: {}", e)))?;
    frontend::sync(&mut out);

    let st_ms = c.pool.statement_timeout_ms;
    let deadline = if st_ms > 0 {
        rt::monotonic_ns() + (st_ms + 10_000).saturating_mul(1_000_000)
    } else {
        0
    };
    c.wire.stream.set_deadline(deadline);

    let map_io = |e: io::Error, wire: &mut PgWireConn| -> DbError {
        wire.broken = true;
        if e.kind() == io::ErrorKind::TimedOut {
            DbError::new(
                504,
                format!("pg: no response from the server within {} ms", st_ms + 10_000),
            )
        } else {
            DbError::new(503, format!("pg: connection lost: {}", e))
        }
    };

    if let Err(e) = c.wire.write_all(&out) {
        return Err(map_io(e, &mut c.wire));
    }

    let max_rows = c.pool.max_rows;
    let mut col_oids: Vec<u32> = Vec::new();
    let mut rows: Vec<Vec<Option<Vec<u8>>>> = Vec::new();
    let mut row_count: i64 = 0;
    let mut rows_overflow = false;
    let mut cmd_tag = String::new();
    let mut cmd_tuples: i64 = 0;
    let mut server_err: Option<DbError> = None;

    loop {
        let msg = match c.wire.next_message() {
            Ok(m) => m,
            Err(e) => return Err(map_io(e, &mut c.wire)),
        };
        match msg {
            Message::ParseComplete
            | Message::BindComplete
            | Message::NoData
            | Message::EmptyQueryResponse
            | Message::ParameterStatus(_)
            | Message::NoticeResponse(_)
            | Message::NotificationResponse(_) => {}
            Message::RowDescription(desc) => {
                col_oids.clear();
                let mut fields = desc.fields();
                while let Ok(Some(f)) = fields.next() {
                    col_oids.push(f.type_oid());
                }
            }
            Message::DataRow(row) => {
                row_count += 1;
                if collect_rows {
                    if row_count > max_rows {
                        rows_overflow = true;
                        rows.clear();
                    } else if !rows_overflow {
                        let buf = row.buffer();
                        let mut cols = Vec::with_capacity(col_oids.len());
                        let mut ranges = row.ranges();
                        while let Ok(Some(range)) = ranges.next() {
                            cols.push(range.map(|r| buf[r].to_vec()));
                        }
                        rows.push(cols);
                    }
                }
            }
            Message::CommandComplete(cc) => {
                if let Ok(tag) = cc.tag() {
                    cmd_tuples = parse_cmd_tuples(tag);
                    cmd_tag = tag.to_string();
                }
            }
            Message::ErrorResponse(err) => {
                if server_err.is_none() {
                    let (sqlstate, msg) = parse_error_body(&err);
                    server_err = Some(DbError::new(
                        map_sqlstate(&sqlstate),
                        format!("pg: {}: {}", sqlstate, msg),
                    ));
                }
            }
            Message::CopyInResponse(_) | Message::CopyOutResponse(_) => {
                c.wire.broken = true;
                return Err(DbError::new(400, "pg: COPY is not supported"));
            }
            Message::ReadyForQuery(rfq) => {
                c.wire.tx_status = rfq.status();
                break;
            }
            _ => {}
        }
    }

    if let Some(err) = server_err {
        return Err(err);
    }
    if rows_overflow {
        return Err(DbError::new(
            413,
            format!(
                "pg: {} rows exceed PG_MAX_ROWS={}; add LIMIT/OFFSET",
                row_count, max_rows
            ),
        ));
    }
    Ok(StmtResult {
        col_oids,
        rows,
        cmd_tag,
        cmd_tuples,
    })
}

fn build_soa(res: &StmtResult, fields_csv: &str) -> i64 {
    let nfields = count_csv_fields(fields_csv);
    let ncols = res.col_oids.len();
    let mut builder = RowsBuilder::new(nfields);
    for row in &res.rows {
        for c in 0..nfields {
            if c >= ncols || c >= row.len() {
                builder.push_null();
                continue;
            }
            let Some(ref raw) = row[c] else {
                builder.push_null();
                continue;
            };
            match res.col_oids[c] {
                INT2OID | INT4OID | INT8OID | OIDOID => {
                    let s = std::str::from_utf8(raw).unwrap_or("");
                    builder.push_int(s.trim().parse::<i64>().unwrap_or(0));
                }
                BOOLOID => {
                    builder.push_int(i64::from(raw.first() == Some(&b't')));
                }
                BYTEAOID => {
                    let decoded = decode_pg_bytea(raw);
                    builder.push_bytes(&decoded);
                }
                _ => {
                    builder.push_text_bytes(raw);
                }
            }
        }
        builder.end_row();
    }
    builder.finish()
}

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
            let empty = DbParams::from_slice(&[]);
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
        let empty = DbParams::from_slice(&[]);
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
                let empty = DbParams::from_slice(&[]);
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
        let empty = DbParams::from_slice(&[]);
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

    #[test]
    fn url_parsing_and_bytea_decoding() {
        let cfg = parse_pg_url(
            "postgresql://ap:s3cret%2Fwith%40odd%3Achars@localhost:15432/ledger?sslmode=verify-full&sslrootcert=/tmp/ca.crt",
        )
        .unwrap();
        assert_eq!(cfg.user, "ap");
        assert_eq!(cfg.password, "s3cret/with@odd:chars");
        assert_eq!(cfg.host, "localhost");
        assert_eq!(cfg.port, 15432);
        assert_eq!(cfg.dbname, "ledger");
        assert_eq!(cfg.sslmode, SslMode::VerifyFull);
        assert_eq!(cfg.sslrootcert.as_deref(), Some("/tmp/ca.crt"));

        assert!(parse_pg_url("mysql://ap@localhost/ledger").is_err());

        assert_eq!(decode_pg_bytea(b"\\x2550444600ff"), b"%PDF\x00\xff");
        assert_eq!(decode_pg_bytea(b"a\\000b\\\\c"), b"a\x00b\\c");
        assert_eq!(parse_cmd_tuples("INSERT 0 1"), 1);
        assert_eq!(parse_cmd_tuples("UPDATE 12"), 12);
        assert_eq!(parse_cmd_tuples("CREATE TABLE"), 0);
    }
}
