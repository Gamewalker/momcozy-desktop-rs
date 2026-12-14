//! The HTTP seam for goopdl's `httpx.post`/`httpx.get` calls.
use crate::Fail;
use std::time::Duration;

/// A request exactly as goopdl builds it (headers in insertion order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Req {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Req {
    pub fn new(method: &'static str, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }
    /// `httpx.post(data=...)`: urlencoded body plus its Content-Type unless
    /// the caller already set one.
    pub fn form(mut self, pairs: &[(&str, &str)]) -> Self {
        if !self
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            self = self.header("Content-Type", "application/x-www-form-urlencoded");
        }
        self.body = urlencode(pairs).into_bytes();
        self
    }
}

pub(crate) struct Resp {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: Vec<u8>,
}

impl Resp {
    /// `response.text` for the `key=value` line protocols of /auth.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

pub(crate) trait Transport {
    fn send(&self, req: &Req) -> Result<Resp, Fail>;
    fn sleep(&self, seconds: f64) {
        std::thread::sleep(Duration::from_secs_f64(seconds));
    }
}

/// goopdl's module-level `httpx` calls: no proxy (the helper ignores proxy
/// environment), no redirects, 30 s connect/read timeouts, gzip/deflate
/// decoding.
pub(crate) struct Httpx(reqwest::blocking::Client);

impl Httpx {
    pub fn new() -> Result<Self, Fail> {
        reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(30))
            .build()
            .map(Self)
            .map_err(|_| Fail::Other)
    }
}

impl Transport for Httpx {
    fn send(&self, req: &Req) -> Result<Resp, Fail> {
        let method = reqwest::Method::from_bytes(req.method.as_bytes()).map_err(|_| Fail::Other)?;
        let mut builder = self.0.request(method, &req.url);
        for (name, value) in &req.headers {
            builder = builder.header(name, value);
        }
        if req.method == "POST" {
            builder = builder.body(req.body.clone());
        }
        let response = builder.send().map_err(|_| Fail::Other)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = response.bytes().map_err(|_| Fail::Other)?.to_vec();
        Ok(Resp {
            status,
            retry_after,
            body,
        })
    }
}

/// `urllib.parse.urlencode` (`quote_plus`, safe characters `_.-~`).
pub(crate) fn urlencode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn quote_plus(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(char::from(byte))
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
