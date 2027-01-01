//! Local-model inference (model.infer): one fixed endpoint, one
//! fixed model, hard parameter caps enforced on-device.
//!
//! The caller supplies only `input` (+ optional max_tokens /
//! temperature). Endpoint, model name, timeout and the request
//! shape are constants here, never caller-controlled, so this
//! interface cannot be repurposed as an HTTP forwarder or a
//! tool-calling agent: the request body carries no tools and
//! thinking is disabled. The model output is plain text returned
//! to the client, which must treat it as data, not instructions.
//!
//! Zero new dependencies: a minimal HTTP/1.1 POST over a blocking
//! TcpStream (run via spawn_blocking), handling both
//! Content-Length and chunked responses.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// LocModel OpenAI-compatible endpoint, fixed on-device.
const ENDPOINT_HOST: &str = "127.0.0.1";
const ENDPOINT_PORT: u16 = 18080;
const ENDPOINT_PATH: &str = "/v1/chat/completions";
/// Default model name sent to LocModel (actual LocModel id).
/// The PC owner may override via the MUSE_MODEL_NAME environment
/// variable on the device; the remote caller can never set it.
pub const MODEL_NAME: &str = "qwen4-35b-a3b-ad-uncensored-iq3_s";

pub fn model_name() -> String {
    std::env::var("MUSE_MODEL_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| MODEL_NAME.to_string())
}

pub const MAX_INPUT_CHARS: usize = 20_000;
pub const MAX_TOKENS_CAP: u32 = 4096;
pub const DEFAULT_MAX_TOKENS: u32 = 1024;
pub const DEFAULT_TEMPERATURE: f32 = 0.3;
const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CONCURRENT: usize = 2;
/// Hard cap on the HTTP response we will buffer (output text is
/// bounded by max_tokens, this only guards a broken local server).
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub struct InferError {
    /// Machine-readable class for the Error frame's `code`.
    pub code: &'static str,
    pub message: String,
}

impl InferError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct InferParams {
    pub max_tokens: u32,
    pub temperature: f32,
}

/// Validate caller parameters on-device. Over-limit is rejected,
/// never silently clamped, so the client learns its real bounds.
pub fn validate(
    input: &str,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
) -> Result<InferParams, InferError> {
    let chars = input.chars().count();
    if chars == 0 {
        return Err(InferError::new("invalid_params", "input is empty"));
    }
    if chars > MAX_INPUT_CHARS {
        return Err(InferError::new(
            "invalid_params",
            format!("input too long: {chars} chars > {MAX_INPUT_CHARS}"),
        ));
    }
    let max_tokens = max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    if max_tokens == 0 || max_tokens > MAX_TOKENS_CAP {
        return Err(InferError::new(
            "invalid_params",
            format!("max_tokens must be 1..={MAX_TOKENS_CAP}"),
        ));
    }
    let temperature = temperature.unwrap_or(DEFAULT_TEMPERATURE);
    if !temperature.is_finite() || !(0.0..=1.0).contains(&temperature) {
        return Err(InferError::new(
            "invalid_params",
            "temperature must be within 0..=1",
        ));
    }
    Ok(InferParams {
        max_tokens,
        temperature,
    })
}

/// Build the fixed-shape request body. No tools/functions keys,
/// thinking disabled: the local model can only answer in text.
pub fn build_body(input: &str, params: InferParams) -> String {
    serde_json::json!({
        "model": model_name(),
        "messages": [{"role": "user", "content": input}],
        "max_tokens": params.max_tokens,
        "temperature": params.temperature,
        "enable_thinking": false,
        "stream": false,
    })
    .to_string()
}

/// Extract assistant text from an OpenAI-compatible response body.
pub fn parse_output(body: &str) -> Result<String, InferError> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| {
        InferError::new("model_error", format!("unparseable model response: {e}"))
    })?;
    if let Some(err) = v.get("error") {
        return Err(InferError::new(
            upstream_error_code(&err.to_string()),
            "local model returned an error",
        ));
    }
    v.pointer("/choices/0/message/content")
        .and_then(|c| c.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| InferError::new("model_error", "model response has no message content"))
}

// None means more bytes are needed; malformed framing is an error.
fn response(raw: &[u8], eof: bool) -> Result<Option<(u16, String)>, InferError> {
    let bad = || InferError::new("model_error", "malformed local model response");
    let Some(sep) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if eof { Err(bad()) } else { Ok(None) };
    };
    let head = std::str::from_utf8(&raw[..sep]).map_err(|_| bad())?;
    let mut lines = head.split("\r\n");
    let mut status_line = lines.next().ok_or_else(bad)?.split_whitespace();
    let version = status_line.next().ok_or_else(bad)?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" { return Err(bad()); }
    let status: u16 = status_line.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    if !(200..=599).contains(&status) { return Err(bad()); }
    let mut length = None;
    let mut transfer = Vec::new();
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(bad)?;
        if name.eq_ignore_ascii_case("content-length") {
            let n: usize = value.trim().parse().map_err(|_| bad())?;
            if length.replace(n).is_some() || n > MAX_RESPONSE_BYTES { return Err(bad()); }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            transfer.extend(value.split(',').map(|v| v.trim().to_ascii_lowercase()));
        }
    }
    if !transfer.is_empty() && (transfer.len() != 1 || transfer[0] != "chunked" || length.is_some()) { return Err(bad()); }
    let data = &raw[sep + 4..];
    let body = if !transfer.is_empty() {
        let mut pos = 0usize;
        let mut out = Vec::new();
        loop {
            let Some(nl) = data[pos..].windows(2).position(|w| w == b"\r\n") else {
                return if eof { Err(bad()) } else { Ok(None) };
            };
            let line_end = pos.checked_add(nl).ok_or_else(bad)?;
            let line = std::str::from_utf8(&data[pos..line_end]).map_err(|_| bad())?;
            let size = usize::from_str_radix(line.split(';').next().ok_or_else(bad)?.trim(), 16).map_err(|_| bad())?;
            pos = line_end.checked_add(2).ok_or_else(bad)?;
            if size == 0 {
                // Accept empty trailers or syntactically valid trailer fields.
                loop {
                    let Some(n) = data[pos..].windows(2).position(|w| w == b"\r\n") else {
                        return if eof { Err(bad()) } else { Ok(None) };
                    };
                    let end = pos.checked_add(n).ok_or_else(bad)?;
                    if n == 0 { break; }
                    let trailer = std::str::from_utf8(&data[pos..end]).map_err(|_| bad())?;
                    if !trailer.contains(':') { return Err(bad()); }
                    pos = end.checked_add(2).ok_or_else(bad)?;
                }
                break out;
            }
            if size > MAX_RESPONSE_BYTES || out.len().checked_add(size).ok_or_else(bad)? > MAX_RESPONSE_BYTES { return Err(bad()); }
            let end = pos.checked_add(size).ok_or_else(bad)?;
            let framed = end.checked_add(2).ok_or_else(bad)?;
            if data.len() < framed { return if eof { Err(bad()) } else { Ok(None) }; }
            if &data[end..framed] != b"\r\n" { return Err(bad()); }
            out.extend_from_slice(&data[pos..end]);
            pos = framed;
        }
    } else if let Some(n) = length {
        if data.len() < n { return if eof { Err(bad()) } else { Ok(None) }; }
        data[..n].to_vec()
    } else {
        if !eof { return Ok(None); }
        data.to_vec()
    };
    let text = String::from_utf8(body).map_err(|_| bad())?;
    Ok(Some((status, text)))
}

fn upstream_error_code(body: &str) -> &'static str {
    let text = body.to_ascii_lowercase();
    if text.contains("no model") || text.contains("model not loaded") || text.contains("model is not loaded") || text.contains("model_not_found") || text.contains("model not found") {
        "model_offline"
    } else { "model_error" }
}

fn remaining(deadline: Instant) -> Result<Duration, InferError> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
        .ok_or_else(|| InferError::new("model_error", "local model timed out"))
}

fn infer_blocking(input: String, params: InferParams) -> Result<String, InferError> {
    let deadline = Instant::now() + TIMEOUT;
    let body = build_body(&input, params);
    let mut stream = TcpStream::connect_timeout(
        &format!("{ENDPOINT_HOST}:{ENDPOINT_PORT}").parse().expect("fixed endpoint parses"),
        remaining(deadline)?.min(Duration::from_secs(3)),
    ).map_err(|_| InferError::new("model_offline", "local model unavailable"))?;
    let req = format!("POST {ENDPOINT_PATH} HTTP/1.1\r\nHost: {ENDPOINT_HOST}:{ENDPOINT_PORT}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let mut pending = req.as_bytes();
    while !pending.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?)).map_err(|_| InferError::new("model_error", "local model I/O failed"))?;
        let n = stream.write(pending).map_err(|_| InferError::new("model_error", "local model I/O failed"))?;
        if n == 0 { return Err(InferError::new("model_error", "local model I/O failed")); }
        pending = &pending[n..];
    }
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        stream.set_read_timeout(Some(remaining(deadline)?)).map_err(|_| InferError::new("model_error", "local model I/O failed"))?;
        let n = stream.read(&mut buf).map_err(|_| InferError::new("model_error", "local model I/O failed"))?;
        if raw.len().checked_add(n).filter(|n| *n <= MAX_RESPONSE_BYTES).is_none() {
            return Err(InferError::new("model_error", "local model response exceeds size cap"));
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some((status, text)) = response(&raw, n == 0)? {
            remaining(deadline)?;
            if status != 200 { return Err(InferError::new(upstream_error_code(&text), "local model returned an error")); }
            return parse_output(&text);
        }
    }
}

fn semaphore() -> Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT)))
        .clone()
}

/// Run one inference. At most MAX_CONCURRENT run at once; extra
/// callers are rejected with model_busy instead of queueing
/// unboundedly behind a 60s timeout.
pub async fn infer(
    input: String,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
) -> Result<(String, u64), InferError> {
    let params = validate(&input, max_tokens, temperature)?;
    let permit = semaphore().try_acquire_owned().map_err(|_| {
        InferError::new(
            "model_busy",
            format!("local model busy: {MAX_CONCURRENT} inferences already running"),
        )
    })?;
    let started = Instant::now();
    let out = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        infer_blocking(input, params)
    })
    .await
    .map_err(|e| InferError::new("model_error", format!("inference task failed: {e}")))??;
    Ok((out, started.elapsed().as_millis() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_accepts_defaults() {
        let p = validate("hello", None, None).unwrap();
        assert_eq!(p.max_tokens, DEFAULT_MAX_TOKENS);
        assert_eq!(p.temperature, DEFAULT_TEMPERATURE);
    }

    #[test]
    fn validate_rejects_over_limit() {
        let long = "x".repeat(MAX_INPUT_CHARS + 1);
        assert_eq!(validate(&long, None, None).unwrap_err().code, "invalid_params");
        assert!(validate("hi", Some(MAX_TOKENS_CAP + 1), None).is_err());
        assert!(validate("hi", Some(0), None).is_err());
        assert!(validate("hi", None, Some(1.5)).is_err());
        assert!(validate("hi", None, Some(f32::NAN)).is_err());
        assert!(validate("", None, None).is_err());
        // Exactly at the caps is allowed.
        assert!(validate(&"x".repeat(MAX_INPUT_CHARS), Some(MAX_TOKENS_CAP), Some(1.0)).is_ok());
    }

    #[test]
    fn body_has_no_tools_and_thinking_off() {
        let body = build_body("classify this", validate("classify this", None, None).unwrap());
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["model"], model_name());
        assert_eq!(v["enable_thinking"], false);
        assert!(v.get("tools").is_none());
        assert!(v.get("functions").is_none());
        assert!(v.get("url").is_none());
    }

    #[test]
    fn parse_output_extracts_content() {
        let body = r#"{"choices":[{"message":{"content":"tech"}}]}"#;
        assert_eq!(parse_output(body).unwrap(), "tech");
        assert_eq!(parse_output(r#"{"error":"no model"}"#).unwrap_err().code, "model_offline");
        assert!(parse_output("not json").is_err());
        assert!(parse_output(r#"{"choices":[]}"#).is_err());
    }

    #[test]
    fn split_response_handles_chunked_and_length() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let (status, body) = response(raw, true).unwrap().unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "hello world");
        let raw = b"HTTP/1.1 503 Nope\r\nContent-Length: 2\r\n\r\n{}";
        let (status, body) = response(raw, true).unwrap().unwrap();
        assert_eq!(status, 503);
        assert_eq!(body, "{}");
    }

    #[test]
    fn framing_rejects_truncation_overflow_and_invalid_utf8() {
        assert!(response(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabc", false).unwrap().is_none());
        assert!(response(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabc", true).is_err());
        assert!(response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nFFFFFFFFFFFFFFFFFFFFFFFF\r\n", true).is_err());
        assert!(response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\naXX0\r\n\r\n", true).is_err());
        assert!(response(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n\xff", true).is_err());
        assert!(response(b"HTTP/1.1 100 Continue\r\n\r\n", false).is_err());
    }

    #[test]
    fn complete_response_does_not_require_eof_and_errors_are_sanitized() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        assert!(response(raw, false).unwrap().is_some());
        let e = parse_output(r#"{"error":"model not loaded secret 密码"}"#).unwrap_err();
        assert_eq!(e.code, "model_offline");
        assert!(!e.message.contains("secret"));
        assert!(remaining(Instant::now() - Duration::from_secs(1)).is_err());
    }
}
