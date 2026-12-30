use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use llm_db::DbError;
use llm_rt_sys as rt;
use llm_rt_sys::net::{TaskStream, TaskTcpStream};
use openssl::hash::MessageDigest;
use openssl::memcmp;
use openssl::pkcs5::pbkdf2_hmac;
use openssl::pkey::PKey;
use openssl::rand::rand_bytes;
use openssl::sha::sha256;
use openssl::sign::Signer;
use openssl::ssl::{HandshakeError, SslConnector, SslFiletype, SslMethod, SslStream, SslVerifyMode};
use openssl::x509::X509VerifyResult;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicI32, Ordering};

use crate::bson::{decode_doc, doc_get, doc_get_bool, doc_get_i64, doc_get_str, encode_doc, BsonDoc, BsonValue};
use crate::config::{map_mongo_code, MongoConfig};
use crate::pool::MongoPool;

const OP_MSG: i32 = 2013;
const MAX_OP_MSG_BYTES: usize = 48 * 1024 * 1024;
static NEXT_REQ_ID: AtomicI32 = AtomicI32::new(1);

pub(crate) enum MongoStream {
    Plain(TaskStream),
    Tls(SslStream<TaskStream>),
}

impl MongoStream {
    pub(crate) fn set_deadline(&self, deadline_ns: i64) {
        match self {
            MongoStream::Plain(s) => s.set_deadline(deadline_ns),
            MongoStream::Tls(ssl) => ssl.get_ref().set_deadline(deadline_ns),
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        match self {
            MongoStream::Plain(s) => s.is_open(),
            MongoStream::Tls(ssl) => ssl.ssl().pending() == 0 && ssl.get_ref().is_open(),
        }
    }
}

impl Read for MongoStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            MongoStream::Plain(s) => s.read(buf),
            MongoStream::Tls(ssl) => ssl.read(buf),
        }
    }
}

impl Write for MongoStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            MongoStream::Plain(s) => s.write(buf),
            MongoStream::Tls(ssl) => ssl.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            MongoStream::Plain(s) => s.flush(),
            MongoStream::Tls(ssl) => ssl.flush(),
        }
    }
}

pub(crate) fn write_op_msg<W: Write>(w: &mut W, req_id: i32, doc: &BsonDoc) -> Result<(), DbError> {
    let body = encode_doc(doc)?;
    let msg_len = 16 + 4 + 1 + body.len();
    if msg_len > MAX_OP_MSG_BYTES {
        return Err(DbError::new(413, "mongodb: OP_MSG exceeds 48 MiB limit"));
    }
    let mut frame = Vec::with_capacity(msg_len);
    frame.extend_from_slice(&(msg_len as i32).to_le_bytes());
    frame.extend_from_slice(&req_id.to_le_bytes());
    frame.extend_from_slice(&0i32.to_le_bytes());
    frame.extend_from_slice(&OP_MSG.to_le_bytes());
    frame.extend_from_slice(&0u32.to_le_bytes()); // flagBits
    frame.push(0x00); // section kind 0
    frame.extend_from_slice(&body);
    w.write_all(&frame).and_then(|()| w.flush()).map_err(|e| {
        if e.kind() == io::ErrorKind::TimedOut {
            DbError::new(504, format!("mongodb: write timed out: {}", e))
        } else {
            DbError::new(503, format!("mongodb: I/O write error: {}", e))
        }
    })
}

pub(crate) fn read_op_msg<R: Read>(r: &mut R, expected_req_id: i32) -> Result<BsonDoc, DbError> {
    let mut hdr = [0u8; 16];
    r.read_exact(&mut hdr).map_err(|e| {
        if e.kind() == io::ErrorKind::TimedOut {
            DbError::new(504, format!("mongodb: read timed out: {}", e))
        } else {
            DbError::new(503, format!("mongodb: I/O read error: {}", e))
        }
    })?;
    let total_len = i32::from_le_bytes(hdr[0..4].try_into().unwrap());
    let _req_id = i32::from_le_bytes(hdr[4..8].try_into().unwrap());
    let response_to = i32::from_le_bytes(hdr[8..12].try_into().unwrap());
    let opcode = i32::from_le_bytes(hdr[12..16].try_into().unwrap());

    if total_len < 22 || (total_len as usize) > MAX_OP_MSG_BYTES {
        return Err(DbError::new(502, "mongodb: invalid OP_MSG frame size"));
    }
    if opcode != OP_MSG {
        return Err(DbError::new(
            502,
            format!("mongodb: unexpected opcode {} (expected OP_MSG 2013)", opcode),
        ));
    }
    if response_to != expected_req_id {
        return Err(DbError::new(
            502,
            format!(
                "mongodb: responseTo {} does not match requestID {}",
                response_to, expected_req_id
            ),
        ));
    }
    let payload_len = (total_len as usize) - 16;
    let mut payload = vec![0u8; payload_len];
    r.read_exact(&mut payload).map_err(|e| {
        if e.kind() == io::ErrorKind::TimedOut {
            DbError::new(504, format!("mongodb: read timed out: {}", e))
        } else {
            DbError::new(503, format!("mongodb: I/O read error: {}", e))
        }
    })?;

    let mut pos = 4usize; // skip flagBits
    while pos < payload.len() {
        let kind = payload[pos];
        pos += 1;
        match kind {
            0x00 => {
                let (doc, _used) = decode_doc(&payload[pos..])?;
                return Ok(doc);
            }
            0x01 => {
                if pos + 4 > payload.len() {
                    return Err(DbError::new(502, "mongodb: truncated section 1"));
                }
                let sec_size = i32::from_le_bytes(payload[pos..pos + 4].try_into().unwrap());
                if sec_size < 4 || pos + (sec_size as usize) > payload.len() {
                    return Err(DbError::new(502, "mongodb: invalid section 1 size"));
                }
                pos += sec_size as usize;
            }
            other => {
                return Err(DbError::new(
                    502,
                    format!("mongodb: unknown OP_MSG section kind {}", other),
                ));
            }
        }
    }
    Err(DbError::new(502, "mongodb: OP_MSG missing body section"))
}

// --- SCRAM-SHA-256 helpers (RFC 7677 / OpenSSL) -----------------------------

pub(crate) fn scram_hmac_sha256(key: &[u8], msg: &[u8]) -> Result<[u8; 32], DbError> {
    let pkey = PKey::hmac(key)
        .map_err(|e| DbError::new(500, format!("mongodb: HMAC key init failed: {}", e)))?;
    let mut signer = Signer::new(MessageDigest::sha256(), &pkey)
        .map_err(|e| DbError::new(500, format!("mongodb: HMAC signer init failed: {}", e)))?;
    signer
        .update(msg)
        .map_err(|e| DbError::new(500, format!("mongodb: HMAC update failed: {}", e)))?;
    let mac = signer
        .sign_to_vec()
        .map_err(|e| DbError::new(500, format!("mongodb: HMAC finalize failed: {}", e)))?;
    let mut out = [0u8; 32];
    if mac.len() != 32 {
        return Err(DbError::new(500, "mongodb: unexpected HMAC digest length"));
    }
    out.copy_from_slice(&mac);
    Ok(out)
}

pub(crate) fn scram_salted_password(
    password: &str,
    salt: &[u8],
    iterations: u32,
) -> Result<[u8; 32], DbError> {
    let mut out = [0u8; 32];
    pbkdf2_hmac(
        password.as_bytes(),
        salt,
        iterations as usize,
        MessageDigest::sha256(),
        &mut out,
    )
    .map_err(|e| DbError::new(500, format!("mongodb: PBKDF2-HMAC-SHA256 failed: {}", e)))?;
    Ok(out)
}

pub(crate) fn scram_client_proof(salted: &[u8; 32], auth_message: &[u8]) -> Result<[u8; 32], DbError> {
    let client_key = scram_hmac_sha256(salted, b"Client Key")?;
    let stored_key = sha256(&client_key);
    let client_sig = scram_hmac_sha256(&stored_key, auth_message)?;
    let mut proof = [0u8; 32];
    for i in 0..32 {
        proof[i] = client_key[i] ^ client_sig[i];
    }
    Ok(proof)
}

pub(crate) fn scram_server_signature(
    salted: &[u8; 32],
    auth_message: &[u8],
) -> Result<[u8; 32], DbError> {
    let server_key = scram_hmac_sha256(salted, b"Server Key")?;
    scram_hmac_sha256(&server_key, auth_message)
}

pub(crate) fn scram_parse_attrs(s: &str) -> HashMap<&str, &str> {
    let mut map = HashMap::new();
    for part in s.split(',') {
        if let Some((k, v)) = part.split_once('=') {
            map.insert(k, v);
        }
    }
    map
}

fn scram_escape_username(u: &str) -> String {
    u.replace('=', "=3D").replace(',', "=2C")
}

fn random_nonce_b64() -> Result<String, DbError> {
    let mut buf = [0u8; 24];
    rand_bytes(&mut buf)
        .map_err(|e| DbError::new(500, format!("mongodb: PRNG error: {}", e)))?;
    Ok(B64.encode(buf))
}

fn upgrade_tls(
    stream: TaskStream,
    cfg: &MongoConfig,
    deadline: i64,
) -> Result<SslStream<TaskStream>, DbError> {
    let mut builder = SslConnector::builder(SslMethod::tls_client())
        .map_err(|e| DbError::new(503, format!("mongodb: TLS init failed: {}", e)))?;
    builder
        .set_min_proto_version(Some(openssl::ssl::SslVersion::TLS1_2))
        .map_err(|e| DbError::new(503, format!("mongodb: TLS min version failed: {}", e)))?;

    if cfg.tls_allow_invalid_certs {
        builder.set_verify(SslVerifyMode::NONE);
    } else {
        builder.set_verify(SslVerifyMode::PEER);
        if let Some(ref ca) = cfg.tls_ca_file {
            builder.set_ca_file(ca).map_err(|e| {
                DbError::new(503, format!("mongodb: TLS CA file '{}' failed: {}", ca, e))
            })?;
        } else {
            builder
                .set_default_verify_paths()
                .map_err(|e| DbError::new(503, format!("mongodb: TLS CA store failed: {}", e)))?;
        }
    }

    if let (Some(ref cert), Some(ref key)) = (&cfg.tls_cert_file, &cfg.tls_key_file) {
        builder
            .set_certificate_chain_file(cert)
            .map_err(|e| DbError::new(503, format!("mongodb: TLS cert failed: {}", e)))?;
        builder
            .set_private_key_file(key, SslFiletype::PEM)
            .map_err(|e| DbError::new(503, format!("mongodb: TLS key failed: {}", e)))?;
    }

    let connector = builder.build();
    let mut ssl_cfg = connector
        .configure()
        .map_err(|e| DbError::new(503, format!("mongodb: TLS configure failed: {}", e)))?;
    ssl_cfg.set_use_server_name_indication(true);
    ssl_cfg.set_verify_hostname(!cfg.tls_allow_invalid_certs);

    stream.set_deadline(deadline);
    match ssl_cfg.connect(&cfg.host, stream) {
        Ok(s) => Ok(s),
        Err(HandshakeError::Failure(mid)) => {
            let vres = mid.ssl().verify_result();
            if vres != X509VerifyResult::OK {
                Err(DbError::new(
                    503,
                    format!(
                        "mongodb: certificate verify failed ({})",
                        vres.error_string()
                    ),
                ))
            } else {
                Err(DbError::new(
                    503,
                    format!("mongodb: TLS handshake failed: {}", mid.error()),
                ))
            }
        }
        Err(HandshakeError::SetupFailure(stack)) => Err(DbError::new(
            503,
            format!("mongodb: TLS setup failed: {}", stack),
        )),
        Err(HandshakeError::WouldBlock(_)) => {
            Err(DbError::new(503, "mongodb: TLS handshake timed out"))
        }
    }
}

pub(crate) fn check_cmd_ok(reply: &BsonDoc) -> Result<(), DbError> {
    let ok = doc_get_i64(reply, "ok").unwrap_or(0);
    if ok != 1 {
        let code = doc_get_i64(reply, "code").unwrap_or(0) as i32;
        let errmsg = doc_get_str(reply, "errmsg").unwrap_or("command failed");
        return Err(DbError::new(
            map_mongo_code(code),
            format!("mongodb: {}: {}", code, errmsg),
        ));
    }
    if let Some(BsonValue::Array(errs)) = doc_get(reply, "writeErrors") {
        if let Some(BsonValue::Document(first)) = errs.first() {
            let code = doc_get_i64(first, "code").unwrap_or(0) as i32;
            let errmsg = doc_get_str(first, "errmsg").unwrap_or("write error");
            return Err(DbError::new(
                map_mongo_code(code),
                format!("mongodb: {}: {}", code, errmsg),
            ));
        }
    }
    Ok(())
}

pub(crate) struct MongoWireConn {
    stream: MongoStream,
    pub broken: bool,
}

impl MongoWireConn {
    pub(crate) fn is_alive(&self) -> bool {
        !self.broken && self.stream.is_open()
    }

    pub(crate) fn run_command(&mut self, doc: &BsonDoc, deadline_ns: i64) -> Result<BsonDoc, DbError> {
        self.stream.set_deadline(deadline_ns);
        let req_id = NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = write_op_msg(&mut self.stream, req_id, doc) {
            self.broken = true;
            return Err(e);
        }
        match read_op_msg(&mut self.stream, req_id) {
            Ok(reply) => Ok(reply),
            Err(e) => {
                self.broken = true;
                Err(e)
            }
        }
    }

    fn scram_auth(&mut self, cfg: &MongoConfig, deadline: i64) -> Result<(), DbError> {
        let client_nonce = random_nonce_b64()?;
        let bare = format!("n={},r={}", scram_escape_username(&cfg.username), client_nonce);
        let client_first = format!("n,,{}", bare);

        let start_cmd: BsonDoc = vec![
            ("saslStart".to_string(), BsonValue::Int32(1)),
            (
                "mechanism".to_string(),
                BsonValue::String("SCRAM-SHA-256".to_string()),
            ),
            (
                "payload".to_string(),
                BsonValue::Binary(0, client_first.as_bytes().to_vec()),
            ),
            ("autoAuthorize".to_string(), BsonValue::Int32(1)),
            ("$db".to_string(), BsonValue::String(cfg.auth_source.clone())),
        ];
        let r1 = self.run_command(&start_cmd, deadline)?;
        check_cmd_ok(&r1)?;
        let conv_id = doc_get(&r1, "conversationId")
            .cloned()
            .unwrap_or(BsonValue::Int32(1));
        let server_first_bytes = match doc_get(&r1, "payload") {
            Some(BsonValue::Binary(_, b)) => b.clone(),
            _ => return Err(DbError::new(401, "mongodb: missing saslStart challenge payload")),
        };
        let server_first = std::str::from_utf8(&server_first_bytes)
            .map_err(|_| DbError::new(401, "mongodb: invalid UTF-8 in SCRAM challenge"))?;
        let attrs = scram_parse_attrs(server_first);
        let srv_nonce = attrs
            .get("r")
            .ok_or_else(|| DbError::new(401, "mongodb: SCRAM challenge missing nonce"))?;
        if !srv_nonce.starts_with(&client_nonce) {
            return Err(DbError::new(401, "mongodb: SCRAM server nonce mismatch"));
        }
        let salt_b64 = attrs
            .get("s")
            .ok_or_else(|| DbError::new(401, "mongodb: SCRAM challenge missing salt"))?;
        let salt = B64
            .decode(salt_b64)
            .map_err(|_| DbError::new(401, "mongodb: invalid SCRAM salt base64"))?;
        let iter_str = attrs
            .get("i")
            .ok_or_else(|| DbError::new(401, "mongodb: SCRAM challenge missing iteration count"))?;
        let iterations: u32 = iter_str
            .parse()
            .map_err(|_| DbError::new(401, "mongodb: invalid SCRAM iteration count"))?;
        if iterations < 4096 {
            return Err(DbError::new(401, "mongodb: SCRAM iteration count below 4096"));
        }

        let salted = scram_salted_password(&cfg.password, &salt, iterations)?;
        let without_proof = format!("c=biws,r={}", srv_nonce);
        let auth_msg = format!("{},{},{}", bare, server_first, without_proof);
        let proof = scram_client_proof(&salted, auth_msg.as_bytes())?;
        let expected_srv_sig = scram_server_signature(&salted, auth_msg.as_bytes())?;
        let client_final = format!("{},p={}", without_proof, B64.encode(proof));

        let cont_cmd: BsonDoc = vec![
            ("saslContinue".to_string(), BsonValue::Int32(1)),
            ("conversationId".to_string(), conv_id.clone()),
            (
                "payload".to_string(),
                BsonValue::Binary(0, client_final.into_bytes()),
            ),
            ("$db".to_string(), BsonValue::String(cfg.auth_source.clone())),
        ];
        let r2 = self.run_command(&cont_cmd, deadline)?;
        check_cmd_ok(&r2)?;

        let server_final_bytes = match doc_get(&r2, "payload") {
            Some(BsonValue::Binary(_, b)) => b.clone(),
            _ => return Err(DbError::new(401, "mongodb: missing saslContinue server payload")),
        };
        let server_final = std::str::from_utf8(&server_final_bytes)
            .map_err(|_| DbError::new(401, "mongodb: invalid UTF-8 in SCRAM verifier"))?;
        let v_attrs = scram_parse_attrs(server_final);
        if let Some(err_attr) = v_attrs.get("e") {
            return Err(DbError::new(
                401,
                format!("mongodb: authentication rejected ({})", err_attr),
            ));
        }
        let srv_v_b64 = v_attrs
            .get("v")
            .ok_or_else(|| DbError::new(401, "mongodb: SCRAM response missing verifier"))?;
        let srv_v = B64
            .decode(srv_v_b64)
            .map_err(|_| DbError::new(401, "mongodb: invalid SCRAM verifier base64"))?;
        if srv_v.len() != expected_srv_sig.len() || !memcmp::eq(&srv_v, &expected_srv_sig) {
            return Err(DbError::new(401, "mongodb: SCRAM server signature verification failed"));
        }

        if doc_get_bool(&r2, "done") == Some(false) {
            let fin_cmd: BsonDoc = vec![
                ("saslContinue".to_string(), BsonValue::Int32(1)),
                ("conversationId".to_string(), conv_id),
                ("payload".to_string(), BsonValue::Binary(0, Vec::new())),
                ("$db".to_string(), BsonValue::String(cfg.auth_source.clone())),
            ];
            let r3 = self.run_command(&fin_cmd, deadline)?;
            check_cmd_ok(&r3)?;
        }
        Ok(())
    }

    pub(crate) fn connect(cfg: &MongoConfig, pool: &MongoPool) -> Result<Self, DbError> {
        let timeout_ms = cfg.connect_timeout_ms.unwrap_or(pool.connect_timeout_ms);
        let deadline = rt::monotonic_ns() + timeout_ms.saturating_mul(1_000_000);

        let addrs = rt::net::resolve_blocking(&cfg.host, cfg.port).map_err(|e| {
            DbError::new(503, format!("mongodb: cannot resolve host '{}': {}", cfg.host, e))
        })?;
        if addrs.is_empty() {
            return Err(DbError::new(
                503,
                format!("mongodb: cannot resolve host '{}': no addresses", cfg.host),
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
        let base_stream = match tcp {
            Some(s) => TaskStream::Tcp(s),
            None => {
                let e = last_err.unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::ConnectionRefused, "connection refused")
                });
                if e.kind() == io::ErrorKind::TimedOut {
                    return Err(DbError::new(
                        503,
                        format!("mongodb: connect timed out after {} ms", timeout_ms),
                    ));
                }
                return Err(DbError::new(503, format!("mongodb: connection failed: {}", e)));
            }
        };

        let stream = if cfg.tls {
            MongoStream::Tls(upgrade_tls(base_stream, cfg, deadline)?)
        } else {
            MongoStream::Plain(base_stream)
        };

        let mut conn = MongoWireConn {
            stream,
            broken: false,
        };

        let hello_cmd: BsonDoc = vec![
            ("hello".to_string(), BsonValue::Int32(1)),
            ("$db".to_string(), BsonValue::String("admin".to_string())),
        ];
        let hello_rep = conn.run_command(&hello_cmd, deadline)?;
        check_cmd_ok(&hello_rep)?;

        if !cfg.username.is_empty() || !cfg.password.is_empty() {
            conn.scram_auth(cfg, deadline)?;
        }

        Ok(conn)
    }
}
