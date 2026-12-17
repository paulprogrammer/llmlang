//! Outbound HTTP on libcurl's multi-socket interface, driven through the
//! core-tasks reactor.
//!
//! Each request runs its own multi handle: curl reports the sockets and timer
//! it needs (`CURLMOPT_SOCKETFUNCTION` / `CURLMOPT_TIMERFUNCTION`), the calling
//! task parks in `llm_wait_fds` until one is ready, and
//! `curl_multi_socket_action` advances the transfer. A carrier-local share
//! handle keeps the connection cache, DNS cache and TLS sessions, so tasks on
//! the same carrier reuse connections (carriers are threads and tasks are
//! pinned, so a thread-local share needs no locking). Outside a task the same
//! code simply blocks in `poll()`. Name resolution never blocks the carrier:
//! libcurl must be built with an asynchronous resolver (`AsynchDNS`), which
//! `llm_fetch` verifies.

use llm_rt_sys as rt;
use llm_rt_sys::raw::{self, LlmFetch, LlmFetchResult};

#[cfg(test)]
extern crate llm_memory;
use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::io;
use std::sync::Once;

const CURL_GLOBAL_DEFAULT: c_long = 3;
const CURLVERSION_FIRST: c_int = 0;
const CURL_VERSION_ASYNCHDNS: c_int = 1 << 7;

const CURLSHOPT_SHARE: c_int = 1;
const CURL_LOCK_DATA_DNS: c_int = 3;
const CURL_LOCK_DATA_SSL_SESSION: c_int = 4;
const CURL_LOCK_DATA_CONNECT: c_int = 5;

const CURL_POLL_IN: c_int = 1;
const CURL_POLL_OUT: c_int = 2;
const CURL_POLL_REMOVE: c_int = 4;

const CURL_CSELECT_IN: c_int = 0x01;
const CURL_CSELECT_OUT: c_int = 0x02;
const CURL_CSELECT_ERR: c_int = 0x04;

const CURL_SOCKET_TIMEOUT: c_int = -1;
const CURL_READFUNC_ABORT: usize = 0x1000_0000;
const CURLE_OK: c_int = 0;
const CURLE_OPERATION_TIMEDOUT: c_int = 28;
const CURLMSG_DONE: c_int = 1;

const CURLOPT_WRITEDATA: c_int = 10001;
const CURLOPT_URL: c_int = 10002;
const CURLOPT_READDATA: c_int = 10009;
const CURLOPT_POSTFIELDS: c_int = 10015;
const CURLOPT_USERAGENT: c_int = 10018;
const CURLOPT_HTTPHEADER: c_int = 10023;
const CURLOPT_HEADERDATA: c_int = 10029;
const CURLOPT_CUSTOMREQUEST: c_int = 10036;
const CURLOPT_SHARE: c_int = 10100;
const CURLOPT_PROTOCOLS_STR: c_int = 10318;
const CURLOPT_NOBODY: c_int = 44;
const CURLOPT_POST: c_int = 47;
const CURLOPT_HTTPGET: c_int = 80;
const CURLOPT_NOSIGNAL: c_int = 99;
const CURLOPT_TIMEOUT_MS: c_int = 155;
const CURLOPT_CONNECTTIMEOUT_MS: c_int = 156;
const CURLOPT_WRITEFUNCTION: c_int = 20011;
const CURLOPT_READFUNCTION: c_int = 20012;
const CURLOPT_HEADERFUNCTION: c_int = 20079;
const CURLOPT_POSTFIELDSIZE_LARGE: c_int = 30120;

const CURLMOPT_SOCKETFUNCTION: c_int = 20001;
const CURLMOPT_SOCKETDATA: c_int = 10002;
const CURLMOPT_TIMERFUNCTION: c_int = 20004;
const CURLMOPT_TIMERDATA: c_int = 10005;

const CURLINFO_RESPONSE_CODE: c_int = 0x0020_0002;

const MAX_SOCKS: usize = 16;

mod ffi {
    use std::ffi::{c_char, c_int, c_long, c_uint, c_void};

    #[repr(C)]
    pub struct Curl {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct CurlM {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct CurlSh {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct CurlSlist {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct CurlVersionInfoData {
        pub age: c_int,
        pub version: *const c_char,
        pub version_num: c_uint,
        pub host: *const c_char,
        pub features: c_int,
    }

    #[repr(C)]
    pub union CurlMsgData {
        pub whatever: *mut c_void,
        pub result: c_int,
    }

    #[repr(C)]
    pub struct CurlMsg {
        pub msg: c_int,
        pub easy_handle: *mut Curl,
        pub data: CurlMsgData,
    }

    #[cfg(not(any(test, feature = "stubs")))]
    extern "C" {
        pub fn curl_global_init(flags: c_long) -> c_int;
        pub fn curl_version_info(age: c_int) -> *const CurlVersionInfoData;
        pub fn curl_share_init() -> *mut CurlSh;
        pub fn curl_share_setopt(sh: *mut CurlSh, option: c_int, ...) -> c_int;
        pub fn curl_share_cleanup(sh: *mut CurlSh) -> c_int;
        pub fn curl_easy_init() -> *mut Curl;
        pub fn curl_easy_setopt(e: *mut Curl, option: c_int, ...) -> c_int;
        pub fn curl_easy_getinfo(e: *mut Curl, info: c_int, ...) -> c_int;
        pub fn curl_easy_cleanup(e: *mut Curl);
        pub fn curl_easy_strerror(code: c_int) -> *const c_char;
        pub fn curl_multi_init() -> *mut CurlM;
        pub fn curl_multi_setopt(m: *mut CurlM, option: c_int, ...) -> c_int;
        pub fn curl_multi_add_handle(m: *mut CurlM, e: *mut Curl) -> c_int;
        pub fn curl_multi_remove_handle(m: *mut CurlM, e: *mut Curl) -> c_int;
        pub fn curl_multi_socket_action(
            m: *mut CurlM,
            s: c_int,
            ev_bitmask: c_int,
            running_handles: *mut c_int,
        ) -> c_int;
        pub fn curl_multi_info_read(m: *mut CurlM, msgs_in_queue: *mut c_int) -> *mut CurlMsg;
        pub fn curl_multi_cleanup(m: *mut CurlM) -> c_int;
        pub fn curl_slist_append(list: *mut CurlSlist, s: *const c_char) -> *mut CurlSlist;
        pub fn curl_slist_free_all(list: *mut CurlSlist);
    }

    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_global_init(_: c_long) -> c_int { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_version_info(_: c_int) -> *const CurlVersionInfoData { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_share_init() -> *mut CurlSh { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_share_setopt(_: *mut CurlSh, _: c_int, _: c_int) -> c_int { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_share_cleanup(_: *mut CurlSh) -> c_int { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_easy_init() -> *mut Curl { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_easy_setopt<T>(_: *mut Curl, _: c_int, _: T) -> c_int { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_easy_getinfo<T>(_: *mut Curl, _: c_int, _: T) -> c_int { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_easy_cleanup(_: *mut Curl) { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_easy_strerror(_: c_int) -> *const c_char { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_multi_init() -> *mut CurlM { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_multi_setopt<T>(_: *mut CurlM, _: c_int, _: T) -> c_int { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_multi_add_handle(_: *mut CurlM, _: *mut Curl) -> c_int { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_multi_remove_handle(_: *mut CurlM, _: *mut Curl) -> c_int { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_multi_socket_action(_: *mut CurlM, _: c_int, _: c_int, _: *mut c_int) -> c_int { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_multi_info_read(_: *mut CurlM, _: *mut c_int) -> *mut CurlMsg { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_multi_cleanup(_: *mut CurlM) -> c_int { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_slist_append(_: *mut CurlSlist, _: *const c_char) -> *mut CurlSlist { panic!("curl stub") }
    #[cfg(any(test, feature = "stubs"))]
    pub unsafe fn curl_slist_free_all(_: *mut CurlSlist) { panic!("curl stub") }
}

fn ensure_curl_init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        ffi::curl_global_init(CURL_GLOBAL_DEFAULT);
        let v = ffi::curl_version_info(CURLVERSION_FIRST);
        let async_dns = !v.is_null() && ((*v).features & CURL_VERSION_ASYNCHDNS) != 0;
        if !async_dns {
            eprintln!(
                "llmlang runtime: libcurl lacks AsynchDNS; outbound HTTP would block carriers. \
                 Rebuild curl with the threaded resolver or c-ares."
            );
        }
    });
}

struct ShareGuard(*mut ffi::CurlSh);

impl Drop for ShareGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ffi::curl_share_cleanup(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

thread_local! {
    static TL_SHARE: RefCell<Option<ShareGuard>> = const { RefCell::new(None) };
}

fn carrier_share() -> *mut ffi::CurlSh {
    TL_SHARE.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            unsafe {
                let sh = ffi::curl_share_init();
                if !sh.is_null() {
                    ffi::curl_share_setopt(sh, CURLSHOPT_SHARE, CURL_LOCK_DATA_DNS);
                    ffi::curl_share_setopt(sh, CURLSHOPT_SHARE, CURL_LOCK_DATA_SSL_SESSION);
                    ffi::curl_share_setopt(sh, CURLSHOPT_SHARE, CURL_LOCK_DATA_CONNECT);
                }
                *guard = Some(ShareGuard(sh));
            }
        }
        guard.as_ref().map(|g| g.0).unwrap_or(std::ptr::null_mut())
    })
}

struct SockSet {
    fd: [c_int; MAX_SOCKS],
    what: [c_int; MAX_SOCKS],
    n: usize,
    timeout_ms: c_long,
}

impl SockSet {
    fn new() -> Self {
        SockSet {
            fd: [0; MAX_SOCKS],
            what: [0; MAX_SOCKS],
            n: 0,
            timeout_ms: -1,
        }
    }

    fn update(&mut self, s: c_int, what: c_int) {
        for i in 0..self.n {
            if self.fd[i] == s {
                if what == CURL_POLL_REMOVE {
                    self.n -= 1;
                    self.fd[i] = self.fd[self.n];
                    self.what[i] = self.what[self.n];
                } else {
                    self.what[i] = what;
                }
                return;
            }
        }
        if what != CURL_POLL_REMOVE && self.n < MAX_SOCKS {
            self.fd[self.n] = s;
            self.what[self.n] = what;
            self.n += 1;
        }
    }
}

extern "C" fn sock_cb(
    _e: *mut ffi::Curl,
    s: c_int,
    what: c_int,
    userp: *mut c_void,
    _socketp: *mut c_void,
) -> c_int {
    let set = unsafe { &mut *(userp as *mut SockSet) };
    set.update(s, what);
    0
}

extern "C" fn timer_cb(_m: *mut ffi::CurlM, timeout_ms: c_long, userp: *mut c_void) -> c_int {
    let set = unsafe { &mut *(userp as *mut SockSet) };
    set.timeout_ms = timeout_ms;
    0
}

struct Sink {
    data: Vec<u8>,
    max: usize,
    overflow: bool,
}

extern "C" fn write_cb(ptr: *const u8, size: usize, nmemb: usize, userp: *mut c_void) -> usize {
    let s = unsafe { &mut *(userp as *mut Sink) };
    let n = size.saturating_mul(nmemb);
    if s.data.len().saturating_add(n) > s.max {
        s.overflow = true;
        return 0;
    }
    if n > 0 && !ptr.is_null() {
        let slice = unsafe { std::slice::from_raw_parts(ptr, n) };
        s.data.extend_from_slice(slice);
    }
    n
}

struct HeaderSink {
    data: Vec<u8>,
}

extern "C" fn header_cb(ptr: *const u8, size: usize, nmemb: usize, userp: *mut c_void) -> usize {
    let h = unsafe { &mut *(userp as *mut HeaderSink) };
    let n = size.saturating_mul(nmemb);
    if n > 0 && !ptr.is_null() {
        let slice = unsafe { std::slice::from_raw_parts(ptr, n) };
        // A new status line (redirects, 100 Continue) starts a fresh block.
        if n >= 5 && &slice[..5] == b"HTTP/" {
            h.data.clear();
        }
        h.data.extend_from_slice(slice);
    }
    n
}

struct Upload {
    fd: c_int,
    offset: i64,
    remaining: i64,
}

/// Streams an upload body from a file (spooled uploads to GCS).
extern "C" fn read_cb(buf: *mut u8, size: usize, nitems: usize, userp: *mut c_void) -> usize {
    let u = unsafe { &mut *(userp as *mut Upload) };
    let mut want = size.saturating_mul(nitems);
    if u.remaining <= 0 {
        return 0;
    }
    if want > u.remaining as usize {
        want = u.remaining as usize;
    }
    if want == 0 {
        return 0;
    }
    loop {
        let n = unsafe {
            libc::pread(
                u.fd,
                buf as *mut c_void,
                want,
                u.offset as libc::off_t,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::EINTR {
                continue;
            }
            return CURL_READFUNC_ABORT;
        }
        u.offset += n as i64;
        u.remaining -= n as i64;
        return n as usize;
    }
}

fn write_error_buf(buf: &mut [c_char; 256], msg: &str) {
    let bytes = msg.as_bytes();
    let n = bytes.len().min(buf.len() - 1);
    for (i, &b) in bytes[..n].iter().enumerate() {
        buf[i] = b as c_char;
    }
    buf[n] = 0;
}

fn malloc_bytes_cstr(bytes: &[u8]) -> *mut c_char {
    let p = unsafe { libc::malloc(bytes.len() + 1) as *mut u8 };
    if p.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        }
        *p.add(bytes.len()) = 0;
    }
    p as *mut c_char
}

#[no_mangle]
pub extern "C" fn llm_fetch(rq: *const LlmFetch, res: *mut LlmFetchResult) -> c_int {
    rt::guard("llm_fetch", -1, || {
        ensure_curl_init();
        if res.is_null() {
            return -1;
        }
        let res = unsafe {
            std::ptr::write_bytes(res, 0, 1);
            &mut *res
        };
        if rq.is_null() || unsafe { (*rq).url.is_null() } {
            write_error_buf(&mut res.error, "no url");
            return -1;
        }
        let rq = unsafe { &*rq };
        let e = unsafe { ffi::curl_easy_init() };
        let m = unsafe { ffi::curl_multi_init() };
        if e.is_null() || m.is_null() {
            if !e.is_null() {
                unsafe { ffi::curl_easy_cleanup(e) };
            }
            if !m.is_null() {
                unsafe { ffi::curl_multi_cleanup(m) };
            }
            write_error_buf(&mut res.error, "curl init failed");
            return -1;
        }

        let mut sink = Sink {
            data: Vec::new(),
            max: if rq.max_response != 0 {
                rq.max_response
            } else {
                64usize << 20
            },
            overflow: false,
        };
        let mut hs = HeaderSink { data: Vec::new() };
        let mut up = Upload {
            fd: rq.upload_fd,
            offset: rq.upload_offset as i64,
            remaining: rq.upload_len as i64,
        };

        let mut hdrs: *mut ffi::CurlSlist = std::ptr::null_mut();
        if !rq.headers.is_null() && rq.nheaders > 0 {
            for i in 0..(rq.nheaders as usize) {
                let h = unsafe { *rq.headers.add(i) };
                if !h.is_null() {
                    hdrs = unsafe { ffi::curl_slist_append(hdrs, h) };
                }
            }
        }
        // No "Expect: 100-continue" round trip: curl would stall up to 1 s for
        // servers that never send the interim response.
        hdrs = unsafe { ffi::curl_slist_append(hdrs, c"Expect:".as_ptr()) };

        let timeout_ms: c_long = if rq.timeout_ms > 0 {
            rq.timeout_ms
        } else {
            30_000
        };
        let method_cstr = if rq.method.is_null() {
            c"GET"
        } else {
            unsafe { CStr::from_ptr(rq.method) }
        };
        let method_bytes = method_cstr.to_bytes();

        unsafe {
            ffi::curl_easy_setopt(e, CURLOPT_URL, rq.url);
            ffi::curl_easy_setopt(e, CURLOPT_SHARE, carrier_share());
            ffi::curl_easy_setopt(e, CURLOPT_NOSIGNAL, 1 as c_long);
            ffi::curl_easy_setopt(e, CURLOPT_USERAGENT, c"llmlang-http-client/1.1".as_ptr());
            ffi::curl_easy_setopt(e, CURLOPT_TIMEOUT_MS, timeout_ms);
            ffi::curl_easy_setopt(e, CURLOPT_CONNECTTIMEOUT_MS, timeout_ms.min(10_000));
            ffi::curl_easy_setopt(
                e,
                CURLOPT_WRITEFUNCTION,
                write_cb as extern "C" fn(*const u8, usize, usize, *mut c_void) -> usize,
            );
            ffi::curl_easy_setopt(e, CURLOPT_WRITEDATA, &mut sink as *mut Sink as *mut c_void);
            ffi::curl_easy_setopt(
                e,
                CURLOPT_HEADERFUNCTION,
                header_cb as extern "C" fn(*const u8, usize, usize, *mut c_void) -> usize,
            );
            ffi::curl_easy_setopt(
                e,
                CURLOPT_HEADERDATA,
                &mut hs as *mut HeaderSink as *mut c_void,
            );
            ffi::curl_easy_setopt(e, CURLOPT_PROTOCOLS_STR, c"http,https".as_ptr());
            if !hdrs.is_null() {
                ffi::curl_easy_setopt(e, CURLOPT_HTTPHEADER, hdrs);
            }

            let has_body = if rq.upload_fd >= 0 {
                true
            } else {
                !rq.body.is_null()
            };
            if method_bytes == b"GET" && !has_body {
                ffi::curl_easy_setopt(e, CURLOPT_HTTPGET, 1 as c_long);
            } else if method_bytes == b"HEAD" {
                ffi::curl_easy_setopt(e, CURLOPT_NOBODY, 1 as c_long);
            } else {
                if method_bytes != b"POST" {
                    ffi::curl_easy_setopt(e, CURLOPT_CUSTOMREQUEST, method_cstr.as_ptr());
                }
                if rq.upload_fd >= 0 {
                    ffi::curl_easy_setopt(e, CURLOPT_POST, 1 as c_long);
                    ffi::curl_easy_setopt(
                        e,
                        CURLOPT_READFUNCTION,
                        read_cb as extern "C" fn(*mut u8, usize, usize, *mut c_void) -> usize,
                    );
                    ffi::curl_easy_setopt(
                        e,
                        CURLOPT_READDATA,
                        &mut up as *mut Upload as *mut c_void,
                    );
                    ffi::curl_easy_setopt(e, CURLOPT_POSTFIELDSIZE_LARGE, rq.upload_len as i64);
                } else {
                    ffi::curl_easy_setopt(e, CURLOPT_POST, 1 as c_long);
                    let body_ptr = if rq.body.is_null() {
                        c"".as_ptr()
                    } else {
                        rq.body as *const c_char
                    };
                    let body_len = if rq.body.is_null() { 0i64 } else { rq.body_len as i64 };
                    ffi::curl_easy_setopt(e, CURLOPT_POSTFIELDS, body_ptr);
                    ffi::curl_easy_setopt(e, CURLOPT_POSTFIELDSIZE_LARGE, body_len);
                }
            }
        }

        let mut set = SockSet::new();
        unsafe {
            ffi::curl_multi_setopt(
                m,
                CURLMOPT_SOCKETFUNCTION,
                sock_cb as extern "C" fn(*mut ffi::Curl, c_int, c_int, *mut c_void, *mut c_void) -> c_int,
            );
            ffi::curl_multi_setopt(m, CURLMOPT_SOCKETDATA, &mut set as *mut SockSet as *mut c_void);
            ffi::curl_multi_setopt(
                m,
                CURLMOPT_TIMERFUNCTION,
                timer_cb as extern "C" fn(*mut ffi::CurlM, c_long, *mut c_void) -> c_int,
            );
            ffi::curl_multi_setopt(m, CURLMOPT_TIMERDATA, &mut set as *mut SockSet as *mut c_void);
            ffi::curl_multi_add_handle(m, e);
        }

        let mut running: c_int = 0;
        unsafe { ffi::curl_multi_socket_action(m, CURL_SOCKET_TIMEOUT, 0, &mut running) };
        let hard_deadline =
            unsafe { raw::llm_monotonic_ns() } + (timeout_ms + 5000).saturating_mul(1_000_000);
        let mut result: c_int = CURLE_OK;
        let mut finished = false;

        let drain_info = |m: *mut ffi::CurlM, result: &mut c_int, finished: &mut bool| {
            let mut left: c_int = 0;
            loop {
                let msg = unsafe { ffi::curl_multi_info_read(m, &mut left) };
                if msg.is_null() {
                    break;
                }
                unsafe {
                    if (*msg).msg == CURLMSG_DONE {
                        *result = (*msg).data.result;
                        *finished = true;
                    }
                }
            }
        };

        while !finished {
            drain_info(m, &mut result, &mut finished);
            if finished || running == 0 {
                break;
            }
            if unsafe { raw::llm_monotonic_ns() } > hard_deadline {
                result = CURLE_OPERATION_TIMEDOUT;
                break;
            }
            let mut pfds = [libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            }; MAX_SOCKS];
            let n = set.n;
            for i in 0..n {
                pfds[i].fd = set.fd[i];
                let mut ev: i16 = 0;
                if (set.what[i] & CURL_POLL_IN) != 0 {
                    ev |= libc::POLLIN;
                }
                if (set.what[i] & CURL_POLL_OUT) != 0 {
                    ev |= libc::POLLOUT;
                }
                pfds[i].events = ev;
                pfds[i].revents = 0;
            }
            let wait_ms = if set.timeout_ms >= 0 {
                set.timeout_ms.min(1000)
            } else {
                1000
            };
            let r = if n > 0 {
                let deadline = unsafe { raw::llm_monotonic_ns() } + wait_ms * 1_000_000;
                unsafe { raw::llm_wait_fds(pfds.as_mut_ptr(), n as c_int, deadline) }
            } else {
                let sleep_ns = if wait_ms > 0 {
                    wait_ms * 1_000_000
                } else {
                    100_000
                };
                unsafe { raw::llm_task_sleep_ns(sleep_ns) };
                0
            };
            if r > 0 {
                for pfd in &pfds[..n] {
                    if pfd.revents == 0 {
                        continue;
                    }
                    let mut ev = 0;
                    if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
                        ev |= CURL_CSELECT_IN;
                    }
                    if (pfd.revents & libc::POLLOUT) != 0 {
                        ev |= CURL_CSELECT_OUT;
                    }
                    if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                        ev |= CURL_CSELECT_ERR;
                    }
                    unsafe { ffi::curl_multi_socket_action(m, pfd.fd, ev, &mut running) };
                }
            } else {
                set.timeout_ms = -1;
                unsafe { ffi::curl_multi_socket_action(m, CURL_SOCKET_TIMEOUT, 0, &mut running) };
            }
        }
        if !finished {
            drain_info(m, &mut result, &mut finished);
        }

        let mut status: c_long = 0;
        unsafe {
            ffi::curl_easy_getinfo(e, CURLINFO_RESPONSE_CODE, &mut status as *mut c_long);
            ffi::curl_multi_remove_handle(m, e);
            ffi::curl_easy_cleanup(e);
            ffi::curl_multi_cleanup(m);
            ffi::curl_slist_free_all(hdrs);
        }

        if result != CURLE_OK || !finished {
            if sink.overflow {
                write_error_buf(&mut res.error, &format!("response exceeds {} bytes", sink.max));
            } else {
                let code = if result != CURLE_OK {
                    result
                } else {
                    CURLE_OPERATION_TIMEDOUT
                };
                let p = unsafe { ffi::curl_easy_strerror(code) };
                let msg = if p.is_null() {
                    "curl error"
                } else {
                    unsafe { CStr::from_ptr(p) }.to_str().unwrap_or("curl error")
                };
                write_error_buf(&mut res.error, msg);
            }
            res.status = 0;
            return -1;
        }
        res.status = status;
        res.body = llm_bytes::llm_bytes_from(sink.data.as_ptr() as *const c_void, sink.data.len());
        res.headers = malloc_bytes_cstr(&hs.data);
        0
    }) as c_int
}

fn find_header<'a>(headers: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    if name.is_empty() {
        return None;
    }
    let mut found = None;
    let mut rest = headers;
    while !rest.is_empty() {
        let (line, next) = match rest.windows(2).position(|w| w == b"\r\n") {
            Some(pos) => (&rest[..pos], &rest[pos + 2..]),
            None => (rest, &[][..]),
        };
        if line.len() > name.len()
            && line[..name.len()].eq_ignore_ascii_case(name)
            && line[name.len()] == b':'
        {
            let mut v = &line[name.len() + 1..];
            while let Some(&b) = v.first() {
                if b == b' ' || b == b'\t' {
                    v = &v[1..];
                } else {
                    break;
                }
            }
            while let Some(&b) = v.last() {
                if b == b' ' || b == b'\t' {
                    v = &v[..v.len() - 1];
                } else {
                    break;
                }
            }
            found = Some(v);
        }
        rest = next;
    }
    found
}

#[no_mangle]
pub extern "C" fn llm_fetch_header(res: *const LlmFetchResult, name: *const c_char) -> *mut c_char {
    if res.is_null() || name.is_null() {
        return std::ptr::null_mut();
    }
    let headers_ptr = unsafe { (*res).headers };
    if headers_ptr.is_null() {
        return std::ptr::null_mut();
    }
    let headers = unsafe { CStr::from_ptr(headers_ptr) }.to_bytes();
    let name_bytes = unsafe { CStr::from_ptr(name) }.to_bytes();
    match find_header(headers, name_bytes) {
        Some(v) => malloc_bytes_cstr(v),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn llm_fetch_free(res: *mut LlmFetchResult) {
    if res.is_null() {
        return;
    }
    unsafe {
        if !(*res).body.is_null() {
            rt::drop_value((*res).body as i64);
            (*res).body = std::ptr::null_mut();
        }
        if !(*res).headers.is_null() {
            libc::free((*res).headers as *mut c_void);
            (*res).headers = std::ptr::null_mut();
        }
    }
}

// --- llmlang-facing clients (`http method url body`, http get/post) -------

fn fetch_text(method: *const c_char, url: *const c_char, body: *const c_char) -> i64 {
    if url.is_null() {
        return rt::new_string("");
    }
    let (body_ptr, body_len) = if body.is_null() {
        (std::ptr::null(), 0)
    } else {
        let s = unsafe { CStr::from_ptr(body) }.to_bytes();
        (s.as_ptr(), s.len())
    };
    let rq = LlmFetch {
        method,
        url,
        headers: std::ptr::null(),
        nheaders: 0,
        body: body_ptr,
        body_len,
        upload_fd: -1,
        upload_offset: 0,
        upload_len: 0,
        timeout_ms: 0,
        max_response: 0,
    };
    let mut res = LlmFetchResult {
        status: 0,
        body: std::ptr::null_mut(),
        headers: std::ptr::null_mut(),
        error: [0; 256],
    };
    if llm_fetch(&rq, &mut res) != 0 {
        return rt::new_string("");
    }
    let out = if res.body.is_null() {
        rt::new_string("")
    } else {
        let data = unsafe { llm_bytes::bytes_data_mut(res.body) as *const c_char };
        unsafe { raw::llm_rt_strdup(data) as i64 }
    };
    llm_fetch_free(&mut res);
    out
}

extern "C" fn fetch_http_client(method_ptr: c_long, url_ptr: c_long, body_ptr: c_long) -> c_long {
    rt::guard("fetch_http_client", 0, || {
        let method_raw = if rt::maybe_ptr(method_ptr as i64) {
            unsafe { CStr::from_ptr(method_ptr as *const c_char) }.to_bytes()
        } else {
            b"GET"
        };
        let url = if rt::maybe_ptr(url_ptr as i64) {
            url_ptr as *const c_char
        } else {
            std::ptr::null()
        };
        let mut body = if rt::maybe_ptr(body_ptr as i64) {
            body_ptr as *const c_char
        } else {
            std::ptr::null()
        };
        if method_raw.eq_ignore_ascii_case(b"GET")
            && !body.is_null()
            && unsafe { *body == 0 }
        {
            body = std::ptr::null();
        }
        let mut upper = [0u8; 16];
        let n = method_raw.len().min(upper.len() - 1);
        for (i, &b) in method_raw[..n].iter().enumerate() {
            upper[i] = b.to_ascii_uppercase();
        }
        upper[n] = 0;
        fetch_text(upper.as_ptr() as *const c_char, url, body)
    }) as c_long
}

#[no_mangle]
pub extern "C" fn http_get(url_ptr: i64) -> i64 {
    rt::guard("http_get", 0, || {
        let url = if rt::maybe_ptr(url_ptr) {
            url_ptr as *const c_char
        } else {
            std::ptr::null()
        };
        fetch_text(c"GET".as_ptr(), url, std::ptr::null())
    })
}

#[no_mangle]
pub extern "C" fn http_post(url_ptr: i64, body_ptr: i64) -> i64 {
    rt::guard("http_post", 0, || {
        let url = if rt::maybe_ptr(url_ptr) {
            url_ptr as *const c_char
        } else {
            std::ptr::null()
        };
        let body = if rt::maybe_ptr(body_ptr) {
            body_ptr as *const c_char
        } else {
            c"".as_ptr()
        };
        fetch_text(c"POST".as_ptr(), url, body)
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
        let method = if rt::maybe_ptr(method_ptr) {
            method_ptr as *const c_char
        } else {
            c"GET".as_ptr()
        };
        let url = if rt::maybe_ptr(url_ptr) {
            url_ptr as *const c_char
        } else {
            return rt::new_string("");
        };

        let mut hdr_cstrs: Vec<CString> = Vec::new();
        if rt::maybe_ptr(headers_ptr) {
            let raw_h = unsafe { CStr::from_ptr(headers_ptr as *const c_char) }.to_bytes();
            for line in raw_h.split(|&b| b == b'\n') {
                if line.is_empty() || line.contains(&b'\r') {
                    continue;
                }
                if let Ok(c) = CString::new(line) {
                    hdr_cstrs.push(c);
                    if hdr_cstrs.len() == 32 {
                        break;
                    }
                }
            }
        }
        let hdr_ptrs: Vec<*const c_char> = hdr_cstrs.iter().map(|c| c.as_ptr()).collect();

        let method_bytes = unsafe { CStr::from_ptr(method) }.to_bytes();
        let (body, body_len) = if rt::maybe_ptr(body_ptr) {
            let mut bd: *const u8 = std::ptr::null();
            let mut bl: usize = 0;
            if llm_bytes::llm_bytes_view(body_ptr as c_long, &mut bd, &mut bl) != 0
                && (bl > 0 || method_bytes != b"GET")
            {
                (bd, bl)
            } else {
                (std::ptr::null(), 0)
            }
        } else {
            (std::ptr::null(), 0)
        };

        let rq = LlmFetch {
            method,
            url,
            headers: if hdr_ptrs.is_empty() {
                std::ptr::null()
            } else {
                hdr_ptrs.as_ptr()
            },
            nheaders: hdr_ptrs.len() as c_int,
            body,
            body_len,
            upload_fd: -1,
            upload_offset: 0,
            upload_len: 0,
            timeout_ms: 0,
            max_response: 0,
        };
        let mut res = LlmFetchResult {
            status: 0,
            body: std::ptr::null_mut(),
            headers: std::ptr::null_mut(),
            error: [0; 256],
        };
        if llm_fetch(&rq, &mut res) != 0 {
            return rt::new_string("");
        }
        let body_bytes = if res.body.is_null() {
            &[][..]
        } else {
            let p = unsafe { llm_bytes::bytes_data_mut(res.body) as *const c_char };
            unsafe { CStr::from_ptr(p) }.to_bytes()
        };
        let prefix = format!("{}\n", res.status);
        let total = prefix.len() + body_bytes.len();
        let out = unsafe { raw::llm_rt_alloc(total + 1, rt::RT_TYPE_STRING) as *mut u8 };
        if !out.is_null() {
            unsafe {
                std::ptr::copy_nonoverlapping(prefix.as_ptr(), out, prefix.len());
                if !body_bytes.is_empty() {
                    std::ptr::copy_nonoverlapping(
                        body_bytes.as_ptr(),
                        out.add(prefix.len()),
                        body_bytes.len(),
                    );
                }
                *out.add(total) = 0;
            }
        }
        llm_fetch_free(&mut res);
        out as i64
    })
}

/// Component init (`lib/fetch/component.toml`): the core's otel export sends
/// through this hook.
#[no_mangle]
pub extern "C" fn llm_fetch_component_init() {
    unsafe {
        raw::llm_http_client_hook = Some(fetch_http_client);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_lookup_case_insensitive_last_wins() {
        let raw = b"HTTP/1.1 200 OK\r\nX-Test:  first \t\r\nContent-Type: application/json\r\nx-test: second\r\n";
        assert_eq!(find_header(raw, b"x-test"), Some(&b"second"[..]));
        assert_eq!(
            find_header(raw, b"CONTENT-TYPE"),
            Some(&b"application/json"[..])
        );
        assert_eq!(find_header(raw, b"Missing"), None);
    }

    #[test]
    fn sock_set_add_update_remove() {
        let mut s = SockSet::new();
        s.update(10, CURL_POLL_IN);
        s.update(11, CURL_POLL_OUT);
        s.update(10, CURL_POLL_IN | CURL_POLL_OUT);
        assert_eq!(s.n, 2);
        assert_eq!(s.what[0], CURL_POLL_IN | CURL_POLL_OUT);
        s.update(10, CURL_POLL_REMOVE);
        assert_eq!(s.n, 1);
        assert_eq!(s.fd[0], 11);
        s.update(11, CURL_POLL_REMOVE);
        assert_eq!(s.n, 0);
    }
}
