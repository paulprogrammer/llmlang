//! multipart: streaming `multipart/form-data` parser (RFC 7578).
//!
//! llmlang interface (`multipart.llmi`):
//! - `parse req`: reads the request body and returns a form handle, or 0
//!   with the last error set: 415 not multipart/form-data, 400 malformed,
//!   413 a limit was exceeded (or the body exceeds the server's max body),
//!   408 the body timed out.
//! - `field form name`: a text field's value ("" when absent).
//! - `file form name`: moves the file part's spool handle out of the form
//!   (0 when absent or already taken). Pass it to `store put_file`.
//! - `filename form name`, `content_type form name`: part metadata.
//! - `part_size form name`: bytes in the part, -1 when absent.
//! - `count form`: number of parts.
//!
//! A part with a `filename` parameter is a file part and streams to a spool
//! file; any other part is a field, held in memory. The body is pulled in
//! 64 KiB reads from the C runtime (the task parks while waiting), so a
//! 10 MB upload never sits in memory.
//!
//! Limits (environment): LLM_MULTIPART_MAX_PARTS (32),
//! LLM_MULTIPART_MAX_FIELD (65536 bytes), LLM_MULTIPART_MAX_HEADER (8192
//! bytes of headers per part). File size is bounded by the server's max body.

use llm_rt_sys as rt;
use memchr::memmem;
use std::sync::{Mutex, OnceLock};

#[cfg(test)]
extern crate llm_bytes;
#[cfg(test)]
extern crate llm_memory;

const READ_CHUNK: usize = 64 * 1024;

pub struct Part {
    pub name: String,
    pub filename: Option<String>,
    pub content_type: String,
    pub value: Vec<u8>,
    pub spool: i64,
    pub size: i64,
}

impl Drop for Part {
    fn drop(&mut self) {
        if self.spool != 0 {
            rt::drop_value(self.spool);
        }
    }
}

pub struct Form {
    pub parts: Vec<Part>,
}

#[derive(Debug, PartialEq)]
pub struct Failure {
    pub code: i32,
    pub msg: String,
}

fn fail<T>(code: i32, msg: impl Into<String>) -> Result<T, Failure> {
    Err(Failure { code, msg: msg.into() })
}

pub struct Limits {
    pub max_parts: usize,
    pub max_field: usize,
    pub max_header: usize,
}

impl Limits {
    fn from_env() -> Limits {
        let get = |k: &str, d: usize| std::env::var(k).ok().and_then(|v| v.parse().ok()).filter(|v| *v > 0).unwrap_or(d);
        Limits {
            max_parts: get("LLM_MULTIPART_MAX_PARTS", 32),
            max_field: get("LLM_MULTIPART_MAX_FIELD", 64 * 1024),
            max_header: get("LLM_MULTIPART_MAX_HEADER", 8 * 1024),
        }
    }
}

/// Boundary from a Content-Type value (RFC 2046 5.1.1: 1 to 70 characters).
pub fn boundary_of(content_type: &str) -> Result<String, Failure> {
    let mut it = content_type.split(';');
    let mime = it.next().unwrap_or("").trim();
    if !mime.eq_ignore_ascii_case("multipart/form-data") {
        return fail(415, format!("expected multipart/form-data, got '{}'", mime));
    }
    for param in it {
        if let Some((k, v)) = param.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let v = v.trim();
                let v = v.strip_prefix('"').and_then(|x| x.strip_suffix('"')).unwrap_or(v);
                if v.is_empty() || v.len() > 70 || v.ends_with(' ') || !v.bytes().all(|b| (32..127).contains(&b)) {
                    return fail(400, "invalid multipart boundary");
                }
                return Ok(v.to_string());
            }
        }
    }
    fail(400, "multipart/form-data without a boundary")
}

/// Source of body bytes: the HTTP request in production, a slice in tests.
pub trait Source {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Failure>;
}

struct ReqSource(llm_http::BodyReader);

impl Source for ReqSource {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Failure> {
        self.0.read(buf).map_err(|code| Failure {
            code,
            msg: match code {
                413 => "upload exceeds the maximum request size".into(),
                408 => "upload timed out".into(),
                _ => "malformed request body".into(),
            },
        })
    }
}

/// Where part bodies go. Production writes file parts to spool files.
pub trait Sink {
    fn create(&mut self) -> Result<i64, Failure>;
    fn write(&mut self, h: i64, data: &[u8]) -> Result<(), Failure>;
}

struct SpoolSink;

impl Sink for SpoolSink {
    fn create(&mut self) -> Result<i64, Failure> {
        let h = llm_spool::create();
        if h == 0 {
            return fail(500, "cannot create spool file for upload");
        }
        Ok(h)
    }
    fn write(&mut self, h: i64, data: &[u8]) -> Result<(), Failure> {
        if !llm_spool::write_bytes(h, data) {
            return fail(507, "cannot write upload to spool");
        }
        Ok(())
    }
}

struct Reader<'a, S: Source> {
    src: &'a mut S,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl<S: Source> Reader<'_, S> {
    fn avail(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    /// Reads more; Ok(false) at end of body.
    fn fill(&mut self) -> Result<bool, Failure> {
        if self.eof {
            return Ok(false);
        }
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let old = self.buf.len();
        self.buf.resize(old + READ_CHUNK, 0);
        let n = self.src.read(&mut self.buf[old..])?;
        self.buf.truncate(old + n);
        if n == 0 {
            self.eof = true;
        }
        Ok(n > 0)
    }

    /// Ensures at least `n` bytes are buffered; Ok(false) if the body ends first.
    fn need(&mut self, n: usize) -> Result<bool, Failure> {
        while self.avail().len() < n {
            if !self.fill()? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn param(header: &str, name: &str) -> Option<String> {
    // Content-Disposition: form-data; name="x"; filename="y"
    let mut rest = header;
    while let Some(i) = rest.find(';') {
        rest = &rest[i + 1..];
        let seg = rest.trim_start();
        let (k, v) = match seg.split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        if !k.trim().eq_ignore_ascii_case(name) {
            continue;
        }
        let v = v.trim_start();
        if let Some(q) = v.strip_prefix('"') {
            // No backslash escapes: browsers percent-encode '"' (WHATWG
            // form encoding) and Windows clients send literal backslash
            // paths, which safe_filename strips.
            return q.find('"').map(|end| q[..end].to_string()); // None: unterminated
        }
        return Some(v.split(';').next().unwrap_or("").trim().to_string());
    }
    None
}

/// Strips directories and control characters from a client filename.
pub fn safe_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim().trim_start_matches('.').to_string();
    if clean.is_empty() {
        "upload".to_string()
    } else {
        clean.chars().take(255).collect()
    }
}

pub fn parse<S: Source, K: Sink>(src: &mut S, sink: &mut K, boundary: &str, limits: &Limits) -> Result<Form, Failure> {
    let mut rd = Reader { src, buf: Vec::with_capacity(2 * READ_CHUNK), pos: 0, eof: false };
    let dash_boundary = format!("--{}", boundary);
    let delimiter = format!("\r\n--{}", boundary);
    let delim_finder = memmem::Finder::new(delimiter.as_bytes()).into_owned();
    let mut form = Form { parts: Vec::new() };

    // Preamble: the first dash-boundary at the start or after a CRLF.
    loop {
        if rd.avail().starts_with(dash_boundary.as_bytes()) {
            rd.pos += dash_boundary.len();
            break;
        }
        if let Some(i) = delim_finder.find(rd.avail()) {
            rd.pos += i + delimiter.len();
            break;
        }
        if rd.avail().len() > 64 * 1024 {
            return fail(400, "no multipart boundary found");
        }
        if !rd.fill()? {
            return fail(400, "no multipart boundary found");
        }
    }

    loop {
        // After a boundary: "--" ends the body; otherwise padding then CRLF.
        if !rd.need(2)? {
            return fail(400, "truncated multipart body");
        }
        if rd.avail().starts_with(b"--") {
            return Ok(form);
        }
        loop {
            if !rd.need(2)? {
                return fail(400, "truncated multipart body");
            }
            match rd.avail()[0] {
                b' ' | b'\t' => rd.pos += 1,
                _ => break,
            }
        }
        if !rd.avail().starts_with(b"\r\n") {
            return fail(400, "malformed multipart boundary line");
        }
        rd.pos += 2;

        if form.parts.len() >= limits.max_parts {
            return fail(413, format!("more than {} parts", limits.max_parts));
        }

        // Part headers, up to CRLFCRLF.
        let head_end = loop {
            if let Some(i) = memmem::find(rd.avail(), b"\r\n\r\n") {
                break i;
            }
            if rd.avail().starts_with(b"\r\n") {
                break 0; // no headers at all
            }
            if rd.avail().len() > limits.max_header {
                return fail(413, "multipart part headers too large");
            }
            if !rd.fill()? {
                return fail(400, "truncated multipart part headers");
            }
        };
        if head_end > limits.max_header {
            return fail(413, "multipart part headers too large");
        }
        let head = String::from_utf8_lossy(&rd.avail()[..head_end]).into_owned();
        rd.pos += head_end + if head_end == 0 { 2 } else { 4 };

        let mut disposition = None;
        let mut ctype = None;
        for line in head.split("\r\n") {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("Content-Disposition") {
                    disposition = Some(v.trim().to_string());
                } else if k.trim().eq_ignore_ascii_case("Content-Type") {
                    ctype = Some(v.trim().to_string());
                }
            }
        }
        let disposition = match disposition {
            Some(d) if d.to_ascii_lowercase().starts_with("form-data") => d,
            _ => return fail(400, "multipart part without Content-Disposition: form-data"),
        };
        let name = match param(&disposition, "name") {
            Some(n) if !n.is_empty() => n,
            _ => return fail(400, "multipart part without a name"),
        };
        let filename = param(&disposition, "filename").map(|f| safe_filename(&f));
        let is_file = filename.is_some();
        let mut part = Part {
            name,
            content_type: ctype.unwrap_or_else(|| if is_file { "application/octet-stream".into() } else { "text/plain".into() }),
            filename,
            value: Vec::new(),
            spool: 0,
            size: 0,
        };
        if is_file {
            part.spool = sink.create()?;
        }

        // Part body: everything up to the next delimiter. Keep the last
        // delimiter-length bytes buffered: a delimiter may straddle reads.
        loop {
            let found = delim_finder.find(rd.avail());
            let emit = match found {
                Some(i) => i,
                None => rd.avail().len().saturating_sub(delimiter.len()),
            };
            if emit > 0 {
                let chunk = &rd.buf[rd.pos..rd.pos + emit];
                if is_file {
                    sink.write(part.spool, chunk)?;
                } else {
                    if part.value.len() + emit > limits.max_field {
                        return fail(413, format!("field '{}' exceeds {} bytes", part.name, limits.max_field));
                    }
                    part.value.extend_from_slice(chunk);
                }
                part.size += emit as i64;
                rd.pos += emit;
            }
            if found.is_some() {
                rd.pos += delimiter.len();
                break;
            }
            if !rd.fill()? {
                return fail(400, "truncated multipart body (missing closing boundary)");
            }
        }
        form.parts.push(part);
    }
}

// ------------------------------------------------------------------ exports

fn form_type() -> &'static rt::HandleType<Mutex<Form>> {
    static T: OnceLock<rt::HandleType<Mutex<Form>>> = OnceLock::new();
    T.get_or_init(|| rt::HandleType::register("multipart.form"))
}

fn with_part<F: FnOnce(&mut Part) -> i64>(form: i64, name: i64, absent: i64, f: F) -> i64 {
    rt::with_arg_str(name, |name| {
        match form_type().with_ref(form, |mu| {
            let mut form = mu.lock().unwrap_or_else(|e| e.into_inner());
            match form.parts.iter_mut().find(|p| p.name == name) {
                Some(p) => f(p),
                None => absent,
            }
        }) {
            Some(v) => v,
            None => {
                rt::set_error(400, "not a multipart form");
                absent
            }
        }
    })
    .unwrap_or(absent)
}

#[no_mangle]
pub extern "C" fn multipart_parse(req: i64) -> i64 {
    rt::guard("multipart_parse", 0, || {
        let Some(body) = llm_http::BodyReader::new(req) else {
            rt::set_error(400, "multipart parse: not an HTTP request");
            return 0;
        };
        let ctype = body.header("Content-Type").unwrap_or_default();
        let boundary = match boundary_of(&ctype) {
            Ok(b) => b,
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                return 0;
            }
        };
        match parse(&mut ReqSource(body), &mut SpoolSink, &boundary, &Limits::from_env()) {
            Ok(form) => {
                rt::clear_error();
                form_type().wrap(Mutex::new(form))
            }
            Err(e) => {
                rt::set_error(e.code, &e.msg);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn multipart_field(form: i64, name: i64) -> i64 {
    rt::guard("multipart_field", 0, || {
        let v = with_part(form, name, -1, |p| if p.filename.is_none() { rt::new_string(&String::from_utf8_lossy(&p.value)) } else { -1 });
        if v == -1 {
            rt::new_string("")
        } else {
            v
        }
    })
}

#[no_mangle]
pub extern "C" fn multipart_file(form: i64, name: i64) -> i64 {
    rt::guard("multipart_file", 0, || {
        let h = with_part(form, name, 0, |p| std::mem::take(&mut p.spool));
        if h == 0 {
            rt::set_error(404, "no such file part (or it was already taken)");
        }
        h
    })
}

#[no_mangle]
pub extern "C" fn multipart_filename(form: i64, name: i64) -> i64 {
    rt::guard("multipart_filename", 0, || {
        let s = with_part(form, name, 0, |p| p.filename.as_deref().map(rt::new_string).unwrap_or(0));
        if s == 0 {
            rt::new_string("")
        } else {
            s
        }
    })
}

#[no_mangle]
pub extern "C" fn multipart_content_type(form: i64, name: i64) -> i64 {
    rt::guard("multipart_content_type", 0, || {
        let s = with_part(form, name, 0, |p| rt::new_string(&p.content_type));
        if s == 0 {
            rt::new_string("")
        } else {
            s
        }
    })
}

#[no_mangle]
pub extern "C" fn multipart_part_size(form: i64, name: i64) -> i64 {
    rt::guard("multipart_part_size", -1, || with_part(form, name, -1, |p| p.size))
}

#[no_mangle]
pub extern "C" fn multipart_count(form: i64) -> i64 {
    rt::guard("multipart_count", 0, || {
        form_type()
            .with_ref(form, |mu| mu.lock().unwrap_or_else(|e| e.into_inner()).parts.len() as i64)
            .unwrap_or(0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Feeds the body in fixed-size reads, to exercise every straddle point.
    struct Chunks<'a> {
        data: &'a [u8],
        step: usize,
    }
    impl Source for Chunks<'_> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, Failure> {
            let n = self.step.min(buf.len()).min(self.data.len());
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    #[derive(Default)]
    struct MemSink {
        files: HashMap<i64, Vec<u8>>,
        next: i64,
    }
    impl Sink for MemSink {
        fn create(&mut self) -> Result<i64, Failure> {
            self.next += 1;
            self.files.insert(self.next, Vec::new());
            Ok(self.next)
        }
        fn write(&mut self, h: i64, d: &[u8]) -> Result<(), Failure> {
            self.files.get_mut(&h).unwrap().extend_from_slice(d);
            Ok(())
        }
    }

    fn limits() -> Limits {
        Limits { max_parts: 8, max_field: 1024, max_header: 512 }
    }

    fn body(b: &str, parts: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut out = b"preamble ignored\r\n".to_vec();
        for (name, file, data) in parts {
            out.extend(format!("--{}\r\n", b).bytes());
            match file {
                Some(f) => out.extend(format!("Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: application/pdf\r\n\r\n", name, f).bytes()),
                None => out.extend(format!("Content-Disposition: form-data; name=\"{}\"\r\n\r\n", name).bytes()),
            }
            out.extend_from_slice(data);
            out.extend(b"\r\n");
        }
        out.extend(format!("--{}--\r\nepilogue", b).bytes());
        out
    }

    fn run(data: &[u8], step: usize, b: &str) -> (Result<Form, Failure>, MemSink) {
        let mut sink = MemSink::default();
        let r = parse(&mut Chunks { data, step }, &mut sink, b, &limits());
        // Parts own fake spool handles in tests: forget them, do not drop.
        (r.map(|mut f| {
            for p in &mut f.parts {
                p.spool = 0;
            }
            f
        }), sink)
    }

    #[test]
    fn parses_fields_and_binary_files_at_every_chunk_size() {
        let pdf: Vec<u8> = (0..3000u32).map(|i| (i * 7 % 256) as u8).chain(b"\r\n--Xb".iter().copied()).collect();
        let data = body("Xbound", &[("vendor", None, b"Globex Corp"), ("w9", Some("C:\\scans\\w9.pdf"), &pdf), ("tax_id", None, b"12-3456789")]);
        for step in [1, 2, 3, 7, 64, 1000, 65536] {
            let (form, sink) = run(&data, step, "Xbound");
            let form = form.unwrap_or_else(|e| panic!("step {}: {:?}", step, e));
            assert_eq!(form.parts.len(), 3);
            assert_eq!(form.parts[0].value, b"Globex Corp");
            assert_eq!(form.parts[1].filename.as_deref(), Some("w9.pdf"));
            assert_eq!(sink.files[&1], pdf, "file bytes at step {}", step);
            assert_eq!(form.parts[2].value, b"12-3456789");
        }
    }

    #[test]
    fn rejects_malformed_and_oversized_bodies() {
        let ok = body("B", &[("a", None, b"1")]);
        let truncated = &ok[..ok.len() - 12];
        assert_eq!(run(truncated, 64, "B").0.err().unwrap().code, 400);
        assert_eq!(run(b"no boundary anywhere", 64, "B").0.err().unwrap().code, 400);
        let big = vec![b'x'; 2000];
        assert_eq!(run(&body("B", &[("notes", None, &big)]), 64, "B").0.err().unwrap().code, 413);
        let many: Vec<(&str, Option<&str>, &[u8])> = (0..9).map(|_| ("f", None, &b"v"[..])).collect();
        assert_eq!(run(&body("B", &many), 64, "B").0.err().unwrap().code, 413);
        let no_name = b"--B\r\nContent-Disposition: form-data\r\n\r\nv\r\n--B--".to_vec();
        assert_eq!(run(&no_name, 64, "B").0.err().unwrap().code, 400);
        let not_form = b"--B\r\nContent-Disposition: attachment; name=\"a\"\r\n\r\nv\r\n--B--".to_vec();
        assert_eq!(run(&not_form, 64, "B").0.err().unwrap().code, 400);
        let huge_head = format!("--B\r\nX-Pad: {}\r\n\r\nv\r\n--B--", "p".repeat(600));
        assert_eq!(run(huge_head.as_bytes(), 64, "B").0.err().unwrap().code, 413);
    }

    #[test]
    fn boundary_and_filename_rules() {
        assert_eq!(boundary_of("multipart/form-data; boundary=\"a b\"").unwrap(), "a b");
        assert_eq!(boundary_of("Multipart/Form-Data;boundary=xyz").unwrap(), "xyz");
        assert_eq!(boundary_of("application/json").unwrap_err().code, 415);
        assert_eq!(boundary_of("multipart/form-data").unwrap_err().code, 400);
        assert_eq!(boundary_of(&format!("multipart/form-data; boundary={}", "x".repeat(71))).unwrap_err().code, 400);
        assert_eq!(safe_filename("../../etc/passwd"), "passwd");
        assert_eq!(safe_filename("C:\\Users\\dana\\Q3 report.pdf"), "Q3 report.pdf");
        assert_eq!(safe_filename("..."), "upload");
        assert_eq!(safe_filename("inv\u{0}oice\n.pdf"), "invoice.pdf");
        assert_eq!(safe_filename(".htaccess"), "htaccess");
    }

    #[test]
    fn fuzz_multipart_parser_never_panics() {
        let mut state: u64 = 0x4D55_4C54_F022_0003;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let chunks = [
            "multipart/form-data; boundary=", "B", "\"B\"", "--B\r\n", "--B--\r\n",
            "Content-Disposition: form-data; name=\"f\"; filename=\"a/b.txt\"\r\n",
            "Content-Type: application/octet-stream\r\n",
            "\r\n", "\n", "\0", "..\\", "../../", ";", "=", "xyz",
        ];
        for i in 0..1100usize {
            let mut hdr = String::new();
            for _ in 0..(1 + next() as usize % 8) {
                hdr.push_str(chunks[next() as usize % chunks.len()]);
            }
            let _ = boundary_of(&hdr);
            let clean = safe_filename(&hdr);
            assert!(!clean.is_empty());

            let mut data = Vec::new();
            for _ in 0..(1 + next() as usize % 18) {
                data.extend_from_slice(chunks[next() as usize % chunks.len()].as_bytes());
            }
            let step = [1usize, 3, 17, 4096][i % 4];
            let _ = run(&data, step, "B");
        }
    }
}
