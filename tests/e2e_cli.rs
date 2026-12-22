use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

#[derive(Default)]
struct MockJiraState {
    issues: HashMap<String, Value>,
    comments: HashMap<String, Vec<Value>>,
    transitions: HashMap<String, Vec<Value>>,
    boards_issues: HashMap<String, Vec<Value>>,
    assignable_users: Vec<Value>,
    versions: HashMap<String, Value>,
    projects: HashMap<String, Value>,
    recorded_comment_bodies: Vec<String>,
    recorded_uploads: Vec<(String, String)>,
    recorded_jqls: Vec<String>,
    recorded_fields_queries: Vec<Option<String>>,
    board_reads: AtomicUsize,
    issue_get_hits: AtomicUsize,
    fail_issue_keys: Vec<String>,
}

async fn start_mock_jira(state: Arc<Mutex<MockJiraState>>) -> String {
    let app = Router::new()
        .route(
            "/rest/api/2/myself",
            get(|| async {
                Json(json!({
                    "name": "khang.le",
                    "key": "khang.le",
                    "displayName": "Khang Le",
                    "emailAddress": "khang.le@example.com",
                    "active": true,
                    "timeZone": "Asia/Ho_Chi_Minh"
                }))
            }),
        )
        .route(
            "/rest/api/2/serverInfo",
            get(|| async { Json(json!({ "version": "7.6.1", "deploymentType": "Server" })) }),
        )
        .route(
            "/rest/api/2/search",
            post(handle_search_post).get(handle_search_get),
        )
        .route("/rest/api/2/issue/{key}", get(handle_get_issue))
        .route(
            "/rest/api/2/issue/{key}/comment",
            get(handle_get_comments).post(handle_add_comment),
        )
        .route(
            "/rest/api/2/issue/{key}/attachments",
            post(handle_upload_attachment),
        )
        .route(
            "/rest/api/2/issue/{key}/transitions",
            get(handle_get_transitions).post(handle_do_transition),
        )
        .route("/rest/api/2/issue/{key}/assignee", put(handle_assign_issue))
        .route(
            "/rest/api/2/user/assignable/search",
            get(handle_assignable_users),
        )
        .route("/rest/agile/1.0/board/{id}/issue", get(handle_board_issues))
        .route("/rest/api/2/version/{id}", get(handle_get_version))
        .route(
            "/rest/api/2/version/{id}/unresolvedIssueCount",
            get(|| async { Json(json!({ "issuesUnresolvedCount": 1 })) }),
        )
        .route(
            "/rest/api/2/version/{id}/relatedIssueCounts",
            get(handle_version_related_counts),
        )
        .route("/rest/api/2/project/{id}", get(handle_get_project))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn handle_search_post(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    Json(body): Json<Value>,
) -> Response {
    let jql = body
        .get("jql")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let start_at = body.get("startAt").and_then(Value::as_u64).unwrap_or(0) as usize;
    let max_results = body.get("maxResults").and_then(Value::as_u64).unwrap_or(50) as usize;
    search_common(state, jql, start_at, max_results)
}

async fn handle_search_get(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let jql = q.get("jql").cloned().unwrap_or_default();
    let start_at = q
        .get("startAt")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let max_results = q
        .get("maxResults")
        .and_then(|s| s.parse().ok())
        .unwrap_or(50);
    search_common(state, jql, start_at, max_results)
}

fn search_common(
    state: Arc<Mutex<MockJiraState>>,
    jql: String,
    start_at: usize,
    max_results: usize,
) -> Response {
    let mut s = state.lock().unwrap();
    s.recorded_jqls.push(jql.clone());
    if jql.contains("MISSING-404") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "errorMessages": ["An issue with key 'MISSING-404' does not exist for field 'key'."]
            })),
        )
            .into_response();
    }
    let mut matched: Vec<Value> = s
        .issues
        .values()
        .filter(|i| {
            let key = i.get("key").and_then(Value::as_str).unwrap_or("");
            if jql.contains("fixVersion = 12511") {
                i.pointer("/fields/issuetype/subtask").and_then(Value::as_bool) != Some(true)
            } else if jql.contains("key in (") {
                jql.contains(key)
            } else {
                true
            }
        })
        .cloned()
        .collect();
    matched.sort_by(|a, b| {
        a.get("key")
            .and_then(Value::as_str)
            .cmp(&b.get("key").and_then(Value::as_str))
    });
    let total = matched.len();
    let page: Vec<Value> = matched
        .into_iter()
        .skip(start_at)
        .take(max_results)
        .collect();
    Json(json!({
        "total": total,
        "startAt": start_at,
        "maxResults": max_results,
        "issues": page,
    }))
    .into_response()
}

async fn handle_get_issue(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    AxumPath(key): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let mut s = state.lock().unwrap();
    s.issue_get_hits.fetch_add(1, Ordering::SeqCst);
    s.recorded_fields_queries.push(q.get("fields").cloned());
    if s.fail_issue_keys.iter().any(|k| k == &key) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "errorMessages": ["No permission to view issue"] })),
        )
            .into_response();
    }
    match s.issues.get(&key) {
        Some(issue) => Json(issue.clone()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "errorMessages": ["Issue Does Not Exist"] })),
        )
            .into_response(),
    }
}

async fn handle_get_comments(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    AxumPath(key): AxumPath<String>,
) -> Response {
    let s = state.lock().unwrap();
    let list = s.comments.get(&key).cloned().unwrap_or_default();
    Json(json!({ "total": list.len(), "comments": list })).into_response()
}

async fn handle_add_comment(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    AxumPath(key): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let text = body
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // Simulate Jira Server 7.6.1 MySQL 3-byte utf8 rejecting 4-byte supplementary chars!
    if text.chars().any(|c| (c as u32) >= 0x10000) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "message": "Incorrect string value for column 'actionbody'" })),
        )
            .into_response();
    }
    let mut s = state.lock().unwrap();
    s.recorded_comment_bodies.push(text.clone());
    let (comment, snapshot) = {
        let list = s.comments.entry(key.clone()).or_default();
        let id = format!("{}", 1000 + list.len());
        let comment = json!({
            "id": id,
            "author": { "name": "khang.le", "displayName": "Khang Le" },
            "body": text,
            "created": "2026-12-22T13:10:00.000+0700",
            "updated": "2026-12-22T13:10:00.000+0700",
        });
        list.push(comment.clone());
        let snapshot = json!({ "total": list.len(), "comments": list.clone() });
        (comment, snapshot)
    };
    if let Some(issue) = s.issues.get_mut(&key) {
        issue["fields"]["comment"] = snapshot;
    }
    (StatusCode::CREATED, Json(comment)).into_response()
}

async fn handle_upload_attachment(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    AxumPath(key): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    let raw = String::from_utf8_lossy(&body);
    let fname = raw
        .split("filename=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap_or("upload.bin")
        .to_string();
    let mut s = state.lock().unwrap();
    s.recorded_uploads.push((key, fname.clone()));
    Json(json!([{
        "id": format!("{}", 500 + s.recorded_uploads.len()),
        "filename": fname,
        "mimeType": "image/png",
        "size": body.len(),
        "created": "2026-12-22T13:10:00.000+0700",
        "author": { "displayName": "Khang Le" },
        "content": "http://localhost/att",
        "thumbnail": "http://localhost/thumb"
    }]))
    .into_response()
}

async fn handle_get_transitions(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    AxumPath(key): AxumPath<String>,
) -> Response {
    let s = state.lock().unwrap();
    let list = s.transitions.get(&key).cloned().unwrap_or_default();
    Json(json!({ "transitions": list })).into_response()
}

async fn handle_do_transition(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    AxumPath(key): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut s = state.lock().unwrap();
    let tid = body
        .pointer("/transition/id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(comment) = body.pointer("/update/comment/0/add/body").and_then(Value::as_str) {
        if comment.chars().any(|c| (c as u32) >= 0x10000) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": "4-byte UTF-8 rejected" })),
            )
                .into_response();
        }
        s.recorded_comment_bodies.push(comment.to_string());
    }
    if let Some(issue) = s.issues.get_mut(&key) {
        issue["fields"]["status"]["name"] = Value::String(format!("Transitioned-{tid}"));
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_assign_issue(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    AxumPath(key): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut s = state.lock().unwrap();
    if let Some(issue) = s.issues.get_mut(&key) {
        let name = body.get("name").cloned().unwrap_or(Value::Null);
        issue["fields"]["assignee"] = if name.is_null() {
            Value::Null
        } else {
            json!({ "name": name, "displayName": "Resolved User" })
        };
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_assignable_users(State(state): State<Arc<Mutex<MockJiraState>>>) -> Response {
    let s = state.lock().unwrap();
    Json(Value::Array(s.assignable_users.clone())).into_response()
}

async fn handle_board_issues(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let s = state.lock().unwrap();
    s.board_reads.fetch_add(1, Ordering::SeqCst);
    let issues = s.boards_issues.get(&id).cloned().unwrap_or_default();
    Json(json!({ "issues": issues })).into_response()
}

async fn handle_get_version(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let s = state.lock().unwrap();
    match s.versions.get(&id) {
        Some(v) => Json(v.clone()).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "errorMessages": ["No version"] }))).into_response(),
    }
}

async fn handle_version_related_counts(State(state): State<Arc<Mutex<MockJiraState>>>) -> Response {
    let s = state.lock().unwrap();
    let direct_count = s
        .issues
        .values()
        .filter(|i| i.pointer("/fields/issuetype/subtask").and_then(Value::as_bool) != Some(true))
        .count();
    Json(json!({ "issuesFixedCount": direct_count, "issuesAffectedCount": 0 })).into_response()
}

async fn handle_get_project(
    State(state): State<Arc<Mutex<MockJiraState>>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let s = state.lock().unwrap();
    match s.projects.get(&id) {
        Some(p) => Json(p.clone()).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "errorMessages": ["No project"] }))).into_response(),
    }
}

fn jira_bin() -> &'static str {
    env!("CARGO_BIN_EXE_jira-cli")
}

fn run_cli(tmp: &TempDir, args: &[&str]) -> (i32, String, String) {
    let cfg = tmp.path().join("config.json");
    let cache = tmp.path().join("cache");
    let tmp_dir = tmp.path().join("tmp");
    let output = Command::new(jira_bin())
        .env("JIRA_CLI_KEYCHAIN_MODE", "disabled")
        .env("JIRA_CLI_CONFIG", &cfg)
        .env("JIRA_CLI_CACHE_DIR", &cache)
        .env("JIRA_CLI_TMP_DIR", &tmp_dir)
        .arg("--direct")
        .args(args)
        .output()
        .expect("spawn jira-cli");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

fn add_profile(tmp: &TempDir, base_url: &str, entities: bool) {
    let mut args = vec![
        "profile",
        "add",
        "work",
        "--base-url",
        base_url,
        "--username",
        "khang.le",
        "--password",
        "super-secret-pass",
        "--default",
    ];
    if entities {
        args.push("--supplementary-characters");
        args.push("entities");
    }
    let (code, stdout, stderr) = run_cli(tmp, &args);
    assert_eq!(code, 0, "profile add failed: stdout={stdout} stderr={stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_profile_auth_version_and_error_contracts() {
    let state = Arc::new(Mutex::new(MockJiraState::default()));
    let base_url = start_mock_jira(state).await;
    let tmp = TempDir::new().unwrap();

    // Bare semver --version matches dev-harness expectations
    let (code, stdout, _) = run_cli(&tmp, &["--version"]);
    assert_eq!(code, 0);
    assert_eq!(stdout.trim(), env!("CARGO_PKG_VERSION"));

    // Unconfigured profile fails with structured CliError JSON on stderr
    let (code, _, stderr) = run_cli(&tmp, &["show", "PROJ-1"]);
    assert_eq!(code, 1);
    let err: Value = serde_json::from_str(&stderr).unwrap();
    assert_eq!(err["ok"], false);
    assert_eq!(err["error"], "CliError");
    assert_eq!(err["details"]["code"], "PROFILE_NOT_CONFIGURED");

    // Add profile, verify password redacted in list/show, verify profile test
    add_profile(&tmp, &base_url, true);
    let (code, stdout, _) = run_cli(&tmp, &["profile", "list"]);
    assert_eq!(code, 0);
    assert!(!stdout.contains("super-secret-pass"));
    let listed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(listed["defaultProfile"], "work");
    assert_eq!(listed["profiles"][0]["auth"]["password"], "***");
    assert_eq!(listed["profiles"][0]["supplementaryCharacters"], "entities");

    let (code, stdout, _) = run_cli(&tmp, &["profile", "test"]);
    assert_eq!(code, 0);
    let tested: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(tested["user"]["name"], "khang.le");

    // Missing issue returns JiraApiError with statusCode 404
    let (code, _, stderr) = run_cli(&tmp, &["show", "PROJ-999"]);
    assert_eq!(code, 1);
    let err: Value = serde_json::from_str(&stderr).unwrap();
    assert_eq!(err["error"], "JiraApiError");
    assert_eq!(err["statusCode"], 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_search_show_fields_jql_and_parallel_batch() {
    let state = Arc::new(Mutex::new(MockJiraState::default()));
    {
        let mut s = state.lock().unwrap();
        s.issues.insert(
            "PROJ-1".into(),
            json!({
                "key": "PROJ-1",
                "id": "101",
                "fields": {
                    "summary": "Fix ORDER BY parsing",
                    "description": "Sensitive details",
                    "status": { "name": "In Progress", "statusCategory": { "name": "In Progress" } },
                    "issuetype": { "name": "Bug" },
                    "project": { "key": "PROJ" },
                    "reporter": { "displayName": "Alice" },
                    "comment": { "total": 1, "comments": [{ "id": "9", "author": { "displayName": "Bob", "name": "bob" }, "body": "&#129302; hi", "created": "2026-12-22T01:00:00.000Z" }] },
                    "issuelinks": [{ "id": "5", "type": { "name": "Blocks", "inward": "is blocked by", "outward": "blocks" }, "inwardIssue": { "key": "PROJ-2", "fields": { "summary": "Blocker", "status": { "name": "Open" } } } }]
                }
            }),
        );
    }
    let base_url = start_mock_jira(Arc::clone(&state)).await;
    let tmp = TempDir::new().unwrap();
    add_profile(&tmp, &base_url, false);

    // Trailing ORDER BY in JQL overrides --order-by while quoted "order by" is preserved in WHERE
    let (code, stdout, stderr) = run_cli(
        &tmp,
        &[
            "search",
            r#"summary ~ "order by me" ORDER BY key ASC"#,
            "--open",
            "--order-by",
            "priority DESC",
            "--fields",
            "summary,status",
            "--result-mode",
            "inline",
        ],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    let out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        out["jql"],
        r#"(summary ~ "order by me") AND resolution IS EMPTY ORDER BY key ASC"#
    );
    assert_eq!(out["result"]["issues"][0]["key"], "PROJ-1");
    assert!(out["result"]["issues"][0].get("description").is_none());

    // show --fields returns only requested fields + decoded comment + cleaned issuelinks
    let (code, stdout, _) = run_cli(
        &tmp,
        &["show", "PROJ-1", "--fields", "summary,comment,issuelinks", "--result-mode", "inline"],
    );
    assert_eq!(code, 0);
    let shown: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(shown["result"]["comment"]["comments"][0]["decodedBody"], "🤖 hi");
    assert_eq!(shown["result"]["issuelinks"][0]["direction"], "inward");
    assert!(shown["result"].get("reporter").is_none());

    // *all field spec falls back to summary shape + comment + issuelinks
    let (code, stdout, _) = run_cli(
        &tmp,
        &["show", "PROJ-1", "--fields", "*all", "--result-mode", "inline"],
    );
    assert_eq!(code, 0);
    let all_out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(all_out["result"]["project"], "PROJ");
    assert_eq!(all_out["result"]["comment"]["total"], 1);
    assert!(all_out["result"].get("*all").is_none());

    // Parallel batch preserves index order and isolates partial errors
    let ops = json!([
        { "tool": "me" },
        { "tool": "get_issue", "args": { "issueKey": "PROJ-1", "fields": "summary" } },
        { "tool": "get_issue", "args": { "issueKey": "PROJ-404" } },
        { "tool": "server.info" }
    ])
    .to_string();
    let (code, stdout, _) = run_cli(&tmp, &["batch", "--ops", &ops, "--result-mode", "inline"]);
    assert_eq!(code, 0);
    let batch: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(batch["ok"], false);
    assert_eq!(batch["results"][0]["index"], 0);
    assert_eq!(batch["results"][0]["ok"], true);
    assert_eq!(batch["results"][1]["index"], 1);
    assert_eq!(batch["results"][1]["result"]["summary"], "Fix ORDER BY parsing");
    assert_eq!(batch["results"][2]["index"], 2);
    assert_eq!(batch["results"][2]["ok"], false);
    assert_eq!(batch["results"][3]["index"], 3);
    assert_eq!(batch["results"][3]["result"]["version"], "7.6.1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_mutations_dry_run_emoji_entities_and_attachments() {
    let state = Arc::new(Mutex::new(MockJiraState::default()));
    {
        let mut s = state.lock().unwrap();
        s.issues.insert(
            "PROJ-10".into(),
            json!({ "key": "PROJ-10", "id": "10", "fields": { "summary": "Emoji test" } }),
        );
    }
    let base_url = start_mock_jira(Arc::clone(&state)).await;
    let tmp = TempDir::new().unwrap();
    add_profile(&tmp, &base_url, true);

    // 1. Dry-run when --perform-action is omitted even if args carry performAction:true
    let (code, stdout, _) = run_cli(
        &tmp,
        &[
            "invoke",
            "comments.add",
            "--args",
            r#"{"issueKey":"PROJ-10","body":"hi","performAction":true}"#,
        ],
    );
    assert_eq!(code, 0);
    let dry: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(dry["dryRun"], true);
    assert!(dry["result"]["message"]
        .as_str()
        .unwrap()
        .contains("--perform-action flag is missing"));
    assert!(state.lock().unwrap().recorded_comment_bodies.is_empty());

    // 2. Real comment with 4-byte emoji + {code} block + attachment + inline image
    let att_file = tmp.path().join("notes.txt");
    let img_file = tmp.path().join("shot.png");
    std::fs::write(&att_file, b"hello").unwrap();
    std::fs::write(&img_file, b"PNGDATA").unwrap();

    let (code, stdout, stderr) = run_cli(
        &tmp,
        &[
            "comment",
            "PROJ-10",
            "--body",
            "🤖\nEvidence ready\n{code}&#129302;{code}",
            "--attach",
            att_file.to_str().unwrap(),
            "--inline-image",
            img_file.to_str().unwrap(),
            "--perform-action",
        ],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    let res: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(res["result"]["attachments"]["total"], 2);
    assert_eq!(
        res["result"]["inlineImages"]["files"][0]["markup"],
        "!shot.png|thumbnail!"
    );

    // Verify server received decimal entity (bypassing MySQL 3-byte 500) and appended thumbnail markup
    let sent = state.lock().unwrap().recorded_comment_bodies[0].clone();
    assert!(sent.starts_with("&#129302;\nEvidence ready"));
    assert!(sent.ends_with("!shot.png|thumbnail!"));

    // Verify readback keeps stored `body` AND restores emoji in `decodedBody` ONLY outside {code}
    let (code, stdout, _) = run_cli(
        &tmp,
        &["invoke", "comments.list", "--args", r#"{"issueKey":"PROJ-10"}"#],
    );
    assert_eq!(code, 0);
    let comments: Value = serde_json::from_str(&stdout).unwrap();
    let c0 = &comments["result"]["comments"][0];
    assert!(c0["body"].as_str().unwrap().starts_with("&#129302;"));
    let decoded = c0["decodedBody"].as_str().unwrap();
    assert!(decoded.starts_with("🤖\nEvidence ready"));
    assert!(decoded.contains("{code}&#129302;{code}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_transitions_ambiguity_and_assign_cache() {
    let state = Arc::new(Mutex::new(MockJiraState::default()));
    {
        let mut s = state.lock().unwrap();
        s.issues.insert(
            "BRAN-42".into(),
            json!({ "key": "BRAN-42", "id": "42", "fields": { "summary": "Transition test" } }),
        );
        s.transitions.insert(
            "BRAN-42".into(),
            vec![
                json!({ "id": "21", "name": "Start Work", "to": { "name": "In Progress" } }),
                json!({ "id": "31", "name": "Resume Work", "to": { "name": "In Progress" } }),
            ],
        );
        s.boards_issues.insert(
            "130".into(),
            vec![json!({
                "fields": {
                    "project": { "key": "BRAN" },
                    "assignee": { "name": "khang.le", "displayName": "Khang Le", "active": true }
                }
            })],
        );
        s.assignable_users = vec![
            json!({ "name": "khang.le", "displayName": "Khang Le", "emailAddress": "khang@example.com", "active": true }),
            json!({ "name": "bob.dev", "displayName": "Bob Dev", "emailAddress": "bob@example.com", "active": true }),
        ];
    }
    let base_url = start_mock_jira(Arc::clone(&state)).await;
    let tmp = TempDir::new().unwrap();
    add_profile(&tmp, &base_url, false);

    // Ambiguous destination status must fail without mutating
    let (code, _, stderr) = run_cli(&tmp, &["move", "BRAN-42", "In Progress", "--perform-action"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("ambiguous"));

    // Exact transition id succeeds
    let (code, stdout, _) = run_cli(&tmp, &["move", "BRAN-42", "31", "--perform-action"]);
    assert_eq!(code, 0);
    let moved: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(moved["result"]["transitionId"], "31");

    // Board users cache: first call misses, second hits without extra Jira board request
    let (code, stdout1, _) = run_cli(&tmp, &["users", "--board", "130", "--query", "khang"]);
    assert_eq!(code, 0);
    let u1: Value = serde_json::from_str(&stdout1).unwrap();
    assert_eq!(u1["result"]["cache"]["hit"], false);
    assert_eq!(u1["result"]["users"][0]["name"], "khang.le");

    let (code, stdout2, _) = run_cli(&tmp, &["users", "--board", "130", "--query", "khang"]);
    assert_eq!(code, 0);
    let u2: Value = serde_json::from_str(&stdout2).unwrap();
    assert_eq!(u2["result"]["cache"]["hit"], true);
    assert_eq!(state.lock().unwrap().board_reads.load(Ordering::SeqCst), 1);

    // ticket assign resolves display name cleanly
    let (code, stdout, _) = run_cli(
        &tmp,
        &["ticket", "assign", "BRAN-42", "Khang Le", "--board", "130", "--perform-action"],
    );
    assert_eq!(code, 0);
    let assigned: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(assigned["result"]["assignee"], "khang.le");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_release_board_subtasks_partial_failure_and_description_omission() {
    let state = Arc::new(Mutex::new(MockJiraState::default()));
    {
        let mut s = state.lock().unwrap();
        s.versions.insert(
            "12511".into(),
            json!({
                "id": "12511",
                "name": "v2.14.0",
                "projectId": 100,
                "released": false,
                "archived": false
            }),
        );
        s.projects
            .insert("100".into(), json!({ "id": "100", "key": "JSH", "name": "Job Seeker" }));
        s.issues.insert(
            "JSH-1".into(),
            json!({
                "key": "JSH-1",
                "id": "1",
                "fields": {
                    "summary": "Parent story",
                    "description": "SUPER_PRIVATE_PASSWORD_123",
                    "status": { "name": "Done", "statusCategory": { "name": "Done" } },
                    "issuetype": { "name": "Story", "subtask": false },
                    "project": { "key": "JSH" },
                    "subtasks": [
                        { "key": "JSH-2", "id": "2", "fields": { "summary": "Good sub" } },
                        { "key": "JSH-3", "id": "3", "fields": { "summary": "Forbidden sub" } }
                    ]
                }
            }),
        );
        s.issues.insert(
            "JSH-2".into(),
            json!({
                "key": "JSH-2",
                "id": "2",
                "fields": {
                    "summary": "Good sub",
                    "description": "ANOTHER_SECRET",
                    "status": { "name": "In Progress", "statusCategory": { "name": "In Progress" } },
                    "issuetype": { "name": "Sub-task", "subtask": true },
                    "project": { "key": "JSH" },
                    "parent": { "key": "JSH-1" }
                }
            }),
        );
        s.fail_issue_keys.push("JSH-3".into());
    }
    let base_url = start_mock_jira(Arc::clone(&state)).await;
    let tmp = TempDir::new().unwrap();
    add_profile(&tmp, &base_url, false);

    // Wrong host URL rejected
    let (code, _, stderr) = run_cli(
        &tmp,
        &["release", "https://evil.example.com/projects/JSH/versions/12511"],
    );
    assert_eq!(code, 1);
    assert!(stderr.contains("does not match Jira profile"));

    // Valid release URL succeeds with partial child failure reported and ZERO descriptions leaked
    let url = format!("{base_url}/projects/JSH/versions/12511");
    let (code, stdout, stderr) = run_cli(&tmp, &["release", &url, "--result-mode", "inline"]);
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(!stdout.contains("SUPER_PRIVATE_PASSWORD_123"));
    assert!(!stdout.contains("ANOTHER_SECRET"));
    let rb: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rb["result"]["counts"]["direct"], 1);
    assert_eq!(rb["result"]["counts"]["children"], 2);
    assert_eq!(rb["result"]["completeness"]["complete"], false);
    assert_eq!(rb["result"]["completeness"]["childrenHydrated"], 1);
    assert_eq!(rb["result"]["completeness"]["errors"][0]["issueKey"], "JSH-3");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_result_store_offload_and_path_traversal_guard() {
    let state = Arc::new(Mutex::new(MockJiraState::default()));
    let base_url = start_mock_jira(state).await;
    let tmp = TempDir::new().unwrap();
    add_profile(&tmp, &base_url, false);

    let (code, stdout, _) = run_cli(&tmp, &["easy", "--result-mode", "file"]);
    assert_eq!(code, 0);
    let env: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(env["stored"], true);
    let file = env["file"].as_str().unwrap();

    // tmp list + tmp cat roundtrip
    let (code, list_out, _) = run_cli(&tmp, &["tmp", "list"]);
    assert_eq!(code, 0);
    let listed: Value = serde_json::from_str(&list_out).unwrap();
    assert_eq!(listed["files"].as_array().unwrap().len(), 1);

    let (code, cat_out, _) = run_cli(&tmp, &["tmp", "cat", file]);
    assert_eq!(code, 0);
    let cat_json: Value = serde_json::from_str(&cat_out).unwrap();
    assert_eq!(cat_json["ok"], true);

    // Path traversal outside tmp dir is refused
    let outside = tmp.path().join("config.json");
    let (code, _, stderr) = run_cli(&tmp, &["tmp", "cat", outside.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert!(stderr.contains("Refusing to access path outside tmp dir"));
}
