pub mod diff;
pub mod ipc;
pub mod poller;
pub mod sinks;
pub mod store;

use crate::cache_store::CacheStore;
use crate::client::JiraClient;
use crate::config::{Config, get_profile, load_config};
use crate::daemon::diff::{event_matches_filter, event_matches_subscription};
use crate::daemon::poller::{
    PollerContext, RefreshRequest, extract_affected_keys_from_mutation, spawn_poller,
};
use crate::daemon::sinks::{deliver_once, deliver_with_retries, spawn_sink_dispatcher};
use crate::daemon::store::{DaemonStore, EventFilter, JiraEvent, Sink, Subscription};
use crate::errors::{AppError, AppResult};
use crate::keyring::hydrate_profile_from_keychain;
use crate::tools::{InvokeOptions, invoke_tool, resolve_tool_name};
use crate::utils::is_mutating_tool;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use futures::stream::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock, Semaphore, broadcast, mpsc, watch};
use tokio_stream::wrappers::BroadcastStream;

const SINGLEFLIGHT_CACHE_TTL_MS: u64 = 1_500;

#[derive(Clone)]
struct InFlightResult {
    finished_at: Instant,
    value: Result<Value, AppError>,
}

struct InFlightSlot {
    notify: Arc<Notify>,
    result: Mutex<Option<InFlightResult>>,
}

pub struct DaemonState {
    pub started_at: String,
    pub pid: u32,
    pub config_path: PathBuf,
    pub cache_dir: PathBuf,
    pub socket_path: PathBuf,
    pub http_addr: Option<String>,
    pub http_token: Option<String>,
    pub store: Arc<Mutex<DaemonStore>>,
    pub event_tx: broadcast::Sender<JiraEvent>,
    pub poke: Arc<Notify>,
    pub refresh_tx: mpsc::UnboundedSender<RefreshRequest>,
    pub clients: Arc<RwLock<HashMap<String, JiraClient>>>,
    pub shutdown_tx: watch::Sender<bool>,
    semaphores: Mutex<HashMap<String, Arc<Semaphore>>>,
    inflight: Mutex<HashMap<String, Arc<InFlightSlot>>>,
}

impl DaemonState {
    fn profile_semaphore(&self, profile_id: &str) -> Arc<Semaphore> {
        let mut map = self.semaphores.lock().unwrap();
        map.entry(profile_id.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(8)))
            .clone()
    }

    async fn resolve_client(
        &self,
        config_path: Option<&str>,
        profile_id: Option<&str>,
    ) -> AppResult<(String, JiraClient)> {
        let cfg_path = config_path
            .map(PathBuf::from)
            .unwrap_or_else(|| self.config_path.clone());
        let config: Config = load_config(&cfg_path)?;
        let profile = get_profile(&config, profile_id)?;
        let resolved_id = profile.id.clone().unwrap_or_else(|| "default".to_string());
        let cache_key = format!("{}::{}", cfg_path.display(), resolved_id);

        {
            let clients = self.clients.read().await;
            if let Some(c) = clients.get(&cache_key) {
                return Ok((resolved_id, c.clone()));
            }
        }
        let hydrated = hydrate_profile_from_keychain(&cfg_path, &profile)?;
        let client = JiraClient::new(hydrated)?;
        {
            let mut clients = self.clients.write().await;
            clients.insert(cache_key, client.clone());
        }
        Ok((resolved_id, client))
    }

    async fn execute_singleflight_or_direct(
        &self,
        key: Option<String>,
        profile_id: &str,
        fut: impl std::future::Future<Output = AppResult<Value>>,
    ) -> AppResult<Value> {
        let Some(sf_key) = key else {
            let sem = self.profile_semaphore(profile_id);
            let _permit = sem.acquire().await.map_err(|_| AppError::generic("semaphore closed"))?;
            return fut.await;
        };

        let (slot, is_leader) = {
            let mut map = self.inflight.lock().unwrap();
            // Prune expired entries opportunistically
            map.retain(|_, s| {
                s.result
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_none_or(|r| r.finished_at.elapsed() < Duration::from_millis(SINGLEFLIGHT_CACHE_TTL_MS))
            });
            if let Some(existing) = map.get(&sf_key) {
                (Arc::clone(existing), false)
            } else {
                let fresh = Arc::new(InFlightSlot {
                    notify: Arc::new(Notify::new()),
                    result: Mutex::new(None),
                });
                map.insert(sf_key.clone(), Arc::clone(&fresh));
                (fresh, true)
            }
        };

        if !is_leader {
            loop {
                if let Some(ref res) = *slot.result.lock().unwrap() {
                    return res.value.clone();
                }
                slot.notify.notified().await;
            }
        }

        let sem = self.profile_semaphore(profile_id);
        let outcome = match sem.acquire().await {
            Ok(_permit) => fut.await,
            Err(_) => Err(AppError::generic("semaphore closed")),
        };
        {
            let mut res_guard = slot.result.lock().unwrap();
            *res_guard = Some(InFlightResult {
                finished_at: Instant::now(),
                value: outcome.clone(),
            });
        }
        slot.notify.notify_waiters();
        outcome
    }
}

#[derive(Debug, Clone)]
pub struct DaemonOptions {
    pub config_path: PathBuf,
    pub cache_dir: PathBuf,
    pub socket_path: PathBuf,
    pub http_addr: Option<String>,
    pub http_token: Option<String>,
}

pub async fn run_daemon(opts: DaemonOptions) -> AppResult<()> {
    std::fs::create_dir_all(&opts.cache_dir)?;
    let db_path = opts.cache_dir.join("daemon.sqlite");
    let store = Arc::new(Mutex::new(DaemonStore::open(&db_path)?));

    // Clean up stale socket if no live daemon owns it
    if opts.socket_path.exists() {
        if ipc::ping_socket(&opts.socket_path).await.is_ok() {
            return Err(AppError::cli_code(
                format!(
                    "Another jira-cli daemon is already running at {}",
                    opts.socket_path.display()
                ),
                "DAEMON_ALREADY_RUNNING",
            ));
        }
        let _ = std::fs::remove_file(&opts.socket_path);
    }

    if let Some(parent) = opts.socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Generate bearer token for optional loopback HTTP server
    let http_token = if opts.http_addr.is_some() {
        let tok = opts.http_token.clone().unwrap_or_else(generate_token);
        let tok_path = opts.cache_dir.join("daemon.token");
        std::fs::write(&tok_path, format!("{tok}\n"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600));
        }
        Some(tok)
    } else {
        None
    };

    let pid_path = opts.cache_dir.join("daemon.pid");
    let pid = std::process::id();
    let _ = std::fs::write(&pid_path, format!("{pid}\n"));

    let (event_tx, _) = broadcast::channel::<JiraEvent>(4096);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (refresh_tx, refresh_rx) = mpsc::unbounded_channel::<RefreshRequest>();
    let poke = Arc::new(Notify::new());
    let clients = Arc::new(RwLock::new(HashMap::new()));

    let state = Arc::new(DaemonState {
        started_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        pid,
        config_path: opts.config_path.clone(),
        cache_dir: opts.cache_dir.clone(),
        socket_path: opts.socket_path.clone(),
        http_addr: opts.http_addr.clone(),
        http_token: http_token.clone(),
        store: Arc::clone(&store),
        event_tx: event_tx.clone(),
        poke: Arc::clone(&poke),
        refresh_tx,
        clients: Arc::clone(&clients),
        shutdown_tx: shutdown_tx.clone(),
        semaphores: Mutex::new(HashMap::new()),
        inflight: Mutex::new(HashMap::new()),
    });

    // Spawn background poller & sink dispatcher
    let poller_ctx = Arc::new(PollerContext {
        config_path: opts.config_path.clone(),
        store: Arc::clone(&store),
        event_tx: event_tx.clone(),
        poke: Arc::clone(&poke),
        clients: Arc::clone(&clients),
    });
    spawn_poller(poller_ctx, refresh_rx, shutdown_rx.clone());
    spawn_sink_dispatcher(
        Arc::clone(&store),
        event_tx.subscribe(),
        shutdown_rx.clone(),
    );

    let ipc_router = build_router(Arc::clone(&state), false);
    #[cfg(unix)]
    let ipc_listener = {
        let listener = tokio::net::UnixListener::bind(&opts.socket_path).map_err(|e| {
            AppError::generic(format!(
                "Failed to bind Unix socket {}: {e}",
                opts.socket_path.display()
            ))
        })?;
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&opts.socket_path, std::fs::Permissions::from_mode(0o600));
        listener
    };
    #[cfg(not(unix))]
    let ipc_listener = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| AppError::generic(format!("Failed to bind local IPC listener: {e}")))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| AppError::generic(format!("Failed to read IPC listener address: {e}")))?;
        std::fs::write(&opts.socket_path, format!("{local_addr}\n"))?;
        listener
    };

    // Optional loopback HTTP/SSE listener
    let http_handle = if let Some(ref addr) = opts.http_addr {
        let tcp = tokio::net::TcpListener::bind(addr).await.map_err(|e| {
            AppError::generic(format!("Failed to bind HTTP listener {addr}: {e}"))
        })?;
        let http_router = build_router(Arc::clone(&state), true);
        let mut rx = shutdown_rx.clone();
        Some(tokio::spawn(async move {
            let _ = axum::serve(tcp, http_router)
                .with_graceful_shutdown(async move {
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await;
        }))
    } else {
        None
    };

    // Listen for SIGINT/SIGTERM
    let sig_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let terminate = async {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sig.recv().await;
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();

        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate => {}
        }
        let _ = sig_tx.send(true);
    });

    let mut ipc_shutdown = shutdown_rx.clone();
    axum::serve(ipc_listener, ipc_router)
        .with_graceful_shutdown(async move {
            while !*ipc_shutdown.borrow() {
                if ipc_shutdown.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .map_err(|e| AppError::generic(format!("Daemon server error: {e}")))?;

    if let Some(h) = http_handle {
        let _ = h.await;
    }
    let _ = std::fs::remove_file(&opts.socket_path);
    let _ = std::fs::remove_file(&pid_path);
    Ok(())
}

fn generate_token() -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(std::process::id().to_le_bytes());
    h.update(Utc::now().timestamp_nanos_opt().unwrap_or(0).to_le_bytes());
    h.update(format!("{:?}", Instant::now()).as_bytes());
    hex::encode(h.finalize())
}

fn build_router(state: Arc<DaemonState>, require_bearer: bool) -> Router {
    let app = Router::new()
        .route("/v1/health", get(handle_health))
        .route("/v1/status", get(handle_status))
        .route("/v1/invoke", post(handle_invoke))
        .route("/v1/subscriptions", get(handle_list_subs).post(handle_upsert_sub))
        .route("/v1/subscriptions/{id}", delete(handle_delete_sub))
        .route("/v1/hooks", get(handle_list_sinks).post(handle_upsert_sink))
        .route("/v1/hooks/{id}", delete(handle_delete_sink))
        .route("/v1/hooks/{id}/test", post(handle_test_sink))
        .route("/v1/hooks/{id}/replay", post(handle_replay_sink))
        .route("/v1/events", get(handle_poll_events))
        .route("/v1/events/stream", get(handle_stream_events))
        .route("/v1/events/changed", post(handle_changed_events))
        .route("/v1/events/snapshots", post(handle_snapshots))
        .route("/v1/events/ack", post(handle_ack_cursor))
        .route("/v1/workflow/apply", post(handle_workflow_apply))
        .route("/v1/workflow/export", get(handle_workflow_export))
        .route("/v1/poke", post(handle_poke))
        .route("/v1/reload", post(handle_reload))
        .route("/v1/shutdown", post(handle_shutdown))
        .with_state(Arc::clone(&state));

    if require_bearer {
        app.layer(axum::middleware::from_fn_with_state(
            state,
            bearer_auth_middleware,
        ))
    } else {
        app
    }
}

async fn bearer_auth_middleware(
    State(state): State<Arc<DaemonState>>,
    headers: HeaderMap,
    req: axum::http::Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    if let Some(ref expected) = state.http_token {
        let provided = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "));
        if provided != Some(expected.as_str()) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "ok": false, "error": "Unauthorized", "message": "Valid Bearer token required" })),
            )
                .into_response();
        }
    }
    next.run(req).await
}

fn err_response(err: AppError) -> Response {
    let status = match err.status_code() {
        Some(c) if (400..600).contains(&c) => {
            StatusCode::from_u16(c).unwrap_or(StatusCode::BAD_GATEWAY)
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(err.to_error_json())).into_response()
}

async fn handle_health(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    let profiles = {
        let guard = state.store.lock().unwrap();
        guard.list_profile_health().unwrap_or_default()
    };
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "pid": state.pid,
        "startedAt": state.started_at,
        "socket": state.socket_path.to_string_lossy(),
        "http": state.http_addr,
        "profiles": profiles,
    }))
}

async fn handle_status(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    let (stats, profiles, subs, sinks) = {
        let guard = state.store.lock().unwrap();
        (
            guard.stats().unwrap_or(json!({})),
            guard.list_profile_health().unwrap_or_default(),
            guard.list_subscriptions().unwrap_or_default(),
            guard.list_sinks().unwrap_or_default(),
        )
    };
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "pid": state.pid,
        "startedAt": state.started_at,
        "socket": state.socket_path.to_string_lossy(),
        "http": state.http_addr,
        "stats": stats,
        "profiles": profiles,
        "subscriptions": subs,
        "hooks": sinks,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvokeRequest {
    tool: String,
    #[serde(default)]
    args: Value,
    #[serde(default)]
    perform_action: bool,
    config_path: Option<String>,
    profile: Option<String>,
    #[serde(default)]
    no_cache: bool,
    cache_dir: Option<String>,
    cache_ttl_days: Option<i64>,
}

async fn handle_invoke(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<InvokeRequest>,
) -> Response {
    let resolved_tool = match resolve_tool_name(&req.tool) {
        Ok(t) => t,
        Err(e) => return err_response(e),
    };
    let (profile_id, client) = match state
        .resolve_client(req.config_path.as_deref(), req.profile.as_deref())
        .await
    {
        Ok(pair) => pair,
        Err(e) => return err_response(e),
    };
    let cache = if req.no_cache {
        None
    } else {
        Some(CacheStore::new(
            req.cache_dir
                .map(PathBuf::from)
                .unwrap_or_else(|| state.cache_dir.clone()),
            req.cache_ttl_days.unwrap_or(30),
            &profile_id,
        ))
    };
    let opts = InvokeOptions {
        perform_action: req.perform_action,
        cache,
    };

    // Coalesce identical concurrent read calls unless --no-cache was requested
    let mutates = is_mutating_tool(&resolved_tool);
    let sf_key = if !mutates && !req.no_cache {
        Some(format!(
            "{profile_id}:{resolved_tool}:{}",
            serde_json::to_string(&req.args).unwrap_or_default()
        ))
    } else {
        None
    };

    let args_clone = req.args.clone();
    let tool_clone = resolved_tool.clone();
    let res = state
        .execute_singleflight_or_direct(sf_key, &profile_id, async move {
            invoke_tool(&client, &tool_clone, args_clone, &opts).await
        })
        .await;

    match res {
        Ok(val) => {
            // Write-through instantivity: refresh affected issue keys immediately after a real write
            let is_dry_run = val.get("dryRun").and_then(Value::as_bool) == Some(true);
            if mutates && !is_dry_run {
                let keys = extract_affected_keys_from_mutation(&req.args, &val);
                if !keys.is_empty() {
                    let _ = state.refresh_tx.send(RefreshRequest {
                        profile: profile_id,
                        keys,
                    });
                }
            }
            Json(json!({
                "ok": true,
                "tool": resolved_tool,
                "result": val,
                "via": "daemon",
            }))
            .into_response()
        }
        Err(e) => err_response(e),
    }
}

async fn handle_list_subs(State(state): State<Arc<DaemonState>>) -> Response {
    let guard = state.store.lock().unwrap();
    match guard.list_subscriptions() {
        Ok(subs) => Json(json!({ "ok": true, "subscriptions": subs })).into_response(),
        Err(e) => err_response(e),
    }
}

async fn handle_upsert_sub(
    State(state): State<Arc<DaemonState>>,
    Json(sub): Json<Subscription>,
) -> Response {
    if sub.id.trim().is_empty() {
        return err_response(AppError::generic("subscription id is required"));
    }
    let saved = {
        let guard = state.store.lock().unwrap();
        guard.upsert_subscription(sub)
    };
    match saved {
        Ok(s) => {
            state.poke.notify_one();
            Json(json!({ "ok": true, "subscription": s })).into_response()
        }
        Err(e) => err_response(e),
    }
}

async fn handle_delete_sub(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let guard = state.store.lock().unwrap();
    match guard.delete_subscription(&id) {
        Ok(deleted) => Json(json!({ "ok": true, "id": id, "deleted": deleted })).into_response(),
        Err(e) => err_response(e),
    }
}

async fn handle_list_sinks(State(state): State<Arc<DaemonState>>) -> Response {
    let guard = state.store.lock().unwrap();
    match guard.list_sinks() {
        Ok(sinks) => Json(json!({ "ok": true, "hooks": sinks })).into_response(),
        Err(e) => err_response(e),
    }
}

async fn handle_upsert_sink(
    State(state): State<Arc<DaemonState>>,
    Json(sink): Json<Sink>,
) -> Response {
    if sink.id.trim().is_empty() {
        return err_response(AppError::generic("hook id is required"));
    }
    if !matches!(sink.kind.as_str(), "exec" | "http" | "jsonl") {
        return err_response(AppError::generic("hook kind must be exec, http, or jsonl"));
    }
    let guard = state.store.lock().unwrap();
    match guard.upsert_sink(sink) {
        Ok(s) => Json(json!({ "ok": true, "hook": s })).into_response(),
        Err(e) => err_response(e),
    }
}

async fn handle_delete_sink(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let guard = state.store.lock().unwrap();
    match guard.delete_sink(&id) {
        Ok(deleted) => Json(json!({ "ok": true, "id": id, "deleted": deleted })).into_response(),
        Err(e) => err_response(e),
    }
}

async fn handle_test_sink(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let sink_opt = {
        let guard = state.store.lock().unwrap();
        guard.get_sink(&id).ok().flatten()
    };
    let Some(sink) = sink_opt else {
        return err_response(AppError::cli_code(
            format!("Hook not found: {id}"),
            "HOOK_NOT_FOUND",
        ));
    };
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let sample = JiraEvent {
        seq: 0,
        dedupe_key: format!("test:{id}:{now}"),
        profile: "test".to_string(),
        issue_key: "TEST-0".to_string(),
        event_type: "hook.test".to_string(),
        occurred_at: now.clone(),
        detected_at: now,
        actor: None,
        payload: json!({ "message": "jira-cli hook test event" }),
    };
    let http = reqwest::Client::new();
    match deliver_once(&http, &sink, &[sample]).await {
        Ok(res) => Json(json!({ "ok": true, "hookId": id, "delivery": res })).into_response(),
        Err(e) => err_response(e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplayRequest {
    #[serde(default)]
    after_seq: i64,
    #[serde(default = "default_replay_limit")]
    limit: usize,
}
fn default_replay_limit() -> usize {
    100
}

async fn handle_replay_sink(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<ReplayRequest>,
) -> Response {
    let (sink_opt, sub_opt, events) = {
        let guard = state.store.lock().unwrap();
        let sink = guard.get_sink(&id).ok().flatten();
        let sub = sink
            .as_ref()
            .and_then(|s| s.subscription_id.as_deref())
            .and_then(|sid| guard.get_subscription(sid).ok().flatten());
        let evts = guard
            .poll_events(req.after_seq, None, None, None, req.limit)
            .unwrap_or_default();
        (sink, sub, evts)
    };
    let Some(sink) = sink_opt else {
        return err_response(AppError::cli_code(
            format!("Hook not found: {id}"),
            "HOOK_NOT_FOUND",
        ));
    };
    let matched: Vec<JiraEvent> = events
        .into_iter()
        .filter(|e| {
            sub_opt
                .as_ref()
                .is_none_or(|sub| event_matches_subscription(e, sub))
                && event_matches_filter(e, &sink.filter)
        })
        .collect();
    if matched.is_empty() {
        return Json(json!({ "ok": true, "hookId": id, "replayed": 0 })).into_response();
    }
    let http = reqwest::Client::new();
    match deliver_with_retries(&http, &sink, &matched).await {
        Ok(res) => {
            let last_seq = matched.last().map(|e| e.seq).unwrap_or(0);
            let guard = state.store.lock().unwrap();
            let _ = guard.record_sink_delivery(&sink.id, last_seq);
            Json(json!({
                "ok": true,
                "hookId": id,
                "replayed": matched.len(),
                "lastSeq": last_seq,
                "delivery": res,
            }))
            .into_response()
        }
        Err(e) => err_response(e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PollQuery {
    after_seq: Option<i64>,
    consumer: Option<String>,
    subscription: Option<String>,
    profile: Option<String>,
    issue_key: Option<String>,
    since: Option<String>,
    event_types: Option<String>,
    limit: Option<usize>,
    auto_ack: Option<bool>,
}

async fn handle_poll_events(
    State(state): State<Arc<DaemonState>>,
    Query(q): Query<PollQuery>,
) -> Response {
    let (after_seq, sub_opt, events, latest_seq) = {
        let guard = state.store.lock().unwrap();
        let start_seq = match (q.after_seq, q.consumer.as_deref()) {
            (Some(s), _) => s,
            (None, Some(cid)) => guard.get_consumer_cursor(cid).unwrap_or(0),
            (None, None) => 0,
        };
        let sub = q
            .subscription
            .as_deref()
            .and_then(|sid| guard.get_subscription(sid).ok().flatten());
        let prof = q
            .profile
            .as_deref()
            .or_else(|| sub.as_ref().map(|s| s.profile.as_str()));
        let norm_since = crate::daemon::store::normalize_utc_iso(q.since.as_deref())
            .or_else(|| q.since.clone());
        let raw = guard
            .poll_events(
                start_seq,
                prof,
                q.issue_key.as_deref(),
                norm_since.as_deref(),
                q.limit.unwrap_or(200),
            )
            .unwrap_or_default();
        let latest = guard.latest_seq().unwrap_or(0);
        (start_seq, sub, raw, latest)
    };

    let extra_filter = EventFilter {
        event_types: q
            .event_types
            .as_deref()
            .map(crate::utils::parse_csv)
            .unwrap_or_default(),
        ..Default::default()
    };

    let filtered: Vec<JiraEvent> = events
        .into_iter()
        .filter(|e| {
            sub_opt
                .as_ref()
                .is_none_or(|sub| event_matches_subscription(e, sub))
                && event_matches_filter(e, &extra_filter)
        })
        .collect();

    let next_seq = filtered.last().map(|e| e.seq).unwrap_or(after_seq);
    if q.auto_ack == Some(true) {
        if let Some(ref cid) = q.consumer {
            let guard = state.store.lock().unwrap();
            let _ = guard.set_consumer_cursor(cid, next_seq);
        }
    }

    Json(json!({
        "ok": true,
        "afterSeq": after_seq,
        "nextSeq": next_seq,
        "latestSeq": latest_seq,
        "count": filtered.len(),
        "events": filtered,
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamQuery {
    after_seq: Option<i64>,
    consumer: Option<String>,
    subscription: Option<String>,
    profile: Option<String>,
    issue_key: Option<String>,
    event_types: Option<String>,
    format: Option<String>, // "sse" (default) | "ndjson"
}

async fn handle_stream_events(
    State(state): State<Arc<DaemonState>>,
    Query(q): Query<StreamQuery>,
) -> Response {
    // Subscribe BEFORE reading backlog so zero events can be missed in the handoff window!
    let live_rx = state.event_tx.subscribe();

    let (start_seq, sub_opt, backlog) = {
        let guard = state.store.lock().unwrap();
        let start = match (q.after_seq, q.consumer.as_deref()) {
            (Some(s), _) => s,
            (None, Some(cid)) => guard.get_consumer_cursor(cid).unwrap_or(0),
            (None, None) => guard.latest_seq().unwrap_or(0),
        };
        let sub = q
            .subscription
            .as_deref()
            .and_then(|sid| guard.get_subscription(sid).ok().flatten());
        let prof = q
            .profile
            .as_deref()
            .or_else(|| sub.as_ref().map(|s| s.profile.as_str()));
        let replay = guard
            .poll_events(start, prof, q.issue_key.as_deref(), None, 2000)
            .unwrap_or_default();
        (start, sub, replay)
    };

    let extra_filter = EventFilter {
        event_types: q
            .event_types
            .as_deref()
            .map(crate::utils::parse_csv)
            .unwrap_or_default(),
        keys: q.issue_key.clone().into_iter().collect(),
        ..Default::default()
    };
    let profile_filter = q.profile.clone();

    let matches_fn = move |evt: &JiraEvent| -> bool {
        if let Some(ref p) = profile_filter {
            if evt.profile != *p {
                return false;
            }
        }
        if let Some(ref sub) = sub_opt {
            if !event_matches_subscription(evt, sub) {
                return false;
            }
        }
        event_matches_filter(evt, &extra_filter)
    };

    let filtered_backlog: Vec<JiraEvent> = backlog
        .into_iter()
        .filter(|e| matches_fn(e))
        .collect();
    let last_replayed = filtered_backlog
        .last()
        .map(|e| e.seq)
        .unwrap_or(start_seq);

    let live_stream = BroadcastStream::new(live_rx).filter_map(move |item| {
        let ok_evt = match item {
            Ok(evt) if evt.seq > last_replayed && matches_fn(&evt) => Some(evt),
            _ => None,
        };
        std::future::ready(ok_evt)
    });

    let combined = futures::stream::iter(filtered_backlog).chain(live_stream);

    if q.format.as_deref() == Some("ndjson") {
        let byte_stream = combined.map(|evt| {
            let line = format!("{}\n", serde_json::to_string(&evt).unwrap_or_default());
            Ok::<_, Infallible>(axum::body::Bytes::from(line))
        });
        Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/x-ndjson")
            .header("Cache-Control", "no-cache")
            .body(Body::from_stream(byte_stream))
            .unwrap()
    } else {
        let sse_stream = combined.map(|evt| {
            let data = serde_json::to_string(&evt).unwrap_or_default();
            Ok::<_, Infallible>(
                SseEvent::default()
                    .id(evt.seq.to_string())
                    .event(evt.event_type)
                    .data(data),
            )
        });
        Sse::new(sse_stream)
            .keep_alive(
                KeepAlive::new()
                    .interval(Duration::from_secs(15))
                    .text("keepalive"),
            )
            .into_response()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangedRequest {
    profile: Option<String>,
    #[serde(default)]
    projects: Vec<String>,
    #[serde(default)]
    also: Vec<String>,
    since: String,
    #[serde(default = "default_max_stale_ms")]
    max_stale_ms: u64,
}
fn default_max_stale_ms() -> u64 {
    60_000
}

async fn handle_changed_events(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<ChangedRequest>,
) -> Response {
    let config = match load_config(&state.config_path) {
        Ok(c) => c,
        Err(e) => return err_response(e),
    };
    let profile_id = match get_profile(&config, req.profile.as_deref()) {
        Ok(p) => p.id.unwrap_or_else(|| "default".to_string()),
        Err(e) => return err_response(e),
    };

    let norm_since = crate::daemon::store::normalize_utc_iso(Some(&req.since))
        .unwrap_or_else(|| req.since.clone());

    let (health, subs, raw_changed) = {
        let guard = state.store.lock().unwrap();
        let h = guard.get_profile_health(&profile_id).ok().flatten();
        let s = guard.list_subscriptions().unwrap_or_default();
        let c = guard
            .list_changed_issues(&profile_id, &norm_since)
            .unwrap_or_default();
        (h, s, c)
    };

    let is_fresh = health.as_ref().is_some_and(|h| {
        h.health == "ok"
            && h.last_probe_at.as_deref().is_some_and(|lp| {
                chrono::DateTime::parse_from_rfc3339(lp)
                    .map(|dt| {
                        (Utc::now() - dt.with_timezone(&Utc)).num_milliseconds()
                            <= req.max_stale_ms as i64
                    })
                    .unwrap_or(false)
            })
    });

    // Check whether active subscriptions cover all requested projects
    let covered_projects: std::collections::BTreeSet<String> = subs
        .iter()
        .filter(|s| s.enabled && s.profile == profile_id)
        .flat_map(|s| s.projects.iter().map(|p| p.to_ascii_uppercase()))
        .collect();
    let covered_keys: std::collections::BTreeSet<String> = subs
        .iter()
        .filter(|s| s.enabled && s.profile == profile_id)
        .flat_map(|s| s.keys.iter().map(|k| k.to_ascii_uppercase()))
        .collect();

    let projects_covered = req
        .projects
        .iter()
        .all(|p| covered_projects.contains(&p.to_ascii_uppercase()));
    let also_covered = req.also.iter().all(|k| {
        let ku = k.to_ascii_uppercase();
        let p = ku.split('-').next().unwrap_or("");
        covered_projects.contains(p) || covered_keys.contains(&ku)
    });

    let items: Vec<Value> = raw_changed
        .into_iter()
        .filter(|(k, _)| {
            let ku = k.to_ascii_uppercase();
            let p = ku.split('-').next().unwrap_or("");
            req.projects.iter().any(|rp| rp.eq_ignore_ascii_case(p))
                || req.also.iter().any(|ak| ak.eq_ignore_ascii_case(&ku))
        })
        .map(|(key, at)| json!({ "key": key, "at": at }))
        .collect();

    Json(json!({
        "ok": true,
        "profile": profile_id,
        "fresh": is_fresh && projects_covered && also_covered,
        "complete": is_fresh && projects_covered && also_covered,
        "health": health,
        "items": items,
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotsRequest {
    profile: Option<String>,
    keys: Vec<String>,
    #[serde(default = "default_max_stale_ms")]
    max_stale_ms: u64,
}

async fn handle_snapshots(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<SnapshotsRequest>,
) -> Response {
    let config = match load_config(&state.config_path) {
        Ok(c) => c,
        Err(e) => return err_response(e),
    };
    let profile_id = match get_profile(&config, req.profile.as_deref()) {
        Ok(p) => p.id.unwrap_or_else(|| "default".to_string()),
        Err(e) => return err_response(e),
    };
    let guard = state.store.lock().unwrap();
    let health = guard.get_profile_health(&profile_id).ok().flatten();
    let probe_fresh = health.as_ref().is_some_and(|h| {
        h.health == "ok"
            && h.last_probe_at.as_deref().is_some_and(|lp| {
                chrono::DateTime::parse_from_rfc3339(lp)
                    .map(|dt| {
                        (Utc::now() - dt.with_timezone(&Utc)).num_milliseconds()
                            <= req.max_stale_ms as i64
                    })
                    .unwrap_or(false)
            })
    });

    let mut snapshots = Vec::new();
    let mut missing = Vec::new();
    let mut cold = Vec::new();

    for key in &req.keys {
        let ku = key.to_ascii_uppercase();
        match guard.get_issue_state(&profile_id, &ku).ok().flatten() {
            None => cold.push(ku),
            Some(row) if row.missing => missing.push(ku),
            Some(row) => {
                snapshots.push(json!({
                    "key": row.issue_key,
                    "updatedAt": row.updated_at,
                    "hydratedAt": row.hydrated_at,
                    "commentsComplete": row.comments_complete,
                    "changelogComplete": row.changelog_complete,
                    "historyHead": row.history_head,
                    "issue": row.raw_issue,
                }));
            }
        }
    }

    Json(json!({
        "ok": true,
        "profile": profile_id,
        "fresh": probe_fresh && cold.is_empty(),
        "snapshots": snapshots,
        "missing": missing,
        "cold": cold,
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AckRequest {
    consumer: String,
    seq: i64,
}

async fn handle_ack_cursor(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<AckRequest>,
) -> Response {
    if req.consumer.trim().is_empty() {
        return err_response(AppError::generic("consumer is required"));
    }
    let guard = state.store.lock().unwrap();
    match guard.set_consumer_cursor(&req.consumer, req.seq) {
        Ok(()) => Json(json!({ "ok": true, "consumer": req.consumer, "seq": req.seq })).into_response(),
        Err(e) => err_response(e),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowManifest {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    #[serde(default)]
    pub subscriptions: Vec<Subscription>,
    #[serde(default)]
    pub hooks: Vec<Sink>,
}

fn default_manifest_version() -> u32 {
    1
}

async fn handle_workflow_apply(
    State(state): State<Arc<DaemonState>>,
    Json(manifest): Json<WorkflowManifest>,
) -> Response {
    let mut applied_subs = Vec::new();
    let mut applied_hooks = Vec::new();
    {
        let guard = state.store.lock().unwrap();
        for sub in manifest.subscriptions {
            match guard.upsert_subscription(sub) {
                Ok(s) => applied_subs.push(s.id),
                Err(e) => return err_response(e),
            }
        }
        for hook in manifest.hooks {
            if !matches!(hook.kind.as_str(), "exec" | "http" | "jsonl") {
                return err_response(AppError::generic(format!(
                    "Unsupported hook kind: {}",
                    hook.kind
                )));
            }
            match guard.upsert_sink(hook) {
                Ok(h) => applied_hooks.push(h.id),
                Err(e) => return err_response(e),
            }
        }
    }
    state.poke.notify_one();
    Json(json!({
        "ok": true,
        "subscriptions": applied_subs,
        "hooks": applied_hooks,
    }))
    .into_response()
}

async fn handle_workflow_export(State(state): State<Arc<DaemonState>>) -> Response {
    let guard = state.store.lock().unwrap();
    let subscriptions = guard.list_subscriptions().unwrap_or_default();
    let hooks = guard.list_sinks().unwrap_or_default();
    Json(json!({
        "ok": true,
        "workflow": WorkflowManifest {
            version: 1,
            subscriptions,
            hooks,
        }
    }))
    .into_response()
}

async fn handle_poke(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    state.poke.notify_one();
    Json(json!({ "ok": true, "poked": true }))
}

async fn handle_reload(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    {
        let mut clients = state.clients.write().await;
        clients.clear();
    }
    state.poke.notify_one();
    Json(json!({ "ok": true, "reloaded": true }))
}

async fn handle_shutdown(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    let _ = state.shutdown_tx.send(true);
    Json(json!({ "ok": true, "shuttingDown": true }))
}

pub fn ensure_default_config_matches(config_path: &Path) -> bool {
    config_path == crate::config::default_config_path()
}
