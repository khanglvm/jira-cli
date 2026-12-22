use crate::errors::{AppError, AppResult};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::time::Duration;
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(not(unix))]
use tokio::net::TcpStream;

#[cfg(unix)]
type DaemonStream = UnixStream;
#[cfg(not(unix))]
type DaemonStream = TcpStream;

async fn connect_daemon(socket_path: &Path, connect_timeout_ms: u64) -> AppResult<DaemonStream> {
    #[cfg(unix)]
    {
        tokio::time::timeout(
            Duration::from_millis(connect_timeout_ms),
            UnixStream::connect(socket_path),
        )
        .await
        .map_err(|_| AppError::cli_code("Daemon connection timed out", "DAEMON_UNAVAILABLE"))?
        .map_err(|e| {
            AppError::cli_code(
                format!("Daemon unavailable at {}: {e}", socket_path.display()),
                "DAEMON_UNAVAILABLE",
            )
        })
    }
    #[cfg(not(unix))]
    {
        let addr = std::fs::read_to_string(socket_path)
            .map_err(|e| {
                AppError::cli_code(
                    format!("Daemon unavailable at {}: {e}", socket_path.display()),
                    "DAEMON_UNAVAILABLE",
                )
            })?
            .trim()
            .to_string();
        tokio::time::timeout(
            Duration::from_millis(connect_timeout_ms),
            TcpStream::connect(&addr),
        )
        .await
        .map_err(|_| AppError::cli_code("Daemon connection timed out", "DAEMON_UNAVAILABLE"))?
        .map_err(|e| {
            AppError::cli_code(
                format!("Daemon unavailable at {addr}: {e}"),
                "DAEMON_UNAVAILABLE",
            )
        })
    }
}

pub async fn unix_request_json(
    socket_path: &Path,
    method: Method,
    uri: &str,
    body: Option<Value>,
    timeout_ms: u64,
) -> AppResult<Value> {
    let stream = connect_daemon(socket_path, timeout_ms.min(500)).await?;

    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| AppError::cli_code(format!("Daemon handshake failed: {e}"), "DAEMON_UNAVAILABLE"))?;

    tokio::spawn(async move {
        let _ = conn.await;
    });

    let payload_bytes = match body {
        Some(v) => Bytes::from(serde_json::to_vec(&v)?),
        None => Bytes::new(),
    };

    let mut req_builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("Host", "localhost")
        .header("Accept", "application/json");
    if !payload_bytes.is_empty() {
        req_builder = req_builder.header("Content-Type", "application/json");
    }
    let req = req_builder
        .body(Full::new(payload_bytes))
        .map_err(|e| AppError::generic(format!("Failed building IPC request: {e}")))?;

    let resp = tokio::time::timeout(Duration::from_millis(timeout_ms), sender.send_request(req))
        .await
        .map_err(|_| AppError::jira_api(format!("Request timeout after {timeout_ms}ms"), 408, None))?
        .map_err(|e| AppError::generic(format!("Daemon request failed: {e}")))?;

    let status = resp.status();
    let collected = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| AppError::generic(format!("Failed reading daemon response: {e}")))?
        .to_bytes();

    let parsed: Value = serde_json::from_slice(&collected).unwrap_or_else(|_| {
        json!({
            "ok": false,
            "error": "Error",
            "message": String::from_utf8_lossy(&collected).to_string(),
        })
    });

    if !status.is_success() || parsed.get("ok") == Some(&Value::Bool(false)) {
        let msg = parsed
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Daemon request failed")
            .to_string();
        let err_name = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Error");
        if err_name == "JiraApiError" || parsed.get("statusCode").is_some() {
            let code = parsed
                .get("statusCode")
                .and_then(Value::as_u64)
                .map(|n| n as u16)
                .unwrap_or_else(|| status.as_u16());
            return Err(AppError::jira_api(msg, code, Some(parsed)));
        }
        if err_name == "CliError" {
            return Err(AppError::Cli {
                message: msg,
                details: parsed.get("details").cloned(),
                exit_code: 1,
            });
        }
        return Err(AppError::generic(msg));
    }

    Ok(parsed)
}

pub async fn ping_socket(socket_path: &Path) -> AppResult<Value> {
    unix_request_json(socket_path, Method::GET, "/v1/health", None, 1_500).await
}

/// Streams NDJSON lines from `/v1/events/stream?...&format=ndjson` straight to stdout.
/// Optionally stops after `max_events` events or `timeout_secs` seconds (handy for bounded consumers and E2E tests!).
pub async fn stream_ndjson_to_stdout(
    socket_path: &Path,
    query_string: &str,
    max_events: Option<usize>,
    timeout_secs: Option<u64>,
) -> AppResult<usize> {
    let stream = connect_daemon(socket_path, 500).await?;

    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| AppError::cli_code(format!("Daemon handshake failed: {e}"), "DAEMON_UNAVAILABLE"))?;

    tokio::spawn(async move {
        let _ = conn.await;
    });

    let uri = format!("/v1/events/stream?{query_string}");
    let req = Request::builder()
        .method(Method::GET)
        .uri(&uri)
        .header("Host", "localhost")
        .header("Accept", "application/x-ndjson")
        .body(Full::new(Bytes::new()))
        .map_err(|e| AppError::generic(format!("Failed building stream request: {e}")))?;

    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| AppError::generic(format!("Daemon stream failed: {e}")))?;

    if !resp.status().is_success() {
        return Err(AppError::generic(format!(
            "Daemon stream returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    let mut body = resp.into_body();
    let mut buf = String::new();
    let mut count = 0usize;
    let deadline = timeout_secs.map(|s| tokio::time::Instant::now() + Duration::from_secs(s));

    loop {
        let next_frame = if let Some(dl) = deadline {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            match tokio::time::timeout(rem, body.frame()).await {
                Ok(f) => f,
                Err(_) => break,
            }
        } else {
            body.frame().await
        };

        let Some(frame_res) = next_frame else {
            break;
        };
        let frame = frame_res.map_err(|e| AppError::generic(format!("Stream read error: {e}")))?;
        if let Some(data) = frame.data_ref() {
            buf.push_str(&String::from_utf8_lossy(data));
            while let Some(pos) = buf.find('\n') {
                let line = buf[..pos].to_string();
                buf.drain(..=pos);
                if !line.trim().is_empty() {
                    let mut stdout = std::io::stdout().lock();
                    writeln!(stdout, "{line}")?;
                    stdout.flush()?;
                    count += 1;
                    if max_events.is_some_and(|max| count >= max) {
                        return Ok(count);
                    }
                }
            }
        }
    }
    Ok(count)
}

/// Attempts to invoke a tool through the running daemon for warm connection pooling
/// and single-flight deduplication. Returns `Ok(None)` when daemon is unreachable so
/// the CLI falls back seamlessly to direct execution.
pub async fn try_daemon_invoke(
    socket_path: &Path,
    config_path: &Path,
    profile: Option<&str>,
    tool: &str,
    args: &Value,
    perform_action: bool,
    no_cache: bool,
    cache_dir: &Path,
    cache_ttl_days: i64,
) -> AppResult<Option<Value>> {
    if !socket_path.exists() {
        return Ok(None);
    }
    let body = json!({
        "tool": tool,
        "args": args,
        "performAction": perform_action,
        "configPath": config_path.to_string_lossy(),
        "profile": profile,
        "noCache": no_cache,
        "cacheDir": cache_dir.to_string_lossy(),
        "cacheTtlDays": cache_ttl_days,
    });
    match unix_request_json(socket_path, Method::POST, "/v1/invoke", Some(body), 120_000).await {
        Ok(resp) => Ok(Some(
            resp.get("result").cloned().unwrap_or(Value::Null),
        )),
        Err(AppError::Cli { details: Some(ref d), .. })
            if d.get("code").and_then(Value::as_str) == Some("DAEMON_UNAVAILABLE") =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
