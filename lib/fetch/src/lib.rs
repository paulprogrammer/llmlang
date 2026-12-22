//! Outbound HTTP/1.1 client built on pure-Rust `ureq` + OpenSSL 3, driven
//! through the `core-tasks` non-blocking socket reactor (`rt::net::TaskTcpStream`).
//!
//! Each carrier thread owns a thread-local `ureq::Agent` for connection pooling
//! with zero cross-carrier lock contention. DNS resolution runs on the blocking
//! pool (`rt::blocking`) and socket connect/read/write + TLS handshakes park
//! the calling task on `rt::wait_fd`, so carrier threads never block on network
//! I/O. TLS uses system OpenSSL 3 so FIPS provider enforcement applies
//! transparently.

use llm_rt_sys as rt;
use llm_rt_sys::net::TaskTcpStream;
use openssl::ssl::{HandshakeError, SslConnector, SslMethod, SslStream};
use std::cell::RefCell;
use std::ffi::c_long;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, TcpStream};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use ureq::config::{Config, IpFamily};
use ureq::http::header::{HeaderName, HeaderValue};
use ureq::http::{Method, Request, Uri};
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, LazyBuffers, NextTimeout, ShutdownHandle, Transport,
};
use ureq::{Agent, AsSendBody, Error, SendBody};

#[cfg(test)]
extern crate llm_memory;
#[cfg(test)]
extern crate llm_tasks;

const DEFAULT_MAX_RESPONSE: usize = 64 << 20;
const DEFAULT_TIMEOUT_MS: i64 = 30_000;

fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 0 // 0.0.0.0/8 ("this network" / unspecified)
        || o[0] == 10 // 10.0.0.0/8 (RFC 1918)
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 (CGNAT)
        || o[0] == 127 // 127.0.0.0/8 (loopback)
        || (o[0] == 169 && o[1] == 254) // 169.254.0.0/16 (link-local / cloud metadata)
        || (o[0] == 172 && (16..=31).contains(&o[1])) // 172.16.0.0/12 (RFC 1918)
        || (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2)) // IETF / TEST-NET-1
        || (o[0] == 192 && o[1] == 168) // 192.168.0.0/16 (RFC 1918)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18.0.0/15 (benchmarking)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100) // TEST-NET-2
        || (o[0] == 203 && o[1] == 0 && o[2] == 113) // TEST-NET-3
        || o[0] >= 224 // 224.0.0.0/4 (multicast) & 240.0.0.0/4 (reserved/broadcast)
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_v4(v4);
            }
            if let Some(v4) = v6.to_ipv4() {
                return v6.is_unspecified() || v6.is_loopback() || is_blocked_v4(v4);
            }
            if v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
            {
                return true;
            }
            let s = v6.segments();
            // Site-local fec0::/10, discard 100::/64, doc 2001:db8::/32, benchmark 2001:2::/48, Teredo 2001::/32
            if (s[0] & 0xffc0) == 0xfec0
                || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                || (s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0)
                || (s[0] == 0x2001 && s[1] == 0)
            {
                return true;
            }
            // NAT64 local 64:ff9b:1::/48
            if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001 {
                return true;
            }
            // NAT64 well-known 64:ff9b::/96 -> validate embedded IPv4
            if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0
            {
                let v4 = Ipv4Addr::new(
                    (s[6] >> 8) as u8,
                    s[6] as u8,
                    (s[7] >> 8) as u8,
                    s[7] as u8,
                );
                return is_blocked_v4(v4);
            }
            // 6to4 2002::/16 -> validate embedded IPv4
            if s[0] == 0x2002 {
                let v4 = Ipv4Addr::new(
                    (s[1] >> 8) as u8,
                    s[1] as u8,
                    (s[2] >> 8) as u8,
                    s[2] as u8,
                );
                return is_blocked_v4(v4);
            }
            false
        }
    }
}

fn env_allows_private(host: &str) -> bool {
    if let Ok(v) = std::env::var("LLM_FETCH_ALLOW_PRIVATE_NET") {
        let t = v.trim();
        if t == "1" || t.eq_ignore_ascii_case("true") {
            return true;
        }
    }
    if let Ok(list) = std::env::var("LLM_FETCH_ALLOW_HOSTS") {
        let clean = host.trim_start_matches('[').trim_end_matches(']');
        if !clean.is_empty() {
            for entry in list.split(',') {
                let e = entry.trim().trim_start_matches('[').trim_end_matches(']');
                if !e.is_empty() && e.eq_ignore_ascii_case(clean) {
                    return true;
                }
            }
        }
    }
    false
}

fn check_allowed_ip(ip: IpAddr, host: &str, allow_private: bool) -> Result<(), Error> {
    if !allow_private && !env_allows_private(host) && is_blocked_ip(ip) {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("fetch: blocked private/reserved address {} for host '{}'", ip, host),
        )));
    }
    Ok(())
}

fn timeout_to_deadline(t: NextTimeout) -> Result<i64, Error> {
    if t.after.is_zero() {
        return Err(Error::Timeout(t.reason));
    }
    if t.after.is_not_happening() {
        return Ok(0);
    }
    let dur: Duration = *t.after;
    let ns = dur.as_nanos().min(i64::MAX as u128) as i64;
    Ok(rt::monotonic_ns().saturating_add(ns))
}

#[derive(Debug)]
struct BlockingResolver {
    allow_private: bool,
}

impl Resolver for BlockingResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, Error> {
        let _ = timeout_to_deadline(timeout)?;
        let scheme = uri
            .scheme_str()
            .ok_or_else(|| Error::BadUri("missing URI scheme".to_string()))?;
        let default_port = match scheme {
            "http" => 80u16,
            "https" => 443u16,
            other => {
                return Err(Error::BadUri(format!(
                    "unsupported protocol scheme '{}'",
                    other
                )))
            }
        };
        let authority = uri
            .authority()
            .ok_or_else(|| Error::BadUri("missing URI authority".to_string()))?;
        let port = authority.port_u16().unwrap_or(default_port);
        let addrs = rt::net::resolve_blocking(authority.host(), port).map_err(Error::Io)?;
        let family = config.ip_family();
        let mut out = self.empty();
        for addr in addrs {
            let keep = match family {
                IpFamily::Any => true,
                IpFamily::Ipv4Only => addr.is_ipv4(),
                IpFamily::Ipv6Only => addr.is_ipv6(),
            };
            if keep {
                check_allowed_ip(addr.ip(), authority.host(), self.allow_private)?;
                if out.len() < 16 {
                    out.push(addr);
                }
            }
        }
        if out.is_empty() {
            Err(Error::HostNotFound)
        } else {
            Ok(out)
        }
    }
}

struct TaskShutdown(Arc<TcpStream>);

impl ShutdownHandle for TaskShutdown {
    fn shutdown(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

struct TaskHttpConnector {
    ssl: OnceLock<Result<SslConnector, String>>,
    allow_private: bool,
}

impl TaskHttpConnector {
    fn new(allow_private: bool) -> Self {
        TaskHttpConnector {
            ssl: OnceLock::new(),
            allow_private,
        }
    }

    fn ssl_connector(&self) -> Result<&SslConnector, Error> {
        let res = self.ssl.get_or_init(|| {
            let mut b = SslConnector::builder(SslMethod::tls_client())
                .map_err(|e| format!("TLS init failed: {}", e))?;
            b.set_min_proto_version(Some(openssl::ssl::SslVersion::TLS1_2))
                .map_err(|e| format!("TLS min version failed: {}", e))?;
            b.set_default_verify_paths()
                .map_err(|e| format!("TLS CA store init failed: {}", e))?;
            Ok(b.build())
        });
        res.as_ref().map_err(|e| Error::Io(io::Error::other(e.clone())))
    }
}

impl fmt::Debug for TaskHttpConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskHttpConnector").finish()
    }
}

enum StreamKind {
    Plain(TaskTcpStream),
    Tls(Mutex<SslStream<TaskTcpStream>>),
}

struct TaskHttpTransport {
    stream: StreamKind,
    buffers: LazyBuffers,
    _shutdown: Arc<TaskShutdown>,
}

impl fmt::Debug for TaskHttpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskHttpTransport")
            .field("tls", &self.is_tls())
            .finish()
    }
}

impl Connector<()> for TaskHttpConnector {
    type Out = TaskHttpTransport;

    fn connect(
        &self,
        details: &ConnectionDetails,
        _chained: Option<()>,
    ) -> Result<Option<Self::Out>, Error> {
        let deadline_ns = timeout_to_deadline(details.timeout)?;
        let host = details.uri.host().unwrap_or("");
        for addr in &details.addrs {
            check_allowed_ip(addr.ip(), host, self.allow_private)?;
        }
        let mut last_err: Option<io::Error> = None;
        let mut connected: Option<TaskTcpStream> = None;
        for addr in &details.addrs {
            match TaskTcpStream::connect(*addr, deadline_ns) {
                Ok(s) => {
                    connected = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let tcp = match connected {
            Some(s) => s,
            None => {
                let err = last_err.unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::ConnectionRefused, "connection refused")
                });
                return if err.kind() == io::ErrorKind::TimedOut {
                    Err(Error::Timeout(details.timeout.reason))
                } else {
                    Err(Error::Io(err))
                };
            }
        };

        let shutdown = Arc::new(TaskShutdown(Arc::clone(tcp.tcp_stream())));
        let weak: Weak<dyn ShutdownHandle> = Arc::downgrade(&shutdown) as Weak<dyn ShutdownHandle>;
        (details.register_shutdown)(weak)?;

        let stream = if details.needs_tls() {
            let connector = self.ssl_connector()?;
            let host = details
                .uri
                .host()
                .unwrap_or("")
                .trim_start_matches('[')
                .trim_end_matches(']');
            tcp.set_deadline(deadline_ns);
            match connector.connect(host, tcp) {
                Ok(tls) => StreamKind::Tls(Mutex::new(tls)),
                Err(HandshakeError::Failure(mid)) => {
                    if let Some(ioe) = mid.error().io_error() {
                        if ioe.kind() == io::ErrorKind::TimedOut {
                            return Err(Error::Timeout(details.timeout.reason));
                        }
                    }
                    return Err(Error::Io(io::Error::other(format!(
                        "TLS handshake failed: {}",
                        mid.error()
                    ))));
                }
                Err(HandshakeError::SetupFailure(stack)) => {
                    return Err(Error::Io(io::Error::other(format!(
                        "TLS setup failed: {}",
                        stack
                    ))));
                }
                Err(HandshakeError::WouldBlock(_)) => {
                    return Err(Error::Timeout(details.timeout.reason));
                }
            }
        } else {
            StreamKind::Plain(tcp)
        };

        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );
        Ok(Some(TaskHttpTransport {
            stream,
            buffers,
            _shutdown: shutdown,
        }))
    }
}

impl Transport for TaskHttpTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        let t = timeout.for_write();
        let deadline_ns = timeout_to_deadline(t)?;
        let output = &self.buffers.output()[..amount];
        let res = match &mut self.stream {
            StreamKind::Plain(tcp) => {
                tcp.set_deadline(deadline_ns);
                tcp.write_all(output)
            }
            StreamKind::Tls(mu) => {
                let ssl = mu.get_mut().unwrap_or_else(|e| e.into_inner());
                ssl.get_ref().set_deadline(deadline_ns);
                ssl.write_all(output)
            }
        };
        match res {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Err(Error::Timeout(t.reason)),
            Err(e) => Err(Error::Io(e)),
        }
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        let t = timeout.for_read();
        let deadline_ns = timeout_to_deadline(t)?;
        let input = self.buffers.input_append_buf();
        let res = match &mut self.stream {
            StreamKind::Plain(tcp) => {
                tcp.set_deadline(deadline_ns);
                tcp.read(input)
            }
            StreamKind::Tls(mu) => {
                let ssl = mu.get_mut().unwrap_or_else(|e| e.into_inner());
                ssl.get_ref().set_deadline(deadline_ns);
                ssl.read(input)
            }
        };
        let n = match res {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => return Err(Error::Timeout(t.reason)),
            Err(e) => return Err(Error::Io(e)),
        };
        self.buffers.input_appended(n);
        Ok(n > 0)
    }

    fn is_open(&mut self) -> bool {
        match &mut self.stream {
            StreamKind::Plain(tcp) => tcp.is_open(),
            StreamKind::Tls(mu) => {
                let ssl = mu.get_mut().unwrap_or_else(|e| e.into_inner());
                ssl.get_ref().is_open()
            }
        }
    }

    fn is_tls(&self) -> bool {
        matches!(self.stream, StreamKind::Tls(_))
    }
}

thread_local! {
    static TL_AGENT: RefCell<Option<Agent>> = const { RefCell::new(None) };
    static TL_AGENT_PRIVATE: RefCell<Option<Agent>> = const { RefCell::new(None) };
}

fn build_agent(allow_private: bool) -> Agent {
    let config = Config::builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_idle_connections(32)
        .max_idle_connections_per_host(8)
        .max_idle_age(Duration::from_secs(60))
        .user_agent("llmlang-http-client/1.1")
        .build();
    Agent::with_parts(
        config,
        TaskHttpConnector::new(allow_private),
        BlockingResolver { allow_private },
    )
}

fn carrier_agent(allow_private: bool) -> Agent {
    let cell = if allow_private {
        &TL_AGENT_PRIVATE
    } else {
        &TL_AGENT
    };
    cell.with(|slot| {
        let mut g = slot.borrow_mut();
        if g.is_none() {
            *g = Some(build_agent(allow_private));
        }
        g.as_ref().unwrap().clone()
    })
}

/// Streams a byte range from a file without seeking the shared file descriptor.
struct FileSliceReader<'a> {
    file: &'a File,
    offset: u64,
    remaining: u64,
}

impl Read for FileSliceReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = (buf.len() as u64).min(self.remaining) as usize;
        if want == 0 {
            return Ok(0);
        }
        loop {
            match self.file.read_at(&mut buf[..want], self.offset) {
                Ok(n) => {
                    self.offset += n as u64;
                    self.remaining -= n as u64;
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

fn execute_fetch(rq: &rt::FetchRequest<'_>) -> Result<rt::FetchResponse, String> {
    if rq.url.is_empty() {
        return Err("no url".to_string());
    }
    let method_str = if rq.method.is_empty() { "GET" } else { rq.method };
    let method = Method::from_bytes(method_str.as_bytes()).map_err(|_| "bad method".to_string())?;
    let uri: Uri = rq.url.parse().map_err(|e| format!("bad url: {}", e))?;
    match uri.scheme_str() {
        Some("http") | Some("https") => {}
        Some(other) => return Err(format!("unsupported protocol '{}'", other)),
        None => return Err("url missing scheme".to_string()),
    }

    let mut builder = Request::builder().method(method.clone()).uri(uri);
    let mut has_content_type = false;
    let mut has_content_length = false;
    for h in &rq.headers {
        if let Some((k, v)) = h.split_once(':') {
            let name = k.trim();
            let val = v.trim();
            if name.eq_ignore_ascii_case("content-type") {
                has_content_type = true;
            } else if name.eq_ignore_ascii_case("content-length") {
                has_content_length = true;
            }
            let hn = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("invalid header name '{}'", name))?;
            let hv = HeaderValue::from_str(val)
                .map_err(|_| format!("invalid header value for '{}'", name))?;
            builder = builder.header(hn, hv);
        }
    }

    let timeout_ms = if rq.timeout_ms > 0 {
        rq.timeout_ms
    } else {
        DEFAULT_TIMEOUT_MS
    } as u64;
    let connect_ms = timeout_ms.min(10_000);
    let max_resp = if rq.max_response != 0 {
        rq.max_response
    } else {
        DEFAULT_MAX_RESPONSE
    };

    let agent = carrier_agent(rq.allow_private);
    let mut file_reader: Option<FileSliceReader<'_>> = None;
    if let Some(ref up) = rq.upload {
        if up.len > 0 {
            if !has_content_length {
                builder = builder.header("Content-Length", up.len.to_string());
            }
            file_reader = Some(FileSliceReader {
                file: up.file,
                offset: up.offset,
                remaining: up.len,
            });
        }
    } else if rq.body.is_some() && method == Method::POST && !has_content_type {
        builder = builder.header("Content-Type", "application/x-www-form-urlencoded");
    }

    let send = |body: SendBody<'_>| -> Result<ureq::http::Response<ureq::Body>, String> {
        let req = builder
            .body(body)
            .map_err(|e| format!("failed to build request: {}", e))?;
        let req = agent
            .configure_request(req)
            .timeout_global(Some(Duration::from_millis(timeout_ms)))
            .timeout_connect(Some(Duration::from_millis(connect_ms)))
            .build();
        agent.run(req).map_err(|e| e.to_string())
    };

    let resp = if let Some(ref mut rdr) = file_reader {
        send(SendBody::from_reader(rdr))?
    } else if let Some(mut body) = rq.body {
        send(body.as_body())?
    } else if rq.upload.is_some() || method == Method::POST || method == Method::PUT {
        let mut empty: &[u8] = &[];
        send(empty.as_body())?
    } else {
        send(SendBody::none())?
    };
    let status = resp.status().as_u16() as i64;
    let mut headers_str = String::new();
    for (k, v) in resp.headers() {
        if let Ok(vs) = v.to_str() {
            headers_str.push_str(k.as_str());
            headers_str.push_str(": ");
            headers_str.push_str(vs);
            headers_str.push_str("\r\n");
        }
    }

    let mut data = Vec::new();
    if method != Method::HEAD {
        let mut reader = resp.into_body().into_reader();
        let mut chunk = [0u8; 65536];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if data.len().saturating_add(n) > max_resp {
                        return Err(format!("response exceeds {} bytes", max_resp));
                    }
                    data.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
    } else {
        let _ = resp.into_body().read_to_vec();
    }

    Ok(rt::FetchResponse::new(status, data, headers_str))
}

// --- llmlang-facing clients (`http method url body`, http get/post/fetch) --

fn fetch_text(method: &str, url: &str, body: Option<&[u8]>) -> i64 {
    if url.is_empty() {
        return rt::empty_string();
    }
    let mut rq = rt::FetchRequest::new(method, url);
    rq.body = body;
    let resp = match execute_fetch(&rq) {
        Ok(r) => r,
        Err(e) => {
            if e.contains("blocked private/reserved") {
                rt::set_error(403, &e);
            }
            return rt::empty_string();
        }
    };
    let cut = resp
        .body
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(resp.body.len());
    rt::new_string_bytes(&resp.body[..cut])
}

extern "C" fn fetch_http_client(method_ptr: c_long, url_ptr: c_long, body_ptr: c_long) -> c_long {
    rt::guard("fetch_http_client", 0, || {
        let Some(url) = rt::arg_cstr_string(url_ptr as i64) else {
            return rt::empty_string();
        };
        let method = rt::arg_cstr_string(method_ptr as i64)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_uppercase())
            .unwrap_or_else(|| "GET".to_string());
        let mut body = rt::arg_bytes_vec(body_ptr as i64);
        if method == "GET" && matches!(body.as_deref(), Some([])) {
            body = None;
        }
        fetch_text(&method, &url, body.as_deref())
    }) as c_long
}

#[no_mangle]
pub extern "C" fn http_get(url_ptr: i64) -> i64 {
    rt::guard("http_get", 0, || {
        let Some(url) = rt::arg_cstr_string(url_ptr) else {
            return rt::empty_string();
        };
        fetch_text("GET", &url, None)
    })
}

#[no_mangle]
pub extern "C" fn http_post(url_ptr: i64, body_ptr: i64) -> i64 {
    rt::guard("http_post", 0, || {
        let Some(url) = rt::arg_cstr_string(url_ptr) else {
            return rt::empty_string();
        };
        let body = rt::arg_bytes_vec(body_ptr).unwrap_or_default();
        fetch_text("POST", &url, Some(&body))
    })
}

/// `http fetch method url headers body` -> `"<status>\n<body>"` as a string,
/// or `""` on a transport failure. `headers`: `"Name: value"` lines separated by `\n`.
#[no_mangle]
pub extern "C" fn http_fetch(
    method_ptr: i64,
    url_ptr: i64,
    headers_ptr: i64,
    body_ptr: i64,
) -> i64 {
    rt::guard("http_fetch", 0, || {
        let Some(url) = rt::arg_cstr_string(url_ptr) else {
            return rt::empty_string();
        };
        let method = rt::arg_cstr_string(method_ptr)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "GET".to_string());

        let mut rq = rt::FetchRequest::new(&method, &url);
        if let Some(raw_h) = rt::arg_cstr_string(headers_ptr) {
            for line in raw_h.split('\n') {
                if line.is_empty() || line.contains('\r') {
                    continue;
                }
                rq.headers.push(line.to_string());
                if rq.headers.len() == 32 {
                    break;
                }
            }
        }
        let body_owned = rt::arg_bytes_vec(body_ptr);
        if let Some(ref b) = body_owned {
            if !b.is_empty() || method != "GET" {
                rq.body = Some(b.as_slice());
            }
        }

        let resp = match execute_fetch(&rq) {
            Ok(r) => r,
            Err(e) => {
                if e.contains("blocked private/reserved") {
                    rt::set_error(403, &e);
                }
                return rt::empty_string();
            }
        };
        let mut out = format!("{}\n", resp.status).into_bytes();
        let cut = resp
            .body
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(resp.body.len());
        out.extend_from_slice(&resp.body[..cut]);
        rt::new_string_bytes(&out)
    })
}

/// Component init (`lib/fetch/component.toml`): registers both the Rust
/// `rt::fetch` handler (used by `jose`, `store_gcs`) and the C/OTel HTTP hook.
#[no_mangle]
pub extern "C" fn llm_fetch_component_init() {
    rt::register_fetch_handler(execute_fetch);
    rt::register_http_client(fetch_http_client);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    #[test]
    fn http_get_post_upload_and_size_cap() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut rdr = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                rdr.read_line(&mut req_line).unwrap();
                let mut content_len = 0usize;
                let mut custom = String::new();
                loop {
                    let mut line = String::new();
                    rdr.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("x-custom") {
                            custom = v.trim().to_string();
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    rdr.read_exact(&mut body).unwrap();
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let reply_body = if path == "/big" {
                    vec![b'A'; 1024]
                } else {
                    format!("{}:{}:{}", path, custom, String::from_utf8_lossy(&body)).into_bytes()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Test: first\r\nX-Test: second\r\nConnection: close\r\n\r\n",
                    reply_body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(&reply_body).unwrap();
            }
        });

        // 1. GET with custom header
        let u1 = format!("http://{}/hello", addr);
        let rq = rt::FetchRequest::new("GET", &u1)
            .header("X-Custom", "v1")
            .allow_private(true);
        let resp = execute_fetch(&rq).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"/hello:v1:");
        assert_eq!(resp.header("x-test").as_deref(), Some("second"));

        // 2. POST body
        let u2 = format!("http://{}/echo", addr);
        let rq = rt::FetchRequest::new("POST", &u2)
            .body(b"payload")
            .allow_private(true);
        let resp = execute_fetch(&rq).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"/echo::payload");

        // 3. Streaming file slice upload
        let tmp = std::env::temp_dir().join(format!("llm-fetch-up-{}.bin", std::process::id()));
        std::fs::write(&tmp, b"0123456789abcdef").unwrap();
        let file = File::open(&tmp).unwrap();
        let u3 = format!("http://{}/up", addr);
        let mut rq = rt::FetchRequest::new("PUT", &u3).allow_private(true);
        rq.upload = Some(rt::UploadRange {
            file: &file,
            offset: 4,
            len: 6,
        });
        let resp = execute_fetch(&rq).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"/up::456789");
        let _ = std::fs::remove_file(&tmp);

        // 4. max_response enforcement
        let u4 = format!("http://{}/big", addr);
        let mut rq = rt::FetchRequest::new("GET", &u4).allow_private(true);
        rq.max_response = 256;
        let err = execute_fetch(&rq).unwrap_err();
        assert!(err.contains("exceeds 256 bytes"), "unexpected error: {}", err);

        server.join().unwrap();
    }

    #[test]
    fn http_keepalive_reuses_single_tcp_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let served = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let served_srv = Arc::clone(&served);

        let server = std::thread::spawn(move || {
            while served_srv.load(Ordering::SeqCst) < 4 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let mut rdr = BufReader::new(stream.try_clone().unwrap());
                loop {
                    if served_srv.load(Ordering::SeqCst) >= 4 {
                        break;
                    }
                    let mut req_line = String::new();
                    match rdr.read_line(&mut req_line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    if req_line.trim().is_empty() {
                        break;
                    }
                    let mut content_len = 0usize;
                    loop {
                        let mut line = String::new();
                        match rdr.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        if line == "\r\n" || line == "\n" || line.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; content_len];
                    if content_len > 0 {
                        rdr.read_exact(&mut body).unwrap();
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let reply_body = format!("{}:{}:{}", method, path, String::from_utf8_lossy(&body)).into_bytes();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                        reply_body.len()
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                    if method != "HEAD" {
                        stream.write_all(&reply_body).unwrap();
                    }
                    stream.flush().unwrap();
                    served_srv.fetch_add(1, Ordering::SeqCst);
                }
            }
        });

        let u1 = format!("http://{}/r1", addr);
        let r1 = execute_fetch(&rt::FetchRequest::new("GET", &u1).allow_private(true)).unwrap();
        assert_eq!(r1.status, 200);
        assert_eq!(r1.body, b"GET:/r1:");

        let u2 = format!("http://{}/r2", addr);
        let r2 = execute_fetch(
            &rt::FetchRequest::new("POST", &u2)
                .body(b"hello")
                .allow_private(true),
        )
        .unwrap();
        assert_eq!(r2.status, 200);
        assert_eq!(r2.body, b"POST:/r2:hello");

        let u3 = format!("http://{}/r3", addr);
        let r3 = execute_fetch(&rt::FetchRequest::new("HEAD", &u3).allow_private(true)).unwrap();
        assert_eq!(r3.status, 200);
        assert_eq!(r3.body, b"");

        let u4 = format!("http://{}/r4", addr);
        let r4 = execute_fetch(&rt::FetchRequest::new("GET", &u4).allow_private(true)).unwrap();
        assert_eq!(r4.status, 200);
        assert_eq!(r4.body, b"GET:/r4:");

        server.join().unwrap();
        assert_eq!(accepts.load(Ordering::SeqCst), 1);
        assert_eq!(served.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn ssrf_blocks_private_loopback_and_metadata_ips() {
        use std::net::Ipv6Addr;

        for blocked in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.5.4",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "64:ff9b::a9fe:a9fe", // NAT64 -> 169.254.169.254
            "2002:7f00:0001::1",   // 6to4 -> 127.0.0.1
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_blocked_ip(ip), "expected {} to be blocked", blocked);
        }

        for allowed in ["93.184.216.34", "8.8.8.8", "2606:4700:4700::1111"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_blocked_ip(ip), "expected {} to be allowed", allowed);
        }
        assert!(!is_blocked_ip(IpAddr::V6(
            "64:ff9b::0808:0808".parse::<Ipv6Addr>().unwrap()
        )));

        // End-to-end check: execute_fetch blocks loopback by default, allows with allow_private(true).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut rdr = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                rdr.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
        });

        let url = format!("http://{}/secret", addr);
        let err = execute_fetch(&rt::FetchRequest::new("GET", &url)).unwrap_err();
        assert!(err.contains("blocked private/reserved"), "unexpected err: {}", err);

        let resp = execute_fetch(&rt::FetchRequest::new("GET", &url).allow_private(true)).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"ok");
        srv.join().unwrap();
    }
}
