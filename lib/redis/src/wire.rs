use bytes::{Buf, BytesMut};
use llm_db::DbError;
use llm_rt_sys as rt;
use llm_rt_sys::net::{TaskStream, TaskTcpStream, TaskUnixStream};
use openssl::ssl::{HandshakeError, SslConnector, SslFiletype, SslMethod, SslStream, SslVerifyMode};
use openssl::x509::X509VerifyResult;
use std::io::{self, Read, Write};
use std::path::Path;

use crate::config::{map_redis_error, RedisConfig, RedisSslMode};
use crate::pool::RedisPool;

const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_ARRAY_ELEMS: usize = 1_000_000;
const MAX_NEST_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RespValue {
    Simple(String),
    Bulk(Vec<u8>),
    Int(i64),
    Array(Vec<RespValue>),
    Null,
}

pub(crate) fn encode_command(args: &[&[u8]]) -> Vec<u8> {
    let cap: usize = 16 + args.iter().map(|a| a.len() + 16).sum::<usize>();
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

fn fill_buf<R: Read>(buf: &mut BytesMut, reader: &mut R) -> Result<(), DbError> {
    let mut tmp = [0u8; 16384];
    let n = reader.read(&mut tmp).map_err(|e| {
        if e.kind() == io::ErrorKind::TimedOut {
            DbError::new(504, format!("redis: command timed out: {}", e))
        } else {
            DbError::new(503, format!("redis: I/O error: {}", e))
        }
    })?;
    if n == 0 {
        return Err(DbError::new(503, "redis: connection closed by server"));
    }
    buf.extend_from_slice(&tmp[..n]);
    Ok(())
}

fn read_line_crlf<R: Read>(buf: &mut BytesMut, reader: &mut R) -> Result<Vec<u8>, DbError> {
    loop {
        if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
            if pos > MAX_LINE_BYTES {
                return Err(DbError::new(502, "redis: protocol line exceeds 64 KiB"));
            }
            let line = buf[..pos].to_vec();
            buf.advance(pos + 2);
            return Ok(line);
        }
        if buf.len() > MAX_LINE_BYTES + 2 {
            return Err(DbError::new(502, "redis: protocol line exceeds 64 KiB"));
        }
        fill_buf(buf, reader)?;
    }
}

fn read_exact_bytes<R: Read>(
    buf: &mut BytesMut,
    reader: &mut R,
    len: usize,
) -> Result<Vec<u8>, DbError> {
    while buf.len() < len {
        fill_buf(buf, reader)?;
    }
    let data = buf[..len].to_vec();
    buf.advance(len);
    Ok(data)
}

fn expect_crlf<R: Read>(buf: &mut BytesMut, reader: &mut R) -> Result<(), DbError> {
    while buf.len() < 2 {
        fill_buf(buf, reader)?;
    }
    if &buf[..2] != b"\r\n" {
        return Err(DbError::new(502, "redis: malformed bulk string terminator"));
    }
    buf.advance(2);
    Ok(())
}

pub(crate) fn read_resp_value<R: Read>(
    buf: &mut BytesMut,
    reader: &mut R,
    max_bulk: usize,
    depth: usize,
) -> Result<RespValue, DbError> {
    if depth > MAX_NEST_DEPTH {
        return Err(DbError::new(502, "redis: response nesting exceeds 32"));
    }
    let line = read_line_crlf(buf, reader)?;
    if line.is_empty() {
        return Err(DbError::new(502, "redis: empty protocol line"));
    }
    let prefix = line[0];
    let payload = &line[1..];
    match prefix {
        b'+' => Ok(RespValue::Simple(
            String::from_utf8_lossy(payload).into_owned(),
        )),
        b'-' => {
            let msg = String::from_utf8_lossy(payload).into_owned();
            Err(DbError::new(map_redis_error(&msg), format!("redis: {}", msg)))
        }
        b':' => {
            let s = std::str::from_utf8(payload)
                .map_err(|_| DbError::new(502, "redis: invalid integer encoding"))?;
            let n = s
                .parse::<i64>()
                .map_err(|_| DbError::new(502, "redis: invalid integer response"))?;
            Ok(RespValue::Int(n))
        }
        b'_' => Ok(RespValue::Null),
        b'#' => match payload {
            b"t" => Ok(RespValue::Int(1)),
            b"f" => Ok(RespValue::Int(0)),
            _ => Err(DbError::new(502, "redis: invalid RESP3 boolean")),
        },
        b',' => Ok(RespValue::Simple(
            String::from_utf8_lossy(payload).into_owned(),
        )),
        b'$' => {
            let s = std::str::from_utf8(payload)
                .map_err(|_| DbError::new(502, "redis: invalid bulk length"))?;
            let len = s
                .parse::<isize>()
                .map_err(|_| DbError::new(502, "redis: invalid bulk length"))?;
            if len < 0 {
                return Ok(RespValue::Null);
            }
            let ulen = len as usize;
            if ulen > max_bulk {
                return Err(DbError::new(
                    413,
                    format!("redis: bulk reply {} bytes exceeds REDIS_MAX_BULK_BYTES={}", ulen, max_bulk),
                ));
            }
            let data = read_exact_bytes(buf, reader, ulen)?;
            expect_crlf(buf, reader)?;
            Ok(RespValue::Bulk(data))
        }
        b'!' => {
            let s = std::str::from_utf8(payload)
                .map_err(|_| DbError::new(502, "redis: invalid blob error length"))?;
            let len = s
                .parse::<usize>()
                .map_err(|_| DbError::new(502, "redis: invalid blob error length"))?;
            let bounded = len.min(MAX_LINE_BYTES);
            let data = read_exact_bytes(buf, reader, bounded)?;
            if len > bounded {
                return Err(DbError::new(502, "redis: oversized blob error"));
            }
            expect_crlf(buf, reader)?;
            let msg = String::from_utf8_lossy(&data).into_owned();
            Err(DbError::new(map_redis_error(&msg), format!("redis: {}", msg)))
        }
        b'=' => {
            let s = std::str::from_utf8(payload)
                .map_err(|_| DbError::new(502, "redis: invalid verbatim string length"))?;
            let len = s
                .parse::<usize>()
                .map_err(|_| DbError::new(502, "redis: invalid verbatim string length"))?;
            if len > max_bulk {
                return Err(DbError::new(413, "redis: verbatim string exceeds max bulk"));
            }
            let data = read_exact_bytes(buf, reader, len)?;
            expect_crlf(buf, reader)?;
            let body = if data.len() >= 4 && data[3] == b':' {
                data[4..].to_vec()
            } else {
                data
            };
            Ok(RespValue::Bulk(body))
        }
        b'*' | b'~' => {
            let s = std::str::from_utf8(payload)
                .map_err(|_| DbError::new(502, "redis: invalid array count"))?;
            let cnt = s
                .parse::<isize>()
                .map_err(|_| DbError::new(502, "redis: invalid array count"))?;
            if cnt < 0 {
                return Ok(RespValue::Null);
            }
            let ucnt = cnt as usize;
            if ucnt > MAX_ARRAY_ELEMS {
                return Err(DbError::new(413, "redis: array count exceeds limit"));
            }
            let mut items = Vec::with_capacity(ucnt.min(1024));
            for _ in 0..ucnt {
                items.push(read_resp_value(buf, reader, max_bulk, depth + 1)?);
            }
            Ok(RespValue::Array(items))
        }
        b'%' => {
            let s = std::str::from_utf8(payload)
                .map_err(|_| DbError::new(502, "redis: invalid map count"))?;
            let pairs = s
                .parse::<usize>()
                .map_err(|_| DbError::new(502, "redis: invalid map count"))?;
            if pairs.saturating_mul(2) > MAX_ARRAY_ELEMS {
                return Err(DbError::new(413, "redis: map size exceeds limit"));
            }
            let mut items = Vec::with_capacity((pairs * 2).min(1024));
            for _ in 0..pairs {
                items.push(read_resp_value(buf, reader, max_bulk, depth + 1)?);
                items.push(read_resp_value(buf, reader, max_bulk, depth + 1)?);
            }
            Ok(RespValue::Array(items))
        }
        other => Err(DbError::new(
            502,
            format!("redis: unexpected RESP prefix 0x{:02x}", other),
        )),
    }
}

pub(crate) enum RedisStream {
    Plain(TaskStream),
    Tls(SslStream<TaskStream>),
}

impl RedisStream {
    pub(crate) fn set_deadline(&self, deadline_ns: i64) {
        match self {
            RedisStream::Plain(s) => s.set_deadline(deadline_ns),
            RedisStream::Tls(ssl) => ssl.get_ref().set_deadline(deadline_ns),
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        match self {
            RedisStream::Plain(s) => s.is_open(),
            RedisStream::Tls(ssl) => ssl.ssl().pending() == 0 && ssl.get_ref().is_open(),
        }
    }
}

impl Read for RedisStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            RedisStream::Plain(s) => s.read(buf),
            RedisStream::Tls(ssl) => ssl.read(buf),
        }
    }
}

impl Write for RedisStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            RedisStream::Plain(s) => s.write(buf),
            RedisStream::Tls(ssl) => ssl.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            RedisStream::Plain(s) => s.flush(),
            RedisStream::Tls(ssl) => ssl.flush(),
        }
    }
}

fn upgrade_tls(
    stream: TaskStream,
    cfg: &RedisConfig,
    deadline: i64,
) -> Result<SslStream<TaskStream>, DbError> {
    let mut builder = SslConnector::builder(SslMethod::tls_client())
        .map_err(|e| DbError::new(503, format!("redis: TLS init failed: {}", e)))?;
    builder
        .set_min_proto_version(Some(openssl::ssl::SslVersion::TLS1_2))
        .map_err(|e| DbError::new(503, format!("redis: TLS min version failed: {}", e)))?;

    match cfg.sslmode {
        RedisSslMode::VerifyCa | RedisSslMode::VerifyFull => {
            builder.set_verify(SslVerifyMode::PEER);
            if let Some(ref ca) = cfg.sslrootcert {
                if ca == "system" {
                    builder
                        .set_default_verify_paths()
                        .map_err(|e| DbError::new(503, format!("redis: TLS CA store failed: {}", e)))?;
                } else {
                    builder.set_ca_file(ca).map_err(|e| {
                        DbError::new(503, format!("redis: TLS sslrootcert '{}' failed: {}", ca, e))
                    })?;
                }
            } else {
                builder
                    .set_default_verify_paths()
                    .map_err(|e| DbError::new(503, format!("redis: TLS CA store failed: {}", e)))?;
            }
        }
        _ => {
            builder.set_verify(SslVerifyMode::NONE);
        }
    }

    if let (Some(ref cert), Some(ref key)) = (&cfg.sslcert, &cfg.sslkey) {
        builder
            .set_certificate_chain_file(cert)
            .map_err(|e| DbError::new(503, format!("redis: TLS sslcert failed: {}", e)))?;
        builder
            .set_private_key_file(key, SslFiletype::PEM)
            .map_err(|e| DbError::new(503, format!("redis: TLS sslkey failed: {}", e)))?;
    }

    let connector = builder.build();
    let mut ssl_cfg = connector
        .configure()
        .map_err(|e| DbError::new(503, format!("redis: TLS configure failed: {}", e)))?;
    ssl_cfg.set_use_server_name_indication(true);
    ssl_cfg.set_verify_hostname(cfg.sslmode == RedisSslMode::VerifyFull);

    stream.set_deadline(deadline);
    match ssl_cfg.connect(&cfg.host, stream) {
        Ok(s) => Ok(s),
        Err(HandshakeError::Failure(mid)) => {
            let vres = mid.ssl().verify_result();
            if vres != X509VerifyResult::OK {
                Err(DbError::new(
                    503,
                    format!(
                        "redis: certificate verify failed ({})",
                        vres.error_string()
                    ),
                ))
            } else {
                Err(DbError::new(
                    503,
                    format!("redis: TLS handshake failed: {}", mid.error()),
                ))
            }
        }
        Err(HandshakeError::SetupFailure(stack)) => Err(DbError::new(
            503,
            format!("redis: TLS setup failed: {}", stack),
        )),
        Err(HandshakeError::WouldBlock(_)) => {
            Err(DbError::new(503, "redis: TLS handshake timed out"))
        }
    }
}

pub(crate) struct RedisWireConn {
    stream: RedisStream,
    read_buf: BytesMut,
    pub broken: bool,
}

impl RedisWireConn {
    pub(crate) fn is_alive(&self) -> bool {
        !self.broken && self.stream.is_open()
    }

    pub(crate) fn command(
        &mut self,
        args: &[&[u8]],
        deadline_ns: i64,
        max_bulk: usize,
    ) -> Result<RespValue, DbError> {
        self.stream.set_deadline(deadline_ns);
        let frame = encode_command(args);
        if let Err(e) = self.stream.write_all(&frame).and_then(|()| self.stream.flush()) {
            self.broken = true;
            if e.kind() == io::ErrorKind::TimedOut {
                return Err(DbError::new(504, format!("redis: write timed out: {}", e)));
            }
            return Err(DbError::new(503, format!("redis: write failed: {}", e)));
        }
        match read_resp_value(&mut self.read_buf, &mut self.stream, max_bulk, 0) {
            Ok(v) => Ok(v),
            Err(e) => {
                if e.code == 503 || e.code == 504 || e.code == 502 {
                    self.broken = true;
                }
                Err(e)
            }
        }
    }

    pub(crate) fn connect(cfg: &RedisConfig, pool: &RedisPool) -> Result<Self, DbError> {
        let timeout_ms = cfg.connect_timeout_ms.unwrap_or(pool.connect_timeout_ms);
        let deadline = rt::monotonic_ns() + timeout_ms.saturating_mul(1_000_000);

        let base_stream = if let Some(ref sock_path) = cfg.unix_path {
            let u = TaskUnixStream::connect(Path::new(sock_path), deadline).map_err(|e| {
                if e.kind() == io::ErrorKind::TimedOut {
                    DbError::new(503, format!("redis: connect timed out after {} ms", timeout_ms))
                } else {
                    DbError::new(503, format!("redis: connection failed: {}", e))
                }
            })?;
            TaskStream::Unix(u)
        } else {
            let addrs = rt::net::resolve_blocking(&cfg.host, cfg.port).map_err(|e| {
                DbError::new(503, format!("redis: cannot resolve host '{}': {}", cfg.host, e))
            })?;
            if addrs.is_empty() {
                return Err(DbError::new(
                    503,
                    format!("redis: cannot resolve host '{}': no addresses", cfg.host),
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
                            format!("redis: connect timed out after {} ms", timeout_ms),
                        ));
                    }
                    return Err(DbError::new(503, format!("redis: connection failed: {}", e)));
                }
            }
        };

        let is_tcp = matches!(base_stream, TaskStream::Tcp(_));
        let stream = if is_tcp && cfg.sslmode != RedisSslMode::Disable {
            RedisStream::Tls(upgrade_tls(base_stream, cfg, deadline)?)
        } else {
            RedisStream::Plain(base_stream)
        };

        let mut conn = RedisWireConn {
            stream,
            read_buf: BytesMut::with_capacity(8192),
            broken: false,
        };

        if !cfg.password.is_empty() {
            if !cfg.username.is_empty() {
                let args: [&[u8]; 3] = [b"AUTH", cfg.username.as_bytes(), cfg.password.as_bytes()];
                match conn.command(&args, deadline, pool.max_bulk_bytes) {
                    Ok(_) => {}
                    Err(e) if cfg.username == "default" && e.code == 400 => {
                        conn.command(&[b"AUTH", cfg.password.as_bytes()], deadline, pool.max_bulk_bytes)?;
                    }
                    Err(e) => return Err(e),
                }
            } else {
                conn.command(&[b"AUTH", cfg.password.as_bytes()], deadline, pool.max_bulk_bytes)?;
            }
        } else if !cfg.username.is_empty() {
            conn.command(&[b"AUTH", cfg.username.as_bytes(), b""], deadline, pool.max_bulk_bytes)?;
        }

        if cfg.db != 0 {
            let db_str = cfg.db.to_string();
            conn.command(&[b"SELECT", db_str.as_bytes()], deadline, pool.max_bulk_bytes)?;
        }

        Ok(conn)
    }
}
