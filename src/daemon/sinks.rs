use crate::daemon::diff::{event_matches_filter, event_matches_subscription};
use crate::daemon::store::{DaemonStore, JiraEvent, Sink, Subscription};
use crate::errors::{AppError, AppResult};
use chrono::Utc;
use reqwest::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::broadcast;

pub fn spawn_sink_dispatcher(
    store: Arc<Mutex<DaemonStore>>,
    mut rx: broadcast::Receiver<JiraEvent>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let http = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default();

    tokio::spawn(async move {
        // Per-sink pending event batches + earliest flush deadline
        let mut pending: HashMap<String, (Vec<JiraEvent>, tokio::time::Instant)> = HashMap::new();
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                res = rx.recv() => {
                    match res {
                        Ok(event) => {
                            let (sinks, subs) = {
                                let guard = store.lock().unwrap();
                                (
                                    guard.list_sinks().unwrap_or_default(),
                                    guard.list_subscriptions().unwrap_or_default(),
                                )
                            };
                            let sub_map: HashMap<String, Subscription> =
                                subs.into_iter().map(|s| (s.id.clone(), s)).collect();

                            for sink in sinks {
                                if !sink.enabled {
                                    continue;
                                }
                                if let Some(ref sub_id) = sink.subscription_id {
                                    let Some(sub) = sub_map.get(sub_id) else {
                                        continue;
                                    };
                                    if !event_matches_subscription(&event, sub) {
                                        continue;
                                    }
                                }
                                if !event_matches_filter(&event, &sink.filter) {
                                    continue;
                                }
                                let now = tokio::time::Instant::now();
                                let deadline = now + Duration::from_millis(sink.debounce_ms);
                                let entry = pending
                                    .entry(sink.id.clone())
                                    .or_insert_with(|| (Vec::new(), deadline));
                                entry.0.push(event.clone());
                                if entry.0.len() >= sink.max_batch {
                                    entry.1 = now;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            // Events remain safely in SQLite; sinks catch up on next delivery or replay.
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = tick.tick() => {
                    let now = tokio::time::Instant::now();
                    let due_ids: Vec<String> = pending
                        .iter()
                        .filter(|(_, (evts, deadline))| !evts.is_empty() && *deadline <= now)
                        .map(|(id, _)| id.clone())
                        .collect();

                    for sink_id in due_ids {
                        let Some((events, _)) = pending.remove(&sink_id) else {
                            continue;
                        };
                        let sink_opt = {
                            let guard = store.lock().unwrap();
                            guard.get_sink(&sink_id).ok().flatten()
                        };
                        let Some(sink) = sink_opt else {
                            continue;
                        };
                        if !sink.enabled {
                            continue;
                        }
                        let store_clone = Arc::clone(&store);
                        let http_clone = http.clone();
                        tokio::spawn(async move {
                            let last_seq = events.last().map(|e| e.seq).unwrap_or(0);
                            match deliver_with_retries(&http_clone, &sink, &events).await {
                                Ok(_) => {
                                    let guard = store_clone.lock().unwrap();
                                    let _ = guard.record_sink_delivery(&sink.id, last_seq);
                                }
                                Err(err) => {
                                    let guard = store_clone.lock().unwrap();
                                    let _ = guard.record_sink_failure(&sink.id, &err.to_string());
                                }
                            }
                        });
                    }
                }
            }
        }
    });
}

pub async fn deliver_with_retries(
    http: &Client,
    sink: &Sink,
    events: &[JiraEvent],
) -> AppResult<Value> {
    let attempts = sink.max_retries.max(1);
    let mut last_err = None;
    for attempt in 0..attempts {
        match deliver_once(http, sink, events).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < attempts {
                    let backoff_ms = 250u64.saturating_mul(1u64 << attempt.min(5));
                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| AppError::generic("Sink delivery failed")))
}

pub async fn deliver_once(http: &Client, sink: &Sink, events: &[JiraEvent]) -> AppResult<Value> {
    let delivered_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let last_seq = events.last().map(|e| e.seq).unwrap_or(0);
    let mut keys: Vec<String> = events.iter().map(|e| e.issue_key.clone()).collect();
    keys.sort();
    keys.dedup();

    let payload = json!({
        "sinkId": sink.id,
        "subscriptionId": sink.subscription_id,
        "deliveredAt": delivered_at,
        "count": events.len(),
        "lastSeq": last_seq,
        "issueKeys": keys,
        "events": events,
    });

    match sink.kind.as_str() {
        "exec" => {
            let command: Vec<String> = sink
                .config
                .get("command")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if command.is_empty() {
                return Err(AppError::generic("exec sink requires non-empty config.command"));
            }
            let mut cmd = Command::new(&command[0]);
            if command.len() > 1 {
                cmd.args(&command[1..]);
            }
            if let Some(cwd) = sink.config.get("cwd").and_then(Value::as_str) {
                cmd.current_dir(cwd);
            }
            cmd.env("JIRA_CLI_SINK_ID", &sink.id)
                .env("JIRA_CLI_EVENT_COUNT", events.len().to_string())
                .env("JIRA_CLI_LAST_SEQ", last_seq.to_string())
                .env("JIRA_CLI_ISSUE_KEYS", keys.join(","))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());

            let mut child = cmd.spawn().map_err(|e| {
                AppError::generic(format!("Failed to spawn exec sink {}: {e}", command[0]))
            })?;
            if let Some(mut stdin) = child.stdin.take() {
                let bytes = serde_json::to_vec(&payload)?;
                let _ = stdin.write_all(&bytes).await;
                let _ = stdin.write_all(b"\n").await;
                let _ = stdin.shutdown().await;
            }
            let output = tokio::time::timeout(
                Duration::from_millis(sink.timeout_ms),
                child.wait_with_output(),
            )
            .await
            .map_err(|_| {
                AppError::generic(format!(
                    "exec sink {} timed out after {}ms",
                    sink.id, sink.timeout_ms
                ))
            })??;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(AppError::generic(format!(
                    "exec sink {} exited {}: {}",
                    sink.id,
                    output.status.code().unwrap_or(-1),
                    stderr.trim()
                )));
            }
            Ok(json!({
                "ok": true,
                "kind": "exec",
                "exitCode": output.status.code().unwrap_or(0),
            }))
        }
        "http" => {
            let url = sink
                .config
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::generic("http sink requires config.url"))?;
            let method_str = sink
                .config
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("POST");
            let method = reqwest::Method::from_bytes(method_str.as_bytes())
                .map_err(|e| AppError::generic(format!("Invalid HTTP method: {e}")))?;

            let body_bytes = if let Some(static_body) = sink.config.get("staticBody") {
                serde_json::to_vec(static_body)?
            } else {
                serde_json::to_vec(&payload)?
            };

            let mut req = http
                .request(method, url)
                .timeout(Duration::from_millis(sink.timeout_ms))
                .header("Content-Type", "application/json")
                .header("X-Jira-Cli-Sink-Id", &sink.id)
                .header("X-Jira-Cli-Event-Count", events.len().to_string())
                .header("X-Jira-Cli-Last-Seq", last_seq.to_string());

            if let Some(headers) = sink.config.get("headers").and_then(Value::as_object) {
                for (k, v) in headers {
                    if let Some(vs) = v.as_str() {
                        req = req.header(k.as_str(), vs);
                    }
                }
            }
            if let Some(secret) = sink.config.get("secret").and_then(Value::as_str) {
                let sig = hmac_sha256_hex(secret.as_bytes(), &body_bytes);
                req = req.header("X-Jira-Cli-Signature", format!("sha256={sig}"));
            }

            let resp = req
                .body(body_bytes)
                .send()
                .await
                .map_err(|e| AppError::generic(format!("http sink {} failed: {e}", sink.id)))?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(AppError::generic(format!(
                    "http sink {} returned HTTP {}: {}",
                    sink.id,
                    status.as_u16(),
                    text.chars().take(200).collect::<String>()
                )));
            }
            Ok(json!({ "ok": true, "kind": "http", "statusCode": status.as_u16() }))
        }
        "jsonl" => {
            let path_str = sink
                .config
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::generic("jsonl sink requires config.path"))?;
            let path = PathBuf::from(path_str);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            for evt in events {
                let line = serde_json::to_string(evt)?;
                writeln!(file, "{line}")?;
            }
            file.flush()?;
            Ok(json!({ "ok": true, "kind": "jsonl", "written": events.len(), "path": path_str }))
        }
        other => Err(AppError::generic(format!("Unsupported sink kind: {other}"))),
    }
}

fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut o_key_pad = [0x5cu8; BLOCK_SIZE];
    let mut i_key_pad = [0x36u8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        o_key_pad[i] ^= key_block[i];
        i_key_pad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(i_key_pad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(o_key_pad);
    outer.update(inner_hash);
    hex::encode(outer.finalize())
}
