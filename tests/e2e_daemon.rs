use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

#[derive(Default)]
struct LiveJiraState {
    issues: HashMap<String, Value>,
    search_hits: AtomicUsize,
    issue_get_hits: AtomicUsize,
    slow_issue_ms: u64,
    removed_keys: Vec<String>,
}

async fn start_live_jira(state: Arc<Mutex<LiveJiraState>>) -> String {
    let app = Router::new()
        .route(
            "/rest/api/2/myself",
            get(|| async {
                Json(json!({
                    "name": "khang.le",
                    "displayName": "Khang Le",
                    "timeZone": "UTC"
                }))
            }),
        )
        .route("/rest/api/2/search", post(handle_search))
        .route("/rest/api/2/issue/{key}", get(handle_get_issue))
        .route("/rest/api/2/issue/{key}/comment", post(handle_add_comment))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn handle_search(
    State(state): State<Arc<Mutex<LiveJiraState>>>,
    Json(body): Json<Value>,
) -> Response {
    let jql = body.get("jql").and_then(Value::as_str).unwrap_or("");
    let s = state.lock().unwrap();
    s.search_hits.fetch_add(1, Ordering::SeqCst);

    // Simulate Jira Server 7.x HTTP 400 when a removed key appears in `key in (...)`
    for gone in &s.removed_keys {
        if jql.contains(gone) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "errorMessages": [format!("An issue with key '{gone}' does not exist for field 'key'.")]
                })),
            )
                .into_response();
        }
    }

    let issues: Vec<Value> = s
        .issues
        .values()
        .filter(|i| {
            let key = i.get("key").and_then(Value::as_str).unwrap_or("");
            if jql.contains("key in (") && !jql.contains("project in (") {
                jql.contains(key)
            } else {
                true
            }
        })
        .cloned()
        .collect();
    Json(json!({
        "total": issues.len(),
        "startAt": 0,
        "maxResults": 100,
        "issues": issues,
    }))
    .into_response()
}

async fn handle_get_issue(
    State(state): State<Arc<Mutex<LiveJiraState>>>,
    AxumPath(key): AxumPath<String>,
) -> Response {
    let delay = state.lock().unwrap().slow_issue_ms;
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let s = state.lock().unwrap();
    s.issue_get_hits.fetch_add(1, Ordering::SeqCst);
    match s.issues.get(&key) {
        Some(issue) => Json(issue.clone()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "errorMessages": ["Issue Does Not Exist"] })),
        )
            .into_response(),
    }
}

async fn handle_add_comment(
    State(state): State<Arc<Mutex<LiveJiraState>>>,
    AxumPath(key): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let text = body.get("body").and_then(Value::as_str).unwrap_or("");
    let mut s = state.lock().unwrap();
    let comment = json!({
        "id": "9001",
        "author": { "name": "khang.le", "displayName": "Khang Le" },
        "body": text,
        "created": "2026-12-22T13:30:00.000Z",
        "updated": "2026-12-22T13:30:00.000Z"
    });
    if let Some(issue) = s.issues.get_mut(&key) {
        issue["fields"]["updated"] = json!("2026-12-22T13:30:00.000Z");
        if let Some(arr) = issue
            .pointer_mut("/fields/comment/comments")
            .and_then(Value::as_array_mut)
        {
            arr.push(comment.clone());
            let len = arr.len();
            issue["fields"]["comment"]["total"] = json!(len);
        }
    }
    (StatusCode::CREATED, Json(comment)).into_response()
}

fn jira_bin() -> &'static str {
    env!("CARGO_BIN_EXE_jira-cli")
}

struct DaemonEnv {
    tmp: TempDir,
    config: PathBuf,
    cache: PathBuf,
    socket: PathBuf,
    child: Option<Child>,
}

impl DaemonEnv {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let config = tmp.path().join("config.json");
        let cache = tmp.path().join("cache");
        let socket = tmp.path().join("daemon.sock");
        Self {
            tmp,
            config,
            cache,
            socket,
            child: None,
        }
    }

    fn cli(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(jira_bin())
            .env("JIRA_CLI_KEYCHAIN_MODE", "disabled")
            .env("JIRA_CLI_CONFIG", &self.config)
            .env("JIRA_CLI_CACHE_DIR", &self.cache)
            .env("JIRA_CLI_DAEMON_SOCKET", &self.socket)
            .args(args)
            .output()
            .expect("spawn jira-cli");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }

    fn setup_profile(&self, base_url: &str) {
        let (code, stdout, stderr) = self.cli(&[
            "--direct",
            "profile",
            "add",
            "work",
            "--base-url",
            base_url,
            "--username",
            "khang.le",
            "--password",
            "secret",
            "--supplementary-characters",
            "entities",
            "--default",
        ]);
        assert_eq!(code, 0, "profile add failed: {stdout} {stderr}");
    }

    async fn start_daemon(&mut self, http_addr: Option<&str>, http_token: Option<&str>) {
        let mut cmd = Command::new(jira_bin());
        cmd.env("JIRA_CLI_KEYCHAIN_MODE", "disabled")
            .env("JIRA_CLI_CONFIG", &self.config)
            .env("JIRA_CLI_CACHE_DIR", &self.cache)
            .env("JIRA_CLI_DAEMON_SOCKET", &self.socket)
            .args(["daemon", "start", "--foreground"]);
        if let Some(addr) = http_addr {
            cmd.args(["--http", addr]);
        }
        if let Some(tok) = http_token {
            cmd.args(["--http-token", tok]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        self.child = Some(cmd.spawn().expect("spawn daemon"));

        for _ in 0..80 {
            if self.socket.exists() {
                let (code, _, _) = self.cli(&["daemon", "ping"]);
                if code == 0 {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("daemon did not become ready at {}", self.socket.display());
    }

    async fn stop_daemon(&mut self) {
        let _ = self.cli(&["daemon", "stop"]);
        if let Some(mut c) = self.child.take() {
            for _ in 0..40 {
                if let Ok(Some(_)) = c.try_wait() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for DaemonEnv {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn sample_issue(key: &str, updated: &str, status: &str, assignee: &str, comments: Vec<Value>, histories: Vec<Value>) -> Value {
    json!({
        "key": key,
        "id": "100",
        "fields": {
            "summary": format!("Ticket {key}"),
            "status": { "name": status, "statusCategory": { "name": status } },
            "assignee": { "name": assignee, "displayName": assignee },
            "reporter": { "name": "alice", "displayName": "Alice" },
            "project": { "key": key.split('-').next().unwrap_or("JSH") },
            "issuetype": { "name": "Task" },
            "updated": updated,
            "created": "2026-12-20T00:00:00.000Z",
            "comment": { "total": comments.len(), "comments": comments },
            "labels": [],
            "fixVersions": [],
            "attachment": [],
            "issuelinks": []
        },
        "changelog": {
            "total": histories.len(),
            "histories": histories
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_daemon_acceleration_singleflight_and_direct_fallback() {
    let state = Arc::new(Mutex::new(LiveJiraState {
        slow_issue_ms: 150,
        ..Default::default()
    }));
    state.lock().unwrap().issues.insert(
        "JSH-1".into(),
        sample_issue("JSH-1", "2026-12-22T10:00:00.000Z", "To Do", "khang.le", vec![], vec![]),
    );
    let base_url = start_live_jira(Arc::clone(&state)).await;

    let mut env = DaemonEnv::new();
    env.setup_profile(&base_url);
    env.start_daemon(None, None).await;

    // Fire 6 concurrent `jira-cli show JSH-1` calls: single-flight coalesces them into 1 Jira HTTP hit!
    let mut handles = Vec::new();
    for _ in 0..6 {
        let cfg = env.config.clone();
        let cache = env.cache.clone();
        let sock = env.socket.clone();
        handles.push(tokio::task::spawn_blocking(move || {
            let out = Command::new(jira_bin())
                .env("JIRA_CLI_KEYCHAIN_MODE", "disabled")
                .env("JIRA_CLI_CONFIG", &cfg)
                .env("JIRA_CLI_CACHE_DIR", &cache)
                .env("JIRA_CLI_DAEMON_SOCKET", &sock)
                .args(["show", "JSH-1", "--result-mode", "inline"])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(0));
            let val: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(val["result"]["key"], "JSH-1");
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    assert_eq!(
        state.lock().unwrap().issue_get_hits.load(Ordering::SeqCst),
        1,
        "6 concurrent reads must coalesce into 1 upstream Jira request"
    );

    // Stop daemon and verify CLI transparently falls back to direct HTTP without error
    env.stop_daemon().await;
    let (code, stdout, stderr) = env.cli(&["show", "JSH-1", "--result-mode", "inline"]);
    assert_eq!(code, 0, "fallback failed: {stderr}");
    let val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(val["result"]["key"], "JSH-1");
    assert_eq!(state.lock().unwrap().issue_get_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_instant_events_diff_silent_delete_and_missing_key() {
    let state = Arc::new(Mutex::new(LiveJiraState::default()));
    {
        let mut s = state.lock().unwrap();
        s.issues.insert(
            "JSH-10".into(),
            sample_issue(
                "JSH-10",
                "2026-12-22T10:00:00.000Z",
                "To Do",
                "khang.le",
                vec![json!({
                    "id": "1",
                    "author": { "name": "alice", "displayName": "Alice" },
                    "body": "Initial comment",
                    "created": "2026-12-22T09:00:00.000Z",
                    "updated": "2026-12-22T09:00:00.000Z"
                })],
                vec![],
            ),
        );
        s.issues.insert(
            "JSH-20".into(),
            sample_issue("JSH-20", "2026-12-22T10:00:00.000Z", "To Do", "alice", vec![], vec![]),
        );
    }
    let base_url = start_live_jira(Arc::clone(&state)).await;

    let mut env = DaemonEnv::new();
    env.setup_profile(&base_url);
    env.start_daemon(None, None).await;

    let (code, _, stderr) = env.cli(&[
        "events",
        "subscribe",
        "nav",
        "--projects",
        "JSH",
        "--keys",
        "JSH-10,JSH-20",
        "--interval-ms",
        "250",
        "--sweep-ms",
        "5000",
    ]);
    assert_eq!(code, 0, "subscribe failed: {stderr}");

    // Wait for initial baseline hydration
    tokio::time::sleep(Duration::from_millis(600)).await;

    // Now mutate JSH-10: add emoji comment, delete comment #1 silently, transition status, and remove JSH-20!
    {
        let mut s = state.lock().unwrap();
        s.issues.insert(
            "JSH-10".into(),
            sample_issue(
                "JSH-10",
                "2026-12-22T10:05:00.000Z",
                "Ready To Test",
                "qc.user",
                vec![json!({
                    "id": "2",
                    "author": { "name": "qc.user", "displayName": "QC User" },
                    "body": "&#129302; Please check!",
                    "created": "2026-12-22T10:05:00.000Z",
                    "updated": "2026-12-22T10:05:00.000Z"
                })],
                vec![json!({
                    "id": "500",
                    "created": "2026-12-22T10:05:00.000Z",
                    "author": { "name": "qc.user", "displayName": "QC User" },
                    "items": [
                        { "field": "status", "fromString": "To Do", "toString": "Ready To Test" },
                        { "field": "assignee", "from": "khang.le", "fromString": "Khang Le", "to": "qc.user", "toString": "QC User" }
                    ]
                })],
            ),
        );
        s.issues.remove("JSH-20");
        s.removed_keys.push("JSH-20".into());
    }
    let _ = env.cli(&["daemon", "poke"]);

    // Wait up to 2s for instant events to land
    let mut events = Vec::new();
    for _ in 0..20 {
        let (code, stdout, _) = env.cli(&["events", "poll", "--subscription", "nav"]);
        assert_eq!(code, 0);
        let polled: Value = serde_json::from_str(&stdout).unwrap();
        events = polled["events"].as_array().cloned().unwrap_or_default();
        if events.len() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let types: Vec<&str> = events
        .iter()
        .filter_map(|e| e["eventType"].as_str())
        .collect();
    assert!(types.contains(&"issue.status_changed"), "got types={types:?}");
    assert!(types.contains(&"issue.assignee_changed"), "got types={types:?}");
    assert!(types.contains(&"comment.added"), "got types={types:?}");
    assert!(types.contains(&"comment.deleted"), "got types={types:?}");
    assert!(types.contains(&"issue.missing"), "got types={types:?}");

    let added = events
        .iter()
        .find(|e| e["eventType"] == "comment.added")
        .unwrap();
    assert_eq!(added["payload"]["decodedBody"], "🤖 Please check!");

    // Re-poke and confirm zero duplicate events are emitted!
    let prev_count = events.len();
    let _ = env.cli(&["daemon", "poke"]);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (_, stdout, _) = env.cli(&["events", "poll", "--subscription", "nav"]);
    let polled2: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(polled2["events"].as_array().unwrap().len(), prev_count);

    env.stop_daemon().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_stream_sse_restart_replay_and_warm_snapshots() {
    let state = Arc::new(Mutex::new(LiveJiraState::default()));
    state.lock().unwrap().issues.insert(
        "JSH-50".into(),
        sample_issue("JSH-50", "2026-12-22T11:00:00.000Z", "To Do", "khang.le", vec![], vec![]),
    );
    let base_url = start_live_jira(Arc::clone(&state)).await;

    let probe_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let http_port = probe_listener.local_addr().unwrap().port();
    drop(probe_listener);
    let http_addr = format!("127.0.0.1:{http_port}");

    let mut env = DaemonEnv::new();
    env.setup_profile(&base_url);
    env.start_daemon(Some(&http_addr), Some("test-bearer-tok")).await;

    let (code, _, _) = env.cli(&[
        "events",
        "subscribe",
        "s1",
        "--projects",
        "JSH",
        "--interval-ms",
        "250",
        "--emit-initial",
    ]);
    assert_eq!(code, 0);

    // Stream 1 event via NDJSON CLI
    let (code, stdout, stderr) = env.cli(&[
        "events",
        "stream",
        "--subscription",
        "s1",
        "--after-seq",
        "0",
        "--max-events",
        "1",
        "--timeout-secs",
        "5",
    ]);
    assert_eq!(code, 0, "stream stderr={stderr}");
    let evt1: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(evt1["issueKey"], "JSH-50");
    let seq1 = evt1["seq"].as_i64().unwrap();

    // Verify HTTP SSE endpoint enforces Bearer auth and replays event
    let http = reqwest::Client::new();
    let unauth = http
        .get(format!("http://{http_addr}/v1/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let auth_health = http
        .get(format!("http://{http_addr}/v1/health"))
        .bearer_auth("test-bearer-tok")
        .send()
        .await
        .unwrap();
    assert_eq!(auth_health.status(), StatusCode::OK);

    // Verify actual SSE frame replay over loopback HTTP with Bearer auth
    let mut sse_resp = http
        .get(format!("http://{http_addr}/v1/events/stream?subscription=s1&afterSeq=0"))
        .bearer_auth("test-bearer-tok")
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert!(sse_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .contains("text/event-stream"));
    let first_chunk = tokio::time::timeout(Duration::from_secs(3), sse_resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let sse_text = String::from_utf8_lossy(&first_chunk);
    assert!(sse_text.contains("event: issue.discovered"), "got sse={sse_text}");
    assert!(sse_text.contains("JSH-50"), "got sse={sse_text}");
    drop(sse_resp);

    // Verify fast warm `changed` (even with timezone offset!) and `snapshots` reads
    let (code, changed_out, _) = env.cli(&[
        "events",
        "changed",
        "--projects",
        "JSH",
        "--since",
        "2026-12-22T17:00:00+07:00",
    ]);
    assert_eq!(code, 0);
    let changed: Value = serde_json::from_str(&changed_out).unwrap();
    assert_eq!(changed["fresh"], true);
    assert_eq!(changed["items"][0]["key"], "JSH-50");

    let (code, snap_out, _) = env.cli(&["events", "snapshots", "JSH-50"]);
    assert_eq!(code, 0);
    let snap: Value = serde_json::from_str(&snap_out).unwrap();
    assert_eq!(snap["fresh"], true);
    assert_eq!(snap["snapshots"][0]["key"], "JSH-50");

    // Consumer cursor ack + daemon restart -> zero duplicates, exact resume!
    let (code, _, _) = env.cli(&["events", "ack", "my-worker", &seq1.to_string()]);
    assert_eq!(code, 0);

    env.stop_daemon().await;
    // Mutate JSH-50 while daemon is down
    state.lock().unwrap().issues.insert(
        "JSH-50".into(),
        sample_issue(
            "JSH-50",
            "2026-12-22T11:10:00.000Z",
            "Done",
            "khang.le",
            vec![],
            vec![json!({
                "id": "88",
                "created": "2026-12-22T11:10:00.000Z",
                "author": { "name": "alice", "displayName": "Alice" },
                "items": [{ "field": "status", "fromString": "To Do", "toString": "Done" }]
            })],
        ),
    );
    env.start_daemon(None, None).await;

    let mut resumed_events = Vec::new();
    for _ in 0..20 {
        let (_, out, _) = env.cli(&["events", "poll", "--consumer", "my-worker", "--auto-ack"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        resumed_events = v["events"].as_array().cloned().unwrap_or_default();
        if !resumed_events.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(resumed_events.len(), 1);
    assert_eq!(resumed_events[0]["eventType"], "issue.status_changed");
    assert_eq!(resumed_events[0]["payload"]["to"], "Done");

    env.stop_daemon().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_workflow_manifest_all_sinks_and_fault_isolation() {
    let state = Arc::new(Mutex::new(LiveJiraState::default()));
    state.lock().unwrap().issues.insert(
        "JSH-77".into(),
        sample_issue("JSH-77", "2026-12-22T12:00:00.000Z", "To Do", "khang.le", vec![], vec![]),
    );
    let base_url = start_live_jira(Arc::clone(&state)).await;

    // Spin up a consumer webhook receiver verifying HMAC signature
    let received_webhooks: Arc<Mutex<Vec<(Option<String>, Value)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let wh_state = Arc::clone(&received_webhooks);
    let wh_app = Router::new().route(
        "/hook",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let store = Arc::clone(&wh_state);
            async move {
                let sig = headers
                    .get("x-jira-cli-signature")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                store.lock().unwrap().push((sig, body));
                StatusCode::OK
            }
        }),
    );
    let wh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wh_addr = wh_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(wh_listener, wh_app).await;
    });

    let mut env = DaemonEnv::new();
    env.setup_profile(&base_url);
    env.start_daemon(None, None).await;

    let exec_out_path = env.tmp.path().join("exec-out.json");
    let jsonl_path = env.tmp.path().join("events.jsonl");
    let manifest_path = env.tmp.path().join("workflow.json");

    let manifest = json!({
        "version": 1,
        "subscriptions": [{
            "id": "wf-sub",
            "profile": "work",
            "projects": ["JSH"],
            "intervalMs": 250,
            "emitInitial": true
        }],
        "hooks": [
            {
                "id": "exec-hook",
                "subscriptionId": "wf-sub",
                "kind": "exec",
                "config": { "command": ["sh", "-c", format!("cat > '{}'", exec_out_path.display())] },
                "debounceMs": 50
            },
            {
                "id": "http-hook",
                "subscriptionId": "wf-sub",
                "kind": "http",
                "config": { "url": format!("http://{wh_addr}/hook"), "secret": "my-hmac-key" },
                "debounceMs": 50
            },
            {
                "id": "jsonl-hook",
                "subscriptionId": "wf-sub",
                "kind": "jsonl",
                "config": { "path": jsonl_path.to_string_lossy() },
                "debounceMs": 50
            },
            {
                "id": "broken-hook",
                "subscriptionId": "wf-sub",
                "kind": "exec",
                "config": { "command": ["sh", "-c", "exit 42"] },
                "debounceMs": 50,
                "maxRetries": 1
            }
        ]
    });
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();

    let (code, _, stderr) = env.cli(&["workflow", "apply", "-f", manifest_path.to_str().unwrap()]);
    assert_eq!(code, 0, "workflow apply stderr={stderr}");

    // Wait for all 3 healthy sinks to receive the event despite broken-hook failing
    for _ in 0..30 {
        if exec_out_path.exists()
            && jsonl_path.exists()
            && !received_webhooks.lock().unwrap().is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let exec_json: Value = serde_json::from_str(&std::fs::read_to_string(&exec_out_path).unwrap()).unwrap();
    assert_eq!(exec_json["events"][0]["issueKey"], "JSH-77");

    let jsonl_raw = std::fs::read_to_string(&jsonl_path).unwrap();
    let jsonl_evt: Value = serde_json::from_str(jsonl_raw.lines().next().unwrap()).unwrap();
    assert_eq!(jsonl_evt["issueKey"], "JSH-77");

    let whs = received_webhooks.lock().unwrap();
    assert!(!whs.is_empty());
    assert!(whs[0].0.as_deref().unwrap_or("").starts_with("sha256="));
    assert_eq!(whs[0].1["events"][0]["issueKey"], "JSH-77");

    // Confirm broken-hook recorded failure without stopping the daemon
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (code, list_out, _) = env.cli(&["hooks", "list"]);
    assert_eq!(code, 0);
    let listed: Value = serde_json::from_str(&list_out).unwrap();
    let broken = listed["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "broken-hook")
        .unwrap();
    assert!(broken["consecutiveFailures"].as_u64().unwrap() >= 1);

    env.stop_daemon().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_preflight_vpn_gate_and_write_through_instantivity() {
    let state = Arc::new(Mutex::new(LiveJiraState::default()));
    state.lock().unwrap().issues.insert(
        "JSH-99".into(),
        sample_issue("JSH-99", "2026-12-22T13:00:00.000Z", "In Progress", "khang.le", vec![], vec![]),
    );
    let base_url = start_live_jira(Arc::clone(&state)).await;

    let mut env = DaemonEnv::new();
    env.setup_profile(&base_url);

    // Create a preflight script controlled by a flag file (exit 21 = needs user VPN, exit 0 = ready)
    let flag_file = env.tmp.path().join("vpn-up");
    let preflight_script = env.tmp.path().join("vpn-check.sh");
    std::fs::write(
        &preflight_script,
        format!(
            "#!/bin/sh\nif [ -f '{}' ]; then exit 0; else echo '{{\"next_action\":\"Connect VPN\"}}'; exit 21; fi\n",
            flag_file.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&preflight_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let (code, _, stderr) = env.cli(&[
        "--direct",
        "profile",
        "preflight",
        "work",
        "--cmd",
        preflight_script.to_str().unwrap(),
        "--needs-user-exit",
        "21",
        "--cooldown-ms",
        "200",
    ]);
    assert_eq!(code, 0, "preflight setup failed: {stderr}");

    env.start_daemon(None, None).await;

    let (code, _, _) = env.cli(&[
        "events",
        "subscribe",
        "vpn-sub",
        "--keys",
        "JSH-99",
        "--interval-ms",
        "250",
    ]);
    assert_eq!(code, 0);

    tokio::time::sleep(Duration::from_millis(600)).await;
    // Zero Jira search hits while VPN preflight returns 21!
    assert_eq!(state.lock().unwrap().search_hits.load(Ordering::SeqCst), 0);
    let (_, health_out, _) = env.cli(&["daemon", "health"]);
    let health: Value = serde_json::from_str(&health_out).unwrap();
    assert_eq!(health["profiles"][0]["health"], "needs-user");

    // Bring VPN up -> poke -> daemon auto-recovers!
    std::fs::write(&flag_file, "ok").unwrap();
    let _ = env.cli(&["daemon", "poke"]);
    for _ in 0..20 {
        let (_, h_out, _) = env.cli(&["daemon", "health"]);
        let hv: Value = serde_json::from_str(&h_out).unwrap();
        if hv["profiles"][0]["health"] == "ok" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (_, h_out, _) = env.cli(&["daemon", "health"]);
    let hv: Value = serde_json::from_str(&h_out).unwrap();
    assert_eq!(hv["profiles"][0]["health"], "ok");

    // Write-through instantivity: commenting through daemon triggers immediate issue refresh & event!
    let (code, _, stderr) = env.cli(&[
        "comment",
        "JSH-99",
        "--body",
        "🤖 Instant write-through!",
        "--perform-action",
    ]);
    assert_eq!(code, 0, "comment stderr={stderr}");

    let mut found_comment = false;
    for _ in 0..20 {
        let (_, p_out, _) = env.cli(&["events", "poll", "--issue", "JSH-99"]);
        let pv: Value = serde_json::from_str(&p_out).unwrap();
        if pv["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["eventType"] == "comment.added" && e["payload"]["decodedBody"] == "🤖 Instant write-through!")
        {
            found_comment = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(found_comment, "write-through comment event did not arrive");

    env.stop_daemon().await;
}
