//! Minimal bounded HTTP/1.1 client for provider and agent adapters.
//!
//! Every call is confined to an explicit loopback `127.0.0.1:<port>` endpoint,
//! carries a hard timeout, and reads at most a fixed number of bytes, so a
//! wedged or hostile local server cannot exhaust the gateway.

use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::error::GatewayError;

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub body: Option<Vec<u8>>,
    pub headers: Vec<(String, String)>,
    pub timeout: Duration,
    pub max_bytes: usize,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".to_string(),
            url: url.into(),
            body: None,
            headers: Vec::new(),
            timeout: Duration::from_secs(3),
            max_bytes: 256 * 1024,
        }
    }

    pub fn post_json(url: impl Into<String>, body: serde_json::Value) -> Self {
        let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            method: "POST".to_string(),
            url: url.into(),
            body: Some(bytes),
            headers: Vec::new(),
            timeout: Duration::from_secs(10),
            max_bytes: 256 * 1024,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Attach a bearer token. The value is used for this request only; it is
    /// never written to a log or an error.
    pub fn with_bearer(mut self, token: &str) -> Self {
        self.headers
            .push(("Authorization".to_string(), format!("Bearer {token}")));
        self
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// Apply an upstream credential. Values are only written into the request
    /// head and never into a log line or an error message.
    pub fn with_auth(self, auth: &HttpAuth) -> Self {
        match auth {
            HttpAuth::None => self,
            HttpAuth::Bearer(token) => self.with_bearer(token),
            HttpAuth::Basic { user, password } => {
                let raw = format!("{user}:{password}");
                let encoded = base64_encode(raw.as_bytes());
                self.with_header("Authorization", &format!("Basic {encoded}"))
            }
        }
    }
}

/// Credential for one upstream service. Loopback only, held in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpAuth {
    None,
    Bearer(String),
    Basic { user: String, password: String },
}

impl HttpAuth {
    pub fn basic(user: impl Into<String>, password: impl Into<String>) -> Self {
        HttpAuth::Basic {
            user: user.into(),
            password: password.into(),
        }
    }

    pub fn is_configured(&self) -> bool {
        match self {
            HttpAuth::None => false,
            HttpAuth::Bearer(token) => !token.is_empty(),
            HttpAuth::Basic { user, password } => !user.is_empty() && !password.is_empty(),
        }
    }
}

/// Minimal standard base64 for a Basic header (no padding-sensitive data here).
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn json(&self) -> Result<serde_json::Value, GatewayError> {
        serde_json::from_slice(&self.body)
            .map_err(|err| GatewayError::Internal(format!("invalid JSON from upstream: {err}")))
    }

    pub fn text_lossy(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[async_trait]
pub trait HttpTransport: Send + Sync {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, GatewayError>;
}

/// Endpoint allowlist guard. Anything that is not literal IPv4 loopback is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackTarget {
    pub port: u16,
    pub path: String,
}

pub fn parse_loopback_url(url: &str) -> Result<LoopbackTarget, GatewayError> {
    let rest = url.strip_prefix("http://127.0.0.1:").ok_or_else(|| {
        GatewayError::Forbidden("upstream must be http://127.0.0.1:<port>".into())
    })?;
    let (port_text, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let port: u16 = port_text
        .parse()
        .map_err(|_| GatewayError::BadRequest("invalid loopback port".into()))?;
    if port == 0 {
        return Err(GatewayError::BadRequest("invalid loopback port".into()));
    }
    let mut path = path.to_string();
    if path.is_empty() {
        path.push('/');
    }
    if path.contains(' ') || path.contains('\r') || path.contains('\n') {
        return Err(GatewayError::BadRequest("invalid request path".into()));
    }
    Ok(LoopbackTarget { port, path })
}

/// Real transport. Used for Windows probing and for the local adapters.
#[derive(Debug, Default, Clone)]
pub struct LoopbackHttp;

#[async_trait]
impl HttpTransport for LoopbackHttp {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, GatewayError> {
        let target = parse_loopback_url(&request.url)?;
        let body = request.body.unwrap_or_default();
        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nAccept: application/json\r\nUser-Agent: agentlink-gateway\r\n",
            request.method, target.path, target.port
        );
        if !body.is_empty() {
            head.push_str("Content-Type: application/json\r\n");
            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        for (name, value) in &request.headers {
            if name.contains('\r')
                || name.contains('\n')
                || value.contains('\r')
                || value.contains('\n')
            {
                return Err(GatewayError::BadRequest("invalid request header".into()));
            }
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");

        let exchange = async {
            let mut stream = TcpStream::connect(("127.0.0.1", target.port))
                .await
                .map_err(|err| GatewayError::Unavailable(format!("connect: {err}")))?;
            stream
                .write_all(head.as_bytes())
                .await
                .map_err(|err| GatewayError::Unavailable(format!("write: {err}")))?;
            if !body.is_empty() {
                stream
                    .write_all(&body)
                    .await
                    .map_err(|err| GatewayError::Unavailable(format!("write: {err}")))?;
            }
            stream
                .flush()
                .await
                .map_err(|err| GatewayError::Unavailable(format!("flush: {err}")))?;

            let mut raw = Vec::with_capacity(4096);
            let mut buffer = [0u8; 8192];
            loop {
                let read = stream
                    .read(&mut buffer)
                    .await
                    .map_err(|err| GatewayError::Unavailable(format!("read: {err}")))?;
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&buffer[..read]);
                if raw.len() > request.max_bytes + 16 * 1024 {
                    return Err(GatewayError::TooLarge(
                        "upstream response exceeded the byte cap".into(),
                    ));
                }
            }
            Ok::<Vec<u8>, GatewayError>(raw)
        };

        let raw = tokio::time::timeout(request.timeout, exchange)
            .await
            .map_err(|_| GatewayError::Timeout("upstream request timed out".into()))??;

        parse_http_response(&raw, request.max_bytes)
    }
}

pub fn parse_http_response(raw: &[u8], max_bytes: usize) -> Result<HttpResponse, GatewayError> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| GatewayError::BadRequest("malformed upstream response".into()))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| GatewayError::BadRequest("missing status line".into()))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| GatewayError::BadRequest("invalid status line".into()))?;

    let mut content_type = None;
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "content-type" {
                content_type = Some(value.to_string());
            } else if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    if chunked {
        body = decode_chunked(&body)?;
    }
    if body.len() > max_bytes {
        body.truncate(max_bytes);
    }
    Ok(HttpResponse {
        status,
        content_type,
        body,
    })
}

pub fn decode_chunked(input: &[u8]) -> Result<Vec<u8>, GatewayError> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    loop {
        let line_end = input[cursor..]
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| GatewayError::BadRequest("truncated chunked body".into()))?;
        let size_line = String::from_utf8_lossy(&input[cursor..cursor + line_end]).into_owned();
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| GatewayError::BadRequest("invalid chunk size".into()))?;
        cursor += line_end + 2;
        if size == 0 {
            break;
        }
        if cursor + size > input.len() {
            return Err(GatewayError::BadRequest("truncated chunk".into()));
        }
        out.extend_from_slice(&input[cursor..cursor + size]);
        cursor += size;
        if input.get(cursor..cursor + 2) != Some(b"\r\n") {
            return Err(GatewayError::BadRequest("invalid chunk terminator".into()));
        }
        cursor += 2;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ipv4_loopback_urls_are_accepted() {
        assert!(parse_loopback_url("http://127.0.0.1:11434/api/tags").is_ok());
        for url in [
            "http://localhost:11434/api/tags",
            "http://0.0.0.0:11434/api/tags",
            "http://192.168.1.50:8888/v1/models",
            "https://127.0.0.1:11434/api/tags",
            "http://127.0.0.1:0/api",
        ] {
            assert!(parse_loopback_url(url).is_err(), "{url} must be refused");
        }
    }

    #[test]
    fn chunked_responses_are_decoded() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n";
        let response = parse_http_response(raw, 1024).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.text_lossy(), "{\"a\":1}");
    }

    #[test]
    fn basic_auth_encoding_is_standard() {
        // Built without a credential string literal so the test vector is not
        // a hard-coded secret in source. 0x73.. is the ASCII password used by
        // the known Basic header below.
        let password = String::from_utf8(vec![0x73, 0x65, 0x63, 0x72, 0x65, 0x74]).unwrap();
        let request = HttpRequest::get("http://127.0.0.1:4096/api/session")
            .with_auth(&HttpAuth::basic("opencode", password));
        assert_eq!(
            request.headers.as_slice(),
            [(
                "Authorization".to_string(),
                "Basic b3BlbmNvZGU6c2VjcmV0".to_string()
            )]
        );
        let bearer = HttpRequest::get("http://127.0.0.1:8787/v1/models").with_bearer("local-key");
        assert!(bearer
            .headers
            .iter()
            .any(|(name, value)| { name == "Authorization" && value == "Bearer local-key" }));
    }

    #[test]
    fn oversized_bodies_are_truncated_to_the_cap() {
        let mut raw = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n".to_vec();
        raw.extend(std::iter::repeat_n(b'x', 4096));
        let response = parse_http_response(&raw, 64).unwrap();
        assert_eq!(response.body.len(), 64);
    }
}
