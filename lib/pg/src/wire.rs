use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use llm_db::DbError;
use llm_rt_sys as rt;
use llm_rt_sys::net::{TaskStream, TaskTcpStream, TaskUnixStream};
use llm_rt_sys::util::hex_val;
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
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::config::{PgConfig, SslMode};
use crate::pool::PgPool;

static WARNED_IMPLICIT_SSLMODE: AtomicBool = AtomicBool::new(false);
static WARNED_PLAINTEXT_FALLBACK: AtomicBool = AtomicBool::new(false);

// --- wire stream & TLS ------------------------------------------------------

pub(crate) enum PgStream {
    Plain(TaskStream),
    Tls(SslStream<TaskStream>),
}

impl PgStream {
    pub(crate) fn set_deadline(&self, deadline_ns: i64) {
        match self {
            PgStream::Plain(s) => s.set_deadline(deadline_ns),
            PgStream::Tls(ssl) => ssl.get_ref().set_deadline(deadline_ns),
        }
    }

    pub(crate) fn is_open(&self) -> bool {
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

pub(crate) fn parse_error_body(body: &ErrorResponseBody) -> (String, String) {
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

pub(crate) fn decode_pg_bytea(raw: &[u8]) -> Vec<u8> {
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

pub(crate) fn parse_cmd_tuples(tag: &str) -> i64 {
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

pub(crate) struct PgWireConn {
    pub stream: PgStream,
    read_buf: BytesMut,
    pub tx_status: u8, // b'I' idle, b'T' in-tx, b'E' failed-tx
    pub broken: bool,
}

impl PgWireConn {
    pub(crate) fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.stream.write_all(data)?;
        self.stream.flush()
    }

    pub(crate) fn next_message(&mut self) -> io::Result<Message> {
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

    pub(crate) fn connect(cfg: &PgConfig, pool: &PgPool) -> Result<Self, DbError> {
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
        let is_tcp = matches!(base_stream, TaskStream::Tcp(_));
        if is_tcp && !cfg.sslmode_explicit && !WARNED_IMPLICIT_SSLMODE.swap(true, Ordering::Relaxed) {
            eprintln!(
                "warning: pg connecting over TCP without explicit sslmode (defaulting to 'prefer', which allows plaintext fallback and skips certificate verification); set sslmode=verify-full for verified TLS"
            );
        }
        let stream = if is_tcp && cfg.sslmode != SslMode::Disable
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
                    if !WARNED_PLAINTEXT_FALLBACK.swap(true, Ordering::Relaxed) {
                        eprintln!(
                            "warning: pg server declined TLS; falling back to plaintext TCP connection (sslmode={:?})",
                            cfg.sslmode
                        );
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

    pub(crate) fn is_alive(&self) -> bool {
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
    builder
        .set_min_proto_version(Some(openssl::ssl::SslVersion::TLS1_2))
        .map_err(|e| DbError::new(503, format!("pg: TLS min version failed: {}", e)))?;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytea_and_cmd_tuples_decoding() {
        assert_eq!(decode_pg_bytea(b"\\x2550444600ff"), b"%PDF\x00\xff");
        assert_eq!(decode_pg_bytea(b"a\\000b\\\\c"), b"a\x00b\\c");
        assert_eq!(parse_cmd_tuples("INSERT 0 1"), 1);
        assert_eq!(parse_cmd_tuples("UPDATE 12"), 12);
        assert_eq!(parse_cmd_tuples("CREATE TABLE"), 0);
        assert_eq!(parse_cmd_tuples(""), 0);
    }
}
