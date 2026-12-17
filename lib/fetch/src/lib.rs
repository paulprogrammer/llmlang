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
use llm_rt_sys::raw::{LlmFetch, LlmFetchResult};

#[cfg(test)]
extern crate llm_memory;
use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::fs::File;
use std::io;
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;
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

/// Encapsulated RAII wrappers over libcurl's easy/multi/share/slist APIs.
#[cfg_attr(any(test, feature = "stubs"), allow(unused_unsafe))]
mod curl {
    use super::*;
    use std::ffi::c_uint;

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
    struct RawCurlSlist {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct CurlVersionInfoData {
        age: c_int,
        version: *const c_char,
        version_num: c_uint,
        host: *const c_char,
        features: c_int,
    }

    #[repr(C)]
    union CurlMsgData {
        whatever: *mut c_void,
        result: c_int,
    }

    #[repr(C)]
    struct CurlMsg {
        msg: c_int,
        easy_handle: *mut Curl,
        data: CurlMsgData,
    }

    #[cfg(not(any(test, feature = "stubs")))]
    extern "C" {
        fn curl_global_init(flags: c_long) -> c_int;
        fn curl_version_info(age: c_int) -> *const CurlVersionInfoData;
        fn curl_share_init() -> *mut CurlSh;
        fn curl_share_setopt(sh: *mut CurlSh, option: c_int, ...) -> c_int;
        fn curl_share_cleanup(sh: *mut CurlSh) -> c_int;
        fn curl_easy_init() -> *mut Curl;
        fn curl_easy_setopt(e: *mut Curl, option: c_int, ...) -> c_int;
        fn curl_easy_getinfo(e: *mut Curl, info: c_int, ...) -> c_int;
        fn curl_easy_cleanup(e: *mut Curl);
        fn curl_easy_strerror(code: c_int) -> *const c_char;
        fn curl_multi_init() -> *mut CurlM;
        fn curl_multi_setopt(m: *mut CurlM, option: c_int, ...) -> c_int;
        fn curl_multi_add_handle(m: *mut CurlM, e: *mut Curl) -> c_int;
        fn curl_multi_remove_handle(m: *mut CurlM, e: *mut Curl) -> c_int;
        fn curl_multi_socket_action(
            m: *mut CurlM,
            s: c_int,
            ev_bitmask: c_int,
            running_handles: *mut c_int,
        ) -> c_int;
        fn curl_multi_info_read(m: *mut CurlM, msgs_in_queue: *mut c_int) -> *mut CurlMsg;
        fn curl_multi_cleanup(m: *mut CurlM) -> c_int;
        fn curl_slist_append(list: *mut RawCurlSlist, s: *const c_char) -> *mut RawCurlSlist;
        fn curl_slist_free_all(list: *mut RawCurlSlist);
    }

    #[cfg(any(test, feature = "stubs"))]
    mod stubs {
        use super::*;
        pub fn curl_global_init(_: c_long) -> c_int { panic!("curl stub") }
        pub fn curl_version_info(_: c_int) -> *const CurlVersionInfoData { panic!("curl stub") }
        pub fn curl_share_init() -> *mut CurlSh { panic!("curl stub") }
        pub fn curl_share_setopt(_: *mut CurlSh, _: c_int, _: c_int) -> c_int { panic!("curl stub") }
        pub fn curl_share_cleanup(_: *mut CurlSh) -> c_int { panic!("curl stub") }
        pub fn curl_easy_init() -> *mut Curl { panic!("curl stub") }
        pub fn curl_easy_setopt<T>(_: *mut Curl, _: c_int, _: T) -> c_int { panic!("curl stub") }
        pub fn curl_easy_getinfo<T>(_: *mut Curl, _: c_int, _: T) -> c_int { panic!("curl stub") }
        pub fn curl_easy_cleanup(_: *mut Curl) { panic!("curl stub") }
        pub fn curl_easy_strerror(_: c_int) -> *const c_char { panic!("curl stub") }
        pub fn curl_multi_init() -> *mut CurlM { panic!("curl stub") }
        pub fn curl_multi_setopt<T>(_: *mut CurlM, _: c_int, _: T) -> c_int { panic!("curl stub") }
        pub fn curl_multi_add_handle(_: *mut CurlM, _: *mut Curl) -> c_int { panic!("curl stub") }
        pub fn curl_multi_remove_handle(_: *mut CurlM, _: *mut Curl) -> c_int { panic!("curl stub") }
        pub fn curl_multi_socket_action(_: *mut CurlM, _: c_int, _: c_int, _: *mut c_int) -> c_int { panic!("curl stub") }
        pub fn curl_multi_info_read(_: *mut CurlM, _: *mut c_int) -> *mut CurlMsg { panic!("curl stub") }
        pub fn curl_multi_cleanup(_: *mut CurlM) -> c_int { panic!("curl stub") }
        pub fn curl_slist_append(_: *mut RawCurlSlist, _: *const c_char) -> *mut RawCurlSlist { panic!("curl stub") }
        pub fn curl_slist_free_all(_: *mut RawCurlSlist) { panic!("curl stub") }
    }
    #[cfg(any(test, feature = "stubs"))]
    use stubs::*;

    pub fn ensure_init() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // SAFETY: one-time libcurl initialization and feature inspection.
            unsafe {
                curl_global_init(CURL_GLOBAL_DEFAULT);
                let v = curl_version_info(CURLVERSION_FIRST);
                let async_dns = !v.is_null() && ((*v).features & CURL_VERSION_ASYNCHDNS) != 0;
                if !async_dns {
                    eprintln!(
                        "llmlang runtime: libcurl lacks AsynchDNS; outbound HTTP would block carriers. \
                         Rebuild curl with the threaded resolver or c-ares."
                    );
                }
            }
        });
    }

    pub fn easy_strerror(code: c_int) -> String {
        // SAFETY: `curl_easy_strerror` returns a static NUL-terminated string.
        let s = unsafe { rt::cstr_lossy(curl_easy_strerror(code)) };
        if s.is_empty() { "curl error".to_string() } else { s }
    }

    pub struct CurlShare(*mut CurlSh);

    impl CurlShare {
        pub fn new() -> Self {
            // SAFETY: initializes a thread-local curl share handle for DNS/TLS/connect caching.
            let sh = unsafe {
                let sh = curl_share_init();
                if !sh.is_null() {
                    curl_share_setopt(sh, CURLSHOPT_SHARE, CURL_LOCK_DATA_DNS);
                    curl_share_setopt(sh, CURLSHOPT_SHARE, CURL_LOCK_DATA_SSL_SESSION);
                    curl_share_setopt(sh, CURLSHOPT_SHARE, CURL_LOCK_DATA_CONNECT);
                }
                sh
            };
            CurlShare(sh)
        }

        pub fn as_ptr(&self) -> *mut CurlSh {
            self.0
        }
    }

    impl Drop for CurlShare {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned by this thread-local `CurlShare`.
                unsafe { curl_share_cleanup(self.0) };
            }
        }
    }

    pub struct CurlSlist(*mut RawCurlSlist);

    impl CurlSlist {
        pub fn new() -> Self {
            CurlSlist(std::ptr::null_mut())
        }

        /// # Safety
        /// `s` must be a valid NUL-terminated C string.
        pub unsafe fn append_raw(&mut self, s: *const c_char) {
            if !s.is_null() {
                self.0 = curl_slist_append(self.0, s);
            }
        }

        pub fn append(&mut self, s: &CStr) {
            // SAFETY: `s` is a valid NUL-terminated `CStr`.
            unsafe { self.append_raw(s.as_ptr()) };
        }

        pub fn is_empty(&self) -> bool {
            self.0.is_null()
        }
    }

    impl Drop for CurlSlist {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `curl_slist_append`.
                unsafe { curl_slist_free_all(self.0) };
            }
        }
    }

    pub struct CurlEasy(*mut Curl);

    impl CurlEasy {
        pub fn new() -> Option<Self> {
            // SAFETY: `curl_easy_init` allocates a fresh easy handle or returns null.
            let p = unsafe { curl_easy_init() };
            if p.is_null() { None } else { Some(CurlEasy(p)) }
        }

        pub fn setopt_long(&mut self, opt: c_int, val: c_long) {
            // SAFETY: `self.0` is a live easy handle; caller uses matching option constant.
            unsafe { curl_easy_setopt(self.0, opt, val) };
        }

        pub fn setopt_i64(&mut self, opt: c_int, val: i64) {
            // SAFETY: `self.0` is a live easy handle; caller uses matching `*_LARGE` option.
            unsafe { curl_easy_setopt(self.0, opt, val) };
        }

        pub fn setopt_cstr(&mut self, opt: c_int, val: &CStr) {
            // SAFETY: `val` is a valid NUL-terminated C string.
            unsafe { curl_easy_setopt(self.0, opt, val.as_ptr()) };
        }

        /// # Safety
        /// `val` must satisfy the lifetime and type requirements of `opt`.
        pub unsafe fn setopt_ptr<T>(&mut self, opt: c_int, val: *const T) {
            curl_easy_setopt(self.0, opt, val);
        }

        /// # Safety
        /// `val` must satisfy the lifetime and type requirements of `opt`.
        pub unsafe fn setopt_mut_ptr<T>(&mut self, opt: c_int, val: *mut T) {
            curl_easy_setopt(self.0, opt, val);
        }

        pub fn setopt_slist(&mut self, opt: c_int, list: &CurlSlist) {
            if !list.is_empty() {
                // SAFETY: `list` outlives the transfer.
                unsafe { curl_easy_setopt(self.0, opt, list.0) };
            }
        }

        /// # Safety
        /// `cb` must match the C callback signature expected by `opt`.
        pub unsafe fn setopt_fn<F>(&mut self, opt: c_int, cb: F) {
            curl_easy_setopt(self.0, opt, cb);
        }

        pub fn response_code(&self) -> c_long {
            let mut status: c_long = 0;
            // SAFETY: `self.0` is live and `status` is writable `c_long`.
            unsafe { curl_easy_getinfo(self.0, CURLINFO_RESPONSE_CODE, &mut status as *mut c_long) };
            status
        }
    }

    impl Drop for CurlEasy {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively and removed from any multi handle first.
                unsafe { curl_easy_cleanup(self.0) };
            }
        }
    }

    pub struct CurlMulti {
        m: *mut CurlM,
        attached: Option<CurlEasy>,
    }

    impl CurlMulti {
        pub fn new() -> Option<Self> {
            // SAFETY: `curl_multi_init` allocates a fresh multi handle or returns null.
            let m = unsafe { curl_multi_init() };
            if m.is_null() {
                None
            } else {
                Some(CurlMulti { m, attached: None })
            }
        }

        /// # Safety
        /// Callback and userdata must match `opt` and remain valid while attached.
        pub unsafe fn setopt_fn<F>(&mut self, opt: c_int, cb: F) {
            curl_multi_setopt(self.m, opt, cb);
        }

        /// # Safety
        /// `val` must remain valid while attached.
        pub unsafe fn setopt_mut_ptr<T>(&mut self, opt: c_int, val: *mut T) {
            curl_multi_setopt(self.m, opt, val);
        }

        pub fn attach(&mut self, easy: CurlEasy) {
            // SAFETY: `self.m` and `easy.0` are both live; `Drop` detaches before cleanup.
            unsafe { curl_multi_add_handle(self.m, easy.0) };
            self.attached = Some(easy);
        }

        pub fn socket_action(&mut self, fd: c_int, ev: c_int) -> c_int {
            let mut running: c_int = 0;
            // SAFETY: `self.m` is live.
            unsafe { curl_multi_socket_action(self.m, fd, ev, &mut running) };
            running
        }

        pub fn drain_done(&mut self) -> Option<c_int> {
            let mut left: c_int = 0;
            let mut done = None;
            loop {
                // SAFETY: `self.m` is live; returned message pointer is valid until next multi call.
                let msg = unsafe { curl_multi_info_read(self.m, &mut left) };
                if msg.is_null() {
                    break;
                }
                // SAFETY: `msg` is non-null and `data.result` is active when `msg == CURLMSG_DONE`.
                unsafe {
                    if (*msg).msg == CURLMSG_DONE {
                        done = Some((*msg).data.result);
                    }
                }
            }
            done
        }

        pub fn response_code(&self) -> c_long {
            self.attached.as_ref().map(|e| e.response_code()).unwrap_or(0)
        }
    }

    impl Drop for CurlMulti {
        fn drop(&mut self) {
            if let Some(easy) = self.attached.take() {
                // SAFETY: detach `easy` before dropping `easy` and `self.m`.
                unsafe { curl_multi_remove_handle(self.m, easy.0) };
                drop(easy);
            }
            if !self.m.is_null() {
                // SAFETY: `self.m` is owned exclusively by `CurlMulti`.
                unsafe { curl_multi_cleanup(self.m) };
            }
        }
    }
}

use curl::{CurlEasy, CurlMulti, CurlShare, CurlSlist};

thread_local! {
    static TL_SHARE: RefCell<Option<CurlShare>> = const { RefCell::new(None) };
}

fn carrier_share() -> *mut curl::CurlSh {
    TL_SHARE.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            *guard = Some(CurlShare::new());
        }
        guard.as_ref().map(|g| g.as_ptr()).unwrap_or(std::ptr::null_mut())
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
    _e: *mut curl::Curl,
    s: c_int,
    what: c_int,
    userp: *mut c_void,
    _socketp: *mut c_void,
) -> c_int {
    // SAFETY: `userp` points to `set` pinned on `llm_fetch`'s stack for the transfer.
    let set = unsafe { &mut *(userp as *mut SockSet) };
    set.update(s, what);
    0
}

extern "C" fn timer_cb(_m: *mut curl::CurlM, timeout_ms: c_long, userp: *mut c_void) -> c_int {
    // SAFETY: `userp` points to `set` pinned on `llm_fetch`'s stack for the transfer.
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
    // SAFETY: `userp` points to `sink` and `ptr[..n]` is libcurl's input buffer.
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
    // SAFETY: `userp` points to `hs` and `ptr[..n]` is libcurl's header buffer.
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
    // SAFETY: `userp` points to `up` and `buf[..want]` is writable libcurl buffer.
    let u = unsafe { &mut *(userp as *mut Upload) };
    let want = size.saturating_mul(nitems).min(u.remaining.max(0) as usize);
    if want == 0 {
        return 0;
    }
    let dst = unsafe { std::slice::from_raw_parts_mut(buf, want) };
    // SAFETY: `u.fd` is borrowed from the caller's live upload fd; `ManuallyDrop` avoids closing it.
    let file = ManuallyDrop::new(unsafe { File::from_raw_fd(u.fd) });
    loop {
        match file.read_at(dst, u.offset as u64) {
            Ok(n) => {
                u.offset += n as i64;
                u.remaining -= n as i64;
                return n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return CURL_READFUNC_ABORT,
        }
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

#[no_mangle]
pub extern "C" fn llm_fetch(rq: *const LlmFetch, res: *mut LlmFetchResult) -> c_int {
    rt::guard("llm_fetch", -1, || {
        curl::ensure_init();
        if res.is_null() {
            return -1;
        }
        // SAFETY: `res` is caller-owned writable `LlmFetchResult`.
        let res = unsafe {
            std::ptr::write_bytes(res, 0, 1);
            &mut *res
        };
        // SAFETY: `rq` is checked for null before borrowing.
        let Some(rq) = (unsafe { rq.as_ref() }) else {
            write_error_buf(&mut res.error, "no url");
            return -1;
        };
        if rq.url.is_null() {
            write_error_buf(&mut res.error, "no url");
            return -1;
        }
        let (Some(mut easy), Some(mut multi)) = (CurlEasy::new(), CurlMulti::new()) else {
            write_error_buf(&mut res.error, "curl init failed");
            return -1;
        };

        let mut sink = Sink {
            data: Vec::new(),
            max: if rq.max_response != 0 { rq.max_response } else { 64usize << 20 },
            overflow: false,
        };
        let mut hs = HeaderSink { data: Vec::new() };
        let mut up = Upload {
            fd: rq.upload_fd,
            offset: rq.upload_offset as i64,
            remaining: rq.upload_len as i64,
        };

        let mut hdrs = CurlSlist::new();
        if !rq.headers.is_null() && rq.nheaders > 0 {
            // SAFETY: caller provides `rq.nheaders` pointers in `rq.headers`.
            let header_ptrs = unsafe { std::slice::from_raw_parts(rq.headers, rq.nheaders as usize) };
            for &h in header_ptrs {
                // SAFETY: each non-null entry in `rq.headers` is a NUL-terminated C string.
                unsafe { hdrs.append_raw(h) };
            }
        }
        // No "Expect: 100-continue" round trip: curl would stall up to 1 s for
        // servers that never send the interim response.
        hdrs.append(c"Expect:");

        let timeout_ms: c_long = if rq.timeout_ms > 0 { rq.timeout_ms } else { 30_000 };
        // SAFETY: `rq.method` is checked for null.
        let method_cstr = unsafe {
            if rq.method.is_null() { c"GET" } else { CStr::from_ptr(rq.method) }
        };
        let method_bytes = method_cstr.to_bytes();

        easy.setopt_long(CURLOPT_NOSIGNAL, 1);
        easy.setopt_cstr(CURLOPT_USERAGENT, c"llmlang-http-client/1.1");
        easy.setopt_long(CURLOPT_TIMEOUT_MS, timeout_ms);
        easy.setopt_long(CURLOPT_CONNECTTIMEOUT_MS, timeout_ms.min(10_000));
        easy.setopt_cstr(CURLOPT_PROTOCOLS_STR, c"http,https");
        easy.setopt_slist(CURLOPT_HTTPHEADER, &hdrs);
        // SAFETY: `rq.url`, `sink`, `hs`, `up`, `rq.body`, and `carrier_share()` outlive `multi`.
        unsafe {
            easy.setopt_ptr(CURLOPT_URL, rq.url);
            easy.setopt_mut_ptr(CURLOPT_SHARE, carrier_share());
            easy.setopt_fn(
                CURLOPT_WRITEFUNCTION,
                write_cb as extern "C" fn(*const u8, usize, usize, *mut c_void) -> usize,
            );
            easy.setopt_mut_ptr(CURLOPT_WRITEDATA, &mut sink as *mut Sink as *mut c_void);
            easy.setopt_fn(
                CURLOPT_HEADERFUNCTION,
                header_cb as extern "C" fn(*const u8, usize, usize, *mut c_void) -> usize,
            );
            easy.setopt_mut_ptr(CURLOPT_HEADERDATA, &mut hs as *mut HeaderSink as *mut c_void);

            let has_body = rq.upload_fd >= 0 || !rq.body.is_null();
            if method_bytes == b"GET" && !has_body {
                easy.setopt_long(CURLOPT_HTTPGET, 1);
            } else if method_bytes == b"HEAD" {
                easy.setopt_long(CURLOPT_NOBODY, 1);
            } else {
                if method_bytes != b"POST" {
                    easy.setopt_cstr(CURLOPT_CUSTOMREQUEST, method_cstr);
                }
                easy.setopt_long(CURLOPT_POST, 1);
                if rq.upload_fd >= 0 {
                    easy.setopt_fn(
                        CURLOPT_READFUNCTION,
                        read_cb as extern "C" fn(*mut u8, usize, usize, *mut c_void) -> usize,
                    );
                    easy.setopt_mut_ptr(CURLOPT_READDATA, &mut up as *mut Upload as *mut c_void);
                    easy.setopt_i64(CURLOPT_POSTFIELDSIZE_LARGE, rq.upload_len as i64);
                } else {
                    let body_ptr = if rq.body.is_null() { c"".as_ptr() } else { rq.body as *const c_char };
                    let body_len = if rq.body.is_null() { 0i64 } else { rq.body_len as i64 };
                    easy.setopt_ptr(CURLOPT_POSTFIELDS, body_ptr);
                    easy.setopt_i64(CURLOPT_POSTFIELDSIZE_LARGE, body_len);
                }
            }
        }

        let mut set = SockSet::new();
        // SAFETY: `set` outlives `multi` (dropped explicitly below before `set`).
        unsafe {
            multi.setopt_fn(
                CURLMOPT_SOCKETFUNCTION,
                sock_cb as extern "C" fn(*mut curl::Curl, c_int, c_int, *mut c_void, *mut c_void) -> c_int,
            );
            multi.setopt_mut_ptr(CURLMOPT_SOCKETDATA, &mut set as *mut SockSet as *mut c_void);
            multi.setopt_fn(
                CURLMOPT_TIMERFUNCTION,
                timer_cb as extern "C" fn(*mut curl::CurlM, c_long, *mut c_void) -> c_int,
            );
            multi.setopt_mut_ptr(CURLMOPT_TIMERDATA, &mut set as *mut SockSet as *mut c_void);
        }
        multi.attach(easy);

        let mut running = multi.socket_action(CURL_SOCKET_TIMEOUT, 0);
        let hard_deadline =
            rt::monotonic_ns() + (timeout_ms as i64 + 5000).saturating_mul(1_000_000);
        let mut result: c_int = CURLE_OK;
        let mut finished = false;

        while !finished {
            if let Some(rc) = multi.drain_done() {
                result = rc;
                finished = true;
                break;
            }
            if running == 0 {
                break;
            }
            if rt::monotonic_ns() > hard_deadline {
                result = CURLE_OPERATION_TIMEDOUT;
                break;
            }
            let mut pfds = [libc::pollfd { fd: -1, events: 0, revents: 0 }; MAX_SOCKS];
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
            let wait_ms = if set.timeout_ms >= 0 { set.timeout_ms.min(1000) } else { 1000 } as i64;
            let r = if n > 0 {
                let deadline = rt::monotonic_ns() + wait_ms * 1_000_000;
                rt::wait_fds(&mut pfds[..n], deadline)
            } else {
                let sleep_ns = if wait_ms > 0 { wait_ms * 1_000_000 } else { 100_000 };
                rt::sleep_ns(sleep_ns);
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
                    running = multi.socket_action(pfd.fd, ev);
                }
            } else {
                set.timeout_ms = -1;
                running = multi.socket_action(CURL_SOCKET_TIMEOUT, 0);
            }
        }
        if !finished {
            if let Some(rc) = multi.drain_done() {
                result = rc;
                finished = true;
            }
        }

        let status = multi.response_code();
        // Drop `multi` (detaching and cleaning up `easy`) before `set`, `sink`, `hs`, `up`, `hdrs`.
        drop(multi);
        drop(hdrs);

        if result != CURLE_OK || !finished {
            if sink.overflow {
                write_error_buf(&mut res.error, &format!("response exceeds {} bytes", sink.max));
            } else {
                let code = if result != CURLE_OK { result } else { CURLE_OPERATION_TIMEDOUT };
                write_error_buf(&mut res.error, &curl::easy_strerror(code));
            }
            res.status = 0;
            return -1;
        }
        res.status = status;
        res.body = rt::new_bytes(&sink.data) as *mut c_void;
        res.headers = rt::malloc_cstring(&hs.data);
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
    // SAFETY: `res` and `name` are checked for null before borrowing.
    let (Some(res), Some(name_bytes)) = (unsafe { res.as_ref() }, unsafe { rt::cstr_bytes(name) })
    else {
        return std::ptr::null_mut();
    };
    let Some(headers) = (unsafe { rt::cstr_bytes(res.headers) }) else {
        return std::ptr::null_mut();
    };
    match find_header(headers, name_bytes) {
        Some(v) => rt::malloc_cstring(v),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn llm_fetch_free(res: *mut LlmFetchResult) {
    // SAFETY: `res` is checked for null; frees body via `llm_drop` and headers via `libc::free`.
    let Some(res) = (unsafe { res.as_mut() }) else {
        return;
    };
    if !res.body.is_null() {
        rt::drop_value(res.body as i64);
        res.body = std::ptr::null_mut();
    }
    if !res.headers.is_null() {
        unsafe { libc::free(res.headers as *mut c_void) };
        res.headers = std::ptr::null_mut();
    }
}

// --- llmlang-facing clients (`http method url body`, http get/post) -------

fn fetch_text(method: *const c_char, url: *const c_char, body: Option<&[u8]>) -> i64 {
    if url.is_null() {
        return rt::empty_string();
    }
    let (body_ptr, body_len) = match body {
        Some(b) => (b.as_ptr(), b.len()),
        None => (std::ptr::null(), 0),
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
        return rt::empty_string();
    }
    let out = if res.body.is_null() {
        rt::empty_string()
    } else {
        // SAFETY: `res.body` is a live `LlmBytes` owned by `res` until `llm_fetch_free`.
        let raw_bytes = unsafe { rt::arg_bytes(res.body as i64) }.unwrap_or(&[]);
        let cut = raw_bytes.iter().position(|&b| b == 0).unwrap_or(raw_bytes.len());
        rt::new_string_bytes(&raw_bytes[..cut])
    };
    llm_fetch_free(&mut res);
    out
}

extern "C" fn fetch_http_client(method_ptr: c_long, url_ptr: c_long, body_ptr: c_long) -> c_long {
    rt::guard("fetch_http_client", 0, || {
        // SAFETY: arguments are live llmlang values for this call.
        let method_raw = unsafe { rt::arg_cstr_bytes(method_ptr as i64) }.unwrap_or(b"GET");
        let url = if rt::maybe_ptr(url_ptr as i64) {
            url_ptr as *const c_char
        } else {
            std::ptr::null()
        };
        let mut body = unsafe { rt::arg_cstr_bytes(body_ptr as i64) };
        if method_raw.eq_ignore_ascii_case(b"GET") && matches!(body, Some(b"")) {
            body = None;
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
        let url = if rt::maybe_ptr(url_ptr) { url_ptr as *const c_char } else { std::ptr::null() };
        fetch_text(c"GET".as_ptr(), url, None)
    })
}

#[no_mangle]
pub extern "C" fn http_post(url_ptr: i64, body_ptr: i64) -> i64 {
    rt::guard("http_post", 0, || {
        let url = if rt::maybe_ptr(url_ptr) { url_ptr as *const c_char } else { std::ptr::null() };
        // SAFETY: `body_ptr` is a live argument for this FFI call.
        let body = unsafe { rt::arg_cstr_bytes(body_ptr) }.unwrap_or(b"");
        fetch_text(c"POST".as_ptr(), url, Some(body))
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
            return rt::empty_string();
        };

        let mut hdr_cstrs: Vec<CString> = Vec::new();
        // SAFETY: `headers_ptr` is a live argument for this FFI call.
        if let Some(raw_h) = unsafe { rt::arg_cstr_bytes(headers_ptr) } {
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

        // SAFETY: `method` and `body_ptr` are live arguments for this FFI call.
        let method_bytes = unsafe { rt::cstr_bytes(method) }.unwrap_or(b"GET");
        let (body, body_len) = match unsafe { rt::arg_bytes(body_ptr) } {
            Some(b) if !b.is_empty() || method_bytes != b"GET" => (b.as_ptr(), b.len()),
            _ => (std::ptr::null(), 0),
        };

        let rq = LlmFetch {
            method,
            url,
            headers: if hdr_ptrs.is_empty() { std::ptr::null() } else { hdr_ptrs.as_ptr() },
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
            return rt::empty_string();
        }
        let mut out = format!("{}\n", res.status).into_bytes();
        if !res.body.is_null() {
            // SAFETY: `res.body` is a live `LlmBytes` owned by `res` until `llm_fetch_free`.
            let raw_bytes = unsafe { rt::arg_bytes(res.body as i64) }.unwrap_or(&[]);
            let cut = raw_bytes.iter().position(|&b| b == 0).unwrap_or(raw_bytes.len());
            out.extend_from_slice(&raw_bytes[..cut]);
        }
        llm_fetch_free(&mut res);
        rt::new_string_bytes(&out)
    })
}

/// Component init (`lib/fetch/component.toml`): the core's otel export sends
/// through this hook.
#[no_mangle]
pub extern "C" fn llm_fetch_component_init() {
    rt::register_http_client(fetch_http_client);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_lookup_case_insensitive_last_wins() {
        let raw = b"HTTP/1.1 200 OK\r\nX-Test:  first \t\r\nContent-Type: application/json\r\nx-test: second\r\n";
        assert_eq!(find_header(raw, b"x-test"), Some(&b"second"[..]));
        assert_eq!(find_header(raw, b"CONTENT-TYPE"), Some(&b"application/json"[..]));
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
    }
}
