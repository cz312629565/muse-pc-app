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
/// Fixed model name sent to LocModel.
pub const MODEL_NAME: &str = "qwen4";

pub const MAX_INPUT_CHARS: usize = 20_000;
pub const MAX_TOKENS_CAP: u32 = 4096;
pub const DEFAULT_MAX_TOKENS: u32 = 1024;
pub const DEFAULT_TEMPERATURE: f32 = 0.3;
const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CONCURRENT: usize = 2;
/// Hard cap on the HTTP response we will buffer (output text is
/// bounded by max_tokens, this only guards a broken local server).
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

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
        "model": MODEL_NAME,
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
            "model_error",
            format!("local model returned error: {err}"),
        ));
    }
    v.pointer("/choices/0/message/content")
        .and_then(|c| c.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| InferError::new("model_error", "model response has no message content"))
}

/// Decode an HTTP/1.1 chunked transfer body.
fn decode_chunked(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = raw;
    loop {
        let nl = rest.windows(2).position(|w| w == b"\r\n")?;
        let size_str = std::str::from_utf8(&rest[..nl]).ok()?.trim();
        let size = usize::from_str_radix(size_str.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[nl + 2..];
        if size == 0 {
            return Some(out);
        }
        if rest.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

/// Split a raw HTTP response into (status, body text).
fn split_response(raw: &[u8]) -> Result<(u16, String), InferError> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| InferError::new("model_error", "malformed HTTP response from local model"))?;
    let head = String::from_utf8_lossy(&raw[..sep]).to_lowercase();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| InferError::new("model_error", "malformed HTTP status from local model"))?;
    let body_raw = &raw[sep + 4..];
    let body = if head.contains("transfer-encoding: chunked") {
        decode_chunked(body_raw)
            .ok_or_else(|| InferError::new("model_error", "malformed chunked model response"))?
    } else {
        body_raw.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

fn infer_blocking(input: String, params: InferParams) -> Result<String, InferError> {
    let body = build_body(&input, params);
    let mut stream = TcpStream::connect_timeout(
        &format!("{ENDPOINT_HOST}:{ENDPOINT_PORT}")
            .parse()
            .expect("fixed endpoint parses"),
        Duration::from_secs(3),
    )
    .map_err(|e| {
        InferError::new(
            "model_offline",
            format!("local model not reachable at {ENDPOINT_HOST}:{ENDPOINT_PORT}: {e}"),
        )
    })?;
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    let _ = stream.set_write_timeout(Some(TIMEOUT));
    let req = format!(
        "POST {ENDPOINT_PATH} HTTP/1.1\r\nHost: {ENDPOINT_HOST}:{ENDPOINT_PORT}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).map_err(|e| {
        InferError::new("model_offline", format!("writing to local model failed: {e}"))
    })?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > MAX_RESPONSE_BYTES {
                    return Err(InferError::new(
                        "model_error",
                        "local model response exceeds size cap",
                    ));
                }
            }
            Err(e) => {
                return Err(InferError::new(
                    "model_error",
                    format!("reading local model response failed: {e}"),
                ))
            }
        }
    }
    let (status, text) = split_response(&raw)?;
    if status != 200 {
        // A reachable server that refuses (model not loaded etc.)
        // is model_error; only connect failure is model_offline.
        return Err(InferError::new(
            "model_error",
            format!("local model HTTP {status}: {}", &text[..text.len().min(300)]),
        ));
    }
    parse_output(&text)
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
        assert_eq!(v["model"], MODEL_NAME);
        assert_eq!(v["enable_thinking"], false);
        assert!(v.get("tools").is_none());
        assert!(v.get("functions").is_none());
        assert!(v.get("url").is_none());
    }

    #[test]
    fn parse_output_extracts_content() {
        let body = r#"{"choices":[{"message":{"content":"tech"}}]}"#;
        assert_eq!(parse_output(body).unwrap(), "tech");
        assert_eq!(parse_output(r#"{"error":"no model"}"#).unwrap_err().code, "model_error");
        assert!(parse_output("not json").is_err());
        assert!(parse_output(r#"{"choices":[]}"#).is_err());
    }

    #[test]
    fn split_response_handles_chunked_and_length() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let (status, body) = split_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "hello world");
        let raw = b"HTTP/1.1 503 Nope\r\nContent-Length: 2\r\n\r\n{}";
        let (status, body) = split_response(raw).unwrap();
        assert_eq!(status, 503);
        assert_eq!(body, "{}");
    }
}
