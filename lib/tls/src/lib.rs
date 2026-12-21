//! Server-side TLS provider (`tls` component) using OpenSSL 3.
//!
//! Exports `LlmTlsOps` to `lib/http` via `llm_tls_register` during
//! `llm_tls_component_init`. Allocates `TlsConfig` and `TlsCtx` in runtime
//! refcounted storage (`RT_TYPE_TLS_CONFIG`, `RT_TYPE_TLS_CTX`).

#[cfg(test)]
extern crate llm_http;

use llm_rt_sys as rt;
use openssl::pkey::PKey;
use openssl::ssl::{
    ErrorCode, Ssl, SslContext, SslContextBuilder, SslMethod, SslStream, SslVersion,
};
use openssl::x509::X509;
use std::ffi::{c_char, c_int, c_long, c_void, CStr};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::ptr::{drop_in_place, null_mut};

#[repr(C)]
pub struct LlmTlsOps {
    pub config_init: extern "C" fn(*const c_char, *const c_char, c_int) -> *mut c_void,
    pub ctx_init: extern "C" fn(*mut c_void, *mut c_int) -> *mut c_void,
    pub handshake_until: extern "C" fn(*mut c_void, c_int, c_long) -> c_int,
    pub read: extern "C" fn(*mut c_void, *mut u8, usize) -> isize,
    pub write: extern "C" fn(*mut c_void, *const u8, usize) -> isize,
}

extern "C" {
    fn llm_tls_register(ops: *const LlmTlsOps);
}

struct TlsConfig {
    ctx: SslContext,
}

struct TlsCtx {
    stream: SslStream<RawFdStream>,
}

/// Non-blocking POSIX socket adapter for `openssl::ssl::SslStream`.
struct RawFdStream(c_int);

impl Read for RawFdStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: `buf` is valid writable storage of `buf.len()` bytes.
        let n = unsafe { libc::recv(self.0, buf.as_mut_ptr() as *mut c_void, buf.len(), 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EAGAIN)
                || err.raw_os_error() == Some(libc::EWOULDBLOCK)
            {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            return Err(err);
        }
        Ok(n as usize)
    }
}

impl Write for RawFdStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        #[cfg(target_os = "linux")]
        let flags = libc::MSG_NOSIGNAL;
        #[cfg(not(target_os = "linux"))]
        let flags = 0;
        // SAFETY: `buf` is readable storage of `buf.len()` bytes.
        let n = unsafe { libc::send(self.0, buf.as_ptr() as *const c_void, buf.len(), flags) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EAGAIN)
                || err.raw_os_error() == Some(libc::EWOULDBLOCK)
            {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            return Err(err);
        }
        Ok(n as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[inline]
fn set_errno(val: c_int) {
    #[cfg(target_os = "linux")]
    // SAFETY: `__errno_location` returns a valid thread-local `errno` pointer on Linux/musl.
    unsafe {
        *libc::__errno_location() = val;
    }
    #[cfg(target_os = "macos")]
    // SAFETY: `__error` returns a valid thread-local `errno` pointer on macOS.
    unsafe {
        *libc::__error() = val;
    }
}

#[no_mangle]
pub extern "C" fn llm_drop_tls_config(s: c_long) {
    if s == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: called only by `llm_drop` when `RT_TYPE_TLS_CONFIG` refcount hits zero.
        unsafe {
            drop_in_place(s as *mut TlsConfig);
        }
    });
}

#[no_mangle]
pub extern "C" fn llm_drop_tls_ctx(s: c_long) {
    if s == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: called only by `llm_drop` when `RT_TYPE_TLS_CTX` refcount hits zero.
        unsafe {
            drop_in_place(s as *mut TlsCtx);
        }
    });
}

extern "C" fn tls_config_init(
    cert_str: *const c_char,
    key_str: *const c_char,
    _enable_legacy: c_int,
) -> *mut c_void {
    rt::guard_val("tls_config_init", null_mut(), || {
        if cert_str.is_null() || key_str.is_null() {
            rt::set_error(400, "tls: missing certificate or private key");
            return null_mut();
        }
        // SAFETY: caller passes valid NUL-terminated C strings.
        let cert_pem = unsafe { CStr::from_ptr(cert_str) }.to_bytes();
        // SAFETY: caller passes valid NUL-terminated C strings.
        let key_pem = unsafe { CStr::from_ptr(key_str) }.to_bytes();

        let certs = match X509::stack_from_pem(cert_pem) {
            Ok(c) if !c.is_empty() => c,
            Ok(_) => {
                rt::set_error(400, "tls: empty certificate PEM");
                return null_mut();
            }
            Err(e) => {
                rt::set_error(400, &format!("tls: invalid certificate PEM: {}", e));
                return null_mut();
            }
        };
        let pkey = match PKey::private_key_from_pem(key_pem) {
            Ok(k) => k,
            Err(e) => {
                rt::set_error(400, &format!("tls: invalid private key PEM: {}", e));
                return null_mut();
            }
        };

        let mut builder = match SslContextBuilder::new(SslMethod::tls_server()) {
            Ok(b) => b,
            Err(e) => {
                rt::set_error(500, &format!("tls: context init failed: {}", e));
                return null_mut();
            }
        };
        if let Err(e) = builder.set_min_proto_version(Some(SslVersion::TLS1_2)) {
            rt::set_error(500, &format!("tls: min version failed: {}", e));
            return null_mut();
        }
        if let Err(e) = builder.set_certificate(&certs[0]) {
            rt::set_error(400, &format!("tls: set_certificate failed: {}", e));
            return null_mut();
        }
        for extra in certs.into_iter().skip(1) {
            if let Err(e) = builder.add_extra_chain_cert(extra) {
                rt::set_error(400, &format!("tls: add chain cert failed: {}", e));
                return null_mut();
            }
        }
        if let Err(e) = builder.set_private_key(&pkey) {
            rt::set_error(400, &format!("tls: set_private_key failed: {}", e));
            return null_mut();
        }
        if let Err(e) = builder.check_private_key() {
            rt::set_error(400, &format!("tls: key does not match certificate: {}", e));
            return null_mut();
        }

        let ptr = rt::rt_alloc(size_of::<TlsConfig>(), rt::RT_TYPE_TLS_CONFIG) as *mut TlsConfig;
        if ptr.is_null() {
            rt::set_error(500, "tls: allocation failed");
            return null_mut();
        }
        // SAFETY: `ptr` is freshly allocated storage of `size_of::<TlsConfig>()` bytes.
        unsafe {
            std::ptr::write(ptr, TlsConfig { ctx: builder.build() });
        }
        rt::clear_error();
        ptr as *mut c_void
    })
}

extern "C" fn tls_ctx_init(config_ptr: *mut c_void, fd_ptr: *mut c_int) -> *mut c_void {
    rt::guard_val("tls_ctx_init", null_mut(), || {
        if config_ptr.is_null() || fd_ptr.is_null() {
            rt::set_error(400, "tls: null config or fd");
            return null_mut();
        }
        // SAFETY: `config_ptr` points to a live `TlsConfig` and `fd_ptr` to an open fd.
        let (cfg, fd) = unsafe { (&*(config_ptr as *const TlsConfig), *fd_ptr) };
        let ssl = match Ssl::new(&cfg.ctx) {
            Ok(s) => s,
            Err(e) => {
                rt::set_error(500, &format!("tls: session init failed: {}", e));
                return null_mut();
            }
        };
        let stream = match SslStream::new(ssl, RawFdStream(fd)) {
            Ok(s) => s,
            Err(e) => {
                rt::set_error(500, &format!("tls: stream init failed: {}", e));
                return null_mut();
            }
        };
        let ptr = rt::rt_alloc(size_of::<TlsCtx>(), rt::RT_TYPE_TLS_CTX) as *mut TlsCtx;
        if ptr.is_null() {
            rt::set_error(500, "tls: allocation failed");
            return null_mut();
        }
        // SAFETY: `ptr` is freshly allocated storage of `size_of::<TlsCtx>()` bytes.
        unsafe {
            std::ptr::write(ptr, TlsCtx { stream });
        }
        ptr as *mut c_void
    })
}

extern "C" fn tls_handshake_until(ctx_ptr: *mut c_void, fd: c_int, deadline_ns: c_long) -> c_int {
    rt::guard_val("tls_handshake_until", -1, || {
        if ctx_ptr.is_null() {
            return -1;
        }
        // SAFETY: caller owns exclusive mutable access to `TlsCtx` during connection setup.
        let ctx = unsafe { &mut *(ctx_ptr as *mut TlsCtx) };
        loop {
            match ctx.stream.accept() {
                Ok(()) => return 0,
                Err(e) => match e.code() {
                    ErrorCode::WANT_READ => {
                        if rt::wait_fd(fd, rt::LLM_WAIT_READ, deadline_ns as i64) <= 0 {
                            return -1;
                        }
                    }
                    ErrorCode::WANT_WRITE => {
                        if rt::wait_fd(fd, rt::LLM_WAIT_WRITE, deadline_ns as i64) <= 0 {
                            return -1;
                        }
                    }
                    _ => {
                        rt::set_error(500, &format!("tls: handshake failed: {}", e));
                        return -1;
                    }
                },
            }
        }
    })
}

extern "C" fn tls_read(ctx_ptr: *mut c_void, buf: *mut u8, len: usize) -> isize {
    rt::guard_val("tls_read", -1, || {
        if ctx_ptr.is_null() || (buf.is_null() && len > 0) {
            set_errno(libc::EINVAL);
            return -1;
        }
        // SAFETY: `ctx_ptr` is a live `TlsCtx`; `buf` has `len` writable bytes.
        let (ctx, out) = unsafe {
            (
                &mut *(ctx_ptr as *mut TlsCtx),
                std::slice::from_raw_parts_mut(buf, len),
            )
        };
        match ctx.stream.ssl_read(out) {
            Ok(n) => n as isize,
            Err(e) => match e.code() {
                ErrorCode::ZERO_RETURN => 0,
                ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => {
                    set_errno(libc::EAGAIN);
                    -1
                }
                _ => {
                    set_errno(libc::ECONNRESET);
                    -1
                }
            },
        }
    })
}

extern "C" fn tls_write(ctx_ptr: *mut c_void, buf: *const u8, len: usize) -> isize {
    rt::guard_val("tls_write", -1, || {
        if ctx_ptr.is_null() || (buf.is_null() && len > 0) {
            set_errno(libc::EINVAL);
            return -1;
        }
        // SAFETY: `ctx_ptr` is a live `TlsCtx`; `buf` has `len` readable bytes.
        let (ctx, inp) = unsafe {
            (
                &mut *(ctx_ptr as *mut TlsCtx),
                std::slice::from_raw_parts(buf, len),
            )
        };
        match ctx.stream.ssl_write(inp) {
            Ok(n) => n as isize,
            Err(e) => match e.code() {
                ErrorCode::WANT_READ | ErrorCode::WANT_WRITE => {
                    set_errno(libc::EAGAIN);
                    -1
                }
                _ => {
                    set_errno(libc::ECONNRESET);
                    -1
                }
            },
        }
    })
}

static G_TLS_OPS: LlmTlsOps = LlmTlsOps {
    config_init: tls_config_init,
    ctx_init: tls_ctx_init,
    handshake_until: tls_handshake_until,
    read: tls_read,
    write: tls_write,
};

#[no_mangle]
pub extern "C" fn llm_tls_component_init() {
    rt::set_builtin_drop(rt::RT_TYPE_TLS_CONFIG, c"tls.config", Some(llm_drop_tls_config));
    rt::set_builtin_drop(rt::RT_TYPE_TLS_CTX, c"tls.ctx", Some(llm_drop_tls_ctx));
    // SAFETY: `G_TLS_OPS` is `'static`.
    unsafe { llm_tls_register(&G_TLS_OPS) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::asn1::Asn1Time;
    use openssl::hash::MessageDigest;
    use openssl::rsa::Rsa;
    use openssl::ssl::{SslConnector, SslVerifyMode};
    use openssl::x509::X509NameBuilder;
    use std::ffi::CString;
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;

    fn test_cert_and_key() -> (CString, CString, X509) {
        let rsa = Rsa::generate(2048).unwrap();
        let pkey = PKey::from_rsa(rsa).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "localhost").unwrap();
        let name = name.build();
        let mut builder = X509::builder().unwrap();
        builder.set_version(2).unwrap();
        builder.set_subject_name(&name).unwrap();
        builder.set_issuer_name(&name).unwrap();
        builder.set_pubkey(&pkey).unwrap();
        let not_before = Asn1Time::days_from_now(0).unwrap();
        let not_after = Asn1Time::days_from_now(30).unwrap();
        builder.set_not_before(&not_before).unwrap();
        builder.set_not_after(&not_after).unwrap();
        builder.sign(&pkey, MessageDigest::sha256()).unwrap();
        let cert = builder.build();
        let cert_pem = CString::new(cert.to_pem().unwrap()).unwrap();
        let key_pem = CString::new(pkey.private_key_to_pem_pkcs8().unwrap()).unwrap();
        (cert_pem, key_pem, cert)
    }

    #[test]
    fn invalid_cert_or_key_sets_error_and_returns_null() {
        let bad = CString::new("not a pem").unwrap();
        let cfg = tls_config_init(bad.as_ptr(), bad.as_ptr(), 0);
        assert!(cfg.is_null());
        assert_eq!(rt::error_code(), 400);
        assert!(rt::error_msg().contains("certificate PEM"), "{}", rt::error_msg());
    }

    #[test]
    fn loopback_tls_handshake_read_and_write() {
        llm_tls_component_init();
        let (cert_c, key_c, _cert) = test_cert_and_key();
        let cfg = tls_config_init(cert_c.as_ptr(), key_c.as_ptr(), 0);
        assert!(!cfg.is_null(), "{}", rt::error_msg());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = std::thread::spawn(move || {
            let mut conn_builder = SslConnector::builder(SslMethod::tls_client()).unwrap();
            conn_builder.set_verify(SslVerifyMode::NONE);
            let connector = conn_builder.build();
            let tcp = TcpStream::connect(addr).unwrap();
            let mut ssl = connector.connect("localhost", tcp).unwrap();
            ssl.write_all(b"ping").unwrap();
            let mut buf = [0u8; 16];
            let n = ssl.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"pong");
        });

        let (server_tcp, _) = listener.accept().unwrap();
        server_tcp.set_nonblocking(true).unwrap();
        let mut fd = server_tcp.as_raw_fd();
        let ctx = tls_ctx_init(cfg, &mut fd as *mut c_int);
        assert!(!ctx.is_null(), "{}", rt::error_msg());

        let deadline = rt::monotonic_ns() + 5_000_000_000;
        assert_eq!(tls_handshake_until(ctx, fd, deadline as c_long), 0);

        let mut buf = [0u8; 16];
        let n = loop {
            let r = tls_read(ctx, buf.as_mut_ptr(), buf.len());
            if r >= 0 {
                break r as usize;
            }
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EAGAIN));
            assert!(rt::wait_fd(fd, rt::LLM_WAIT_READ, deadline) > 0);
        };
        assert_eq!(&buf[..n], b"ping");

        let wn = tls_write(ctx, b"pong".as_ptr(), 4);
        assert_eq!(wn, 4);

        client_handle.join().unwrap();
        rt::drop_value(ctx as i64);
        rt::drop_value(cfg as i64);
    }
}
