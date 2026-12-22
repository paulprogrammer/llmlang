use std::sync::OnceLock;

pub struct UploadRange<'a> {
    pub file: &'a std::fs::File,
    pub offset: u64,
    pub len: u64,
}

pub struct FetchRequest<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: Vec<String>,
    pub body: Option<&'a [u8]>,
    /// Stream the body from this file range instead (spooled uploads).
    pub upload: Option<UploadRange<'a>>,
    pub timeout_ms: i64,
    pub max_response: usize,
    /// Internal-only opt-out for trusted platform endpoints (e.g., GCE metadata).
    pub allow_private: bool,
}

impl<'a> FetchRequest<'a> {
    pub fn new(method: &'a str, url: &'a str) -> Self {
        FetchRequest {
            method,
            url,
            headers: Vec::new(),
            body: None,
            upload: None,
            timeout_ms: 30_000,
            max_response: 0,
            allow_private: false,
        }
    }
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push(format!("{}: {}", name, value));
        self
    }
    pub fn body(mut self, b: &'a [u8]) -> Self {
        self.body = Some(b);
        self
    }
    pub fn allow_private(mut self, allow: bool) -> Self {
        self.allow_private = allow;
        self
    }
}

#[derive(Debug)]
pub struct FetchResponse {
    pub status: i64,
    pub body: Vec<u8>,
    headers: String,
}

impl FetchResponse {
    pub fn new(status: i64, body: Vec<u8>, headers: String) -> Self {
        FetchResponse { status, body, headers }
    }

    /// Case-insensitive lookup; the last occurrence wins.
    pub fn header(&self, name: &str) -> Option<String> {
        let mut found = None;
        for line in self.headers.split("\r\n") {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case(name) {
                    found = Some(v.trim().to_string());
                }
            }
        }
        found
    }
}

pub type FetchHandler = fn(&FetchRequest<'_>) -> Result<FetchResponse, String>;

static FETCH_HANDLER: OnceLock<FetchHandler> = OnceLock::new();

pub fn register_fetch_handler(handler: FetchHandler) {
    let _ = FETCH_HANDLER.set(handler);
}

/// Performs an HTTP request through the runtime's task-aware client:
/// the calling task parks while the transfer runs on the carrier's reactor.
/// `Err` is a transport failure (no HTTP status).
pub fn fetch(rq: &FetchRequest<'_>) -> Result<FetchResponse, String> {
    if rq.headers.iter().any(|h| h.contains('\r') || h.contains('\n')) {
        return Err("header contains CR/LF".to_string());
    }
    let Some(handler) = FETCH_HANDLER.get() else {
        return Err("fetch component is not linked".to_string());
    };
    handler(rq)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_response_header_lookup_last_wins() {
        let resp = FetchResponse::new(
            200,
            Vec::new(),
            "X-Test: first\r\nContent-Type: application/json\r\nx-test: second\r\n".to_string(),
        );
        assert_eq!(resp.header("X-Test").as_deref(), Some("second"));
        assert_eq!(resp.header("content-type").as_deref(), Some("application/json"));
        assert_eq!(resp.header("missing"), None);
    }

    #[test]
    fn fetch_rejects_crlf_headers() {
        let rq = FetchRequest::new("GET", "https://example.com").header("X-Bad", "a\r\nX-Evil: 1");
        assert!(fetch(&rq).is_err());
    }
}
