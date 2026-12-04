//! Minimal pure-Rust loopback-only HTTP/1.1 client (no TLS, no external HTTP crates).
//! Properly terminates reads by Content-Length or chunked EOF rather than waiting for peer close
//! (Chrome's CDP HTTP server keeps HTTP/1.1 connections open even with `Connection: close`).
use std::io;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const DEFAULT_MAX_RESPONSE_BODY_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum LocalHttpError {
    #[error("non-loopback host is forbidden: {0}")]
    NonLoopback(String),
    #[error("connection/io error: {0}")]
    Io(#[from] io::Error),
    #[error("request timed out after {0} ms")]
    Timeout(u64),
    #[error("HTTP response body exceeds the configured {limit} byte limit")]
    ResponseTooLarge { limit: usize },
    #[error("malformed HTTP response: {0}")]
    Protocol(String),
    #[error("invalid HTTP request header: {0}")]
    InvalidHeader(String),
    #[error("HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct LocalHttpResponse {
    pub status: u16,
    pub body: String,
}

pub fn validate_loopback_host(host: &str) -> Result<(), LocalHttpError> {
    if matches!(host, "127.0.0.1" | "localhost") {
        Ok(())
    } else {
        Err(LocalHttpError::NonLoopback(host.to_owned()))
    }
}

pub async fn request_raw(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<LocalHttpResponse, LocalHttpError> {
    request_raw_with_limit(
        port,
        method,
        path,
        body,
        timeout,
        DEFAULT_MAX_RESPONSE_BODY_BYTES,
    )
    .await
}

pub async fn request_raw_with_limit(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
    max_response_body_bytes: usize,
) -> Result<LocalHttpResponse, LocalHttpError> {
    request_raw_with_headers(
        port,
        method,
        path,
        &[],
        body,
        timeout,
        max_response_body_bytes,
    )
    .await
}

/// Send a bounded request to the IPv4 loopback interface with caller-selected safe headers.
pub async fn request_raw_with_headers(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: Option<&str>,
    timeout: Duration,
    max_response_body_bytes: usize,
) -> Result<LocalHttpResponse, LocalHttpError> {
    validate_request_method(method)?;
    if headers.len() > 64 {
        return Err(LocalHttpError::InvalidHeader(
            "too many request headers".to_owned(),
        ));
    }
    let mut seen_headers = std::collections::BTreeSet::new();
    let mut header_bytes = 0usize;
    for (name, value) in headers {
        validate_request_header(name, value)?;
        if !seen_headers.insert(name.to_ascii_lowercase()) {
            return Err(LocalHttpError::InvalidHeader(format!(
                "duplicate header {name:?}"
            )));
        }
        header_bytes = header_bytes
            .saturating_add(name.len())
            .saturating_add(value.len());
    }
    if header_bytes > 16 * 1024 {
        return Err(LocalHttpError::InvalidHeader(
            "request headers exceed 16 KiB".to_owned(),
        ));
    }
    let timeout_ms = timeout.as_millis() as u64;
    let fut = async move {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let mut raw_req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAccept: application/json\r\n"
        );
        let has_content_type = headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"));
        for (name, value) in headers {
            raw_req.push_str(name);
            raw_req.push_str(": ");
            raw_req.push_str(value);
            raw_req.push_str("\r\n");
        }
        if let Some(body) = body {
            if !has_content_type {
                raw_req.push_str("Content-Type: application/json\r\n");
            }
            raw_req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        } else {
            raw_req.push_str("\r\n");
        }
        stream.write_all(raw_req.as_bytes()).await?;
        stream.flush().await?;

        read_http_response(&mut stream, max_response_body_bytes, method == "HEAD").await
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| LocalHttpError::Timeout(timeout_ms))?
}

fn validate_request_method(method: &str) -> Result<(), LocalHttpError> {
    if matches!(method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD") {
        Ok(())
    } else {
        Err(LocalHttpError::InvalidHeader(
            "unsupported method".to_owned(),
        ))
    }
}

fn validate_request_header(name: &str, value: &str) -> Result<(), LocalHttpError> {
    let token = |byte: u8| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
    };
    if name.is_empty() || !name.bytes().all(token) {
        return Err(LocalHttpError::InvalidHeader(format!(
            "invalid header name {name:?}"
        )));
    }
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "host" | "connection" | "content-length" | "transfer-encoding"
    ) {
        return Err(LocalHttpError::InvalidHeader(format!(
            "header {name:?} is managed by the client"
        )));
    }
    if !value.is_ascii()
        || value.bytes().any(|byte| {
            byte == 0
                || byte == b'\r'
                || byte == b'\n'
                || (byte < b' ' && byte != b'\t')
                || byte == 0x7f
        })
    {
        return Err(LocalHttpError::InvalidHeader(format!(
            "header {name:?} contains unsupported characters"
        )));
    }
    Ok(())
}

async fn read_http_response(
    stream: &mut TcpStream,
    max_response_body_bytes: usize,
    head_only: bool,
) -> Result<LocalHttpResponse, LocalHttpError> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];

    // 1. Read until end of HTTP headers (\r\n\r\n).
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(LocalHttpError::Protocol(
                "connection closed before HTTP headers completed".into(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Err(LocalHttpError::Protocol(
                "HTTP headers exceed 64 KiB".into(),
            ));
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| LocalHttpError::Protocol("missing HTTP status code".into()))?;
    if head_only {
        return Ok(LocalHttpResponse {
            status,
            body: String::new(),
        });
    }

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in head.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            if lower == "content-length" {
                content_length = val.trim().parse::<usize>().ok();
            } else if lower == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        }
    }

    let body_start = header_end + 4;
    if let Some(len) = content_length {
        if len > max_response_body_bytes {
            return Err(LocalHttpError::ResponseTooLarge {
                limit: max_response_body_bytes,
            });
        }
        let target = body_start.saturating_add(len);
        while buf.len() < target {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let end = target.min(buf.len());
        return Ok(LocalHttpResponse {
            status,
            body: String::from_utf8_lossy(&buf[body_start..end]).into_owned(),
        });
    }

    if is_chunked {
        loop {
            if let Some(decoded) = try_decode_chunked(&buf[body_start..], max_response_body_bytes)?
            {
                return Ok(LocalHttpResponse {
                    status,
                    body: decoded,
                });
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            if buf.len().saturating_sub(body_start).saturating_add(n)
                > max_response_body_bytes.saturating_add(64 * 1024)
            {
                return Err(LocalHttpError::ResponseTooLarge {
                    limit: max_response_body_bytes,
                });
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = try_decode_chunked(&buf[body_start..], max_response_body_bytes)?
            .ok_or_else(|| LocalHttpError::Protocol("truncated chunked response".into()))?;
        return Ok(LocalHttpResponse { status, body });
    }

    // Fallback: read until peer closes connection.
    if buf.len().saturating_sub(body_start) > max_response_body_bytes {
        return Err(LocalHttpError::ResponseTooLarge {
            limit: max_response_body_bytes,
        });
    }
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_sub(body_start).saturating_add(n) > max_response_body_bytes {
            return Err(LocalHttpError::ResponseTooLarge {
                limit: max_response_body_bytes,
            });
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(LocalHttpResponse {
        status,
        body: String::from_utf8_lossy(&buf[body_start..]).into_owned(),
    })
}

pub async fn get_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let resp = request_raw(port, "GET", path, None, timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

pub async fn post_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    payload: &Value,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let encoded = serde_json::to_string(payload)?;
    let resp = request_raw(port, "POST", path, Some(&encoded), timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

pub async fn put_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let resp = request_raw(port, "PUT", path, None, timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

fn try_decode_chunked(
    mut input: &[u8],
    max_response_body_bytes: usize,
) -> Result<Option<String>, LocalHttpError> {
    let mut out = Vec::new();
    while let Some(pos) = input.windows(2).position(|w| w == b"\r\n") {
        let size_str = std::str::from_utf8(&input[..pos])
            .map_err(|_| LocalHttpError::Protocol("invalid chunk size UTF-8".into()))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| LocalHttpError::Protocol(format!("invalid chunk size '{size_str}'")))?;
        input = &input[pos + 2..];
        if size == 0 {
            if input.starts_with(b"\r\n") || input.windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(Some(String::from_utf8_lossy(&out).into_owned()));
            }
            return Ok(None);
        }
        if out.len().saturating_add(size) > max_response_body_bytes {
            return Err(LocalHttpError::ResponseTooLarge {
                limit: max_response_body_bytes,
            });
        }
        let framed_size = size.saturating_add(2);
        if input.len() < framed_size {
            return Ok(None);
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn request_headers_are_validated_and_protected_headers_cannot_be_overridden() {
        assert!(validate_request_header("X-Trace", "ok").is_ok());
        for (name, value) in [
            ("Bad Name", "x"),
            ("Host", "attacker"),
            ("connection", "keep-alive"),
            ("Content-Length", "0"),
            ("Transfer-Encoding", "chunked"),
            ("X-Test", "ok\r\nInjected: yes"),
            ("X-Test", "nul\0value"),
        ] {
            assert!(validate_request_header(name, value).is_err(), "{name:?}");
        }
        assert!(validate_request_method("GET").is_ok());
        assert!(validate_request_method("TRACE").is_err());
    }

    #[test]
    fn chunked_response_limit_is_enforced() {
        assert!(matches!(
            try_decode_chunked(b"4\r\ndata\r\n0\r\n\r\n", 3),
            Err(LocalHttpError::ResponseTooLarge { limit: 3 })
        ));
    }

    #[tokio::test]
    async fn controlled_request_sends_custom_headers_and_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut block = [0u8; 1024];
            loop {
                let read = stream.read(&mut block).await.unwrap();
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&block[..read]);
                if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8(bytes).unwrap();
            assert!(
                request.starts_with("POST /submit HTTP/1.1\r\n"),
                "{request:?}"
            );
            assert!(request.contains("X-Trace: ok\r\n"), "{request:?}");
            assert!(
                request.contains("Content-Type: text/plain\r\n"),
                "{request:?}"
            );
            assert!(request.ends_with("payload"), "{request:?}");
            let body = "accepted";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let response = request_raw_with_headers(
            port,
            "POST",
            "/submit",
            &[
                ("X-Trace".to_owned(), "ok".to_owned()),
                ("Content-Type".to_owned(), "text/plain".to_owned()),
            ],
            Some("payload"),
            Duration::from_secs(2),
            1024,
        )
        .await
        .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "accepted");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn content_length_response_does_not_wait_for_keepalive_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = stream.read(&mut req_buf).await;
            let body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            // Deliberately keep socket open like Chrome's CDP HTTP server.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let val: Value = get_json(port, "/json/version", Duration::from_millis(500))
            .await
            .unwrap();
        assert_eq!(val["ok"], true);
        server.abort();
    }
}
