use crate::client::JiraClient;
use crate::config::{Config, PreflightConfig, Profile, get_profile, load_config};
use crate::daemon::diff::diff_issue;
use crate::daemon::store::{
    DaemonStore, IssueStateRow, JiraEvent, ProfileHealthRow, Subscription, normalize_utc_iso,
};
use crate::errors::{AppError, AppResult};
use crate::keyring::hydrate_profile_from_keychain;
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::process::Command;
use tokio::sync::{Notify, broadcast, mpsc};

const BASE_HYDRATE_FIELDS: &[&str] = &[
    "summary",
    "status",
    "assignee",
    "reporter",
    "priority",
    "issuetype",
    "project",
    "comment",
    "updated",
    "created",
    "attachment",
    "issuelinks",
    "labels",
    "fixVersions",
    "components",
    "parent",
    "subtasks",
];

const MAX_KEYS_PER_BATCH: usize = 50;
const COMMENT_PAGE_SIZE: usize = 100;
const MAX_STRIP_ROUNDS: usize = 6;

fn missing_key_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"An issue with key '([A-Z][A-Z0-9]{1,9}-[0-9]{1,7})' does not exist for field 'key'\.")
            .unwrap()
    })
}

fn extract_absent_key(err: &AppError) -> Option<String> {
    if err.status_code() != Some(400) {
        return None;
    }
    let msg = err.to_string();
    missing_key_regex()
        .captures(&msg)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

#[derive(Debug, Clone)]
pub struct RefreshRequest {
    pub profile: String,
    pub keys: Vec<String>,
}

pub struct PollerContext {
    pub config_path: PathBuf,
    pub store: Arc<Mutex<DaemonStore>>,
    pub event_tx: broadcast::Sender<JiraEvent>,
    pub poke: Arc<Notify>,
    pub clients: Arc<tokio::sync::RwLock<HashMap<String, JiraClient>>>,
}

#[derive(Debug, Clone)]
enum PreflightVerdict {
    Ok,
    NeedsUser(String),
    Offline(String),
}

pub struct PreflightCacheEntry {
    checked_at: tokio::time::Instant,
    verdict: PreflightVerdict,
}

async fn check_preflight(
    cfg: &PreflightConfig,
    cache: &mut Option<PreflightCacheEntry>,
) -> PreflightVerdict {
    if cfg.command.is_empty() {
        return PreflightVerdict::Ok;
    }
    if let Some(entry) = cache {
        if entry.checked_at.elapsed() < std::time::Duration::from_millis(cfg.cooldown_ms) {
            return entry.verdict.clone();
        }
    }
    let mut cmd = Command::new(&cfg.command[0]);
    if cfg.command.len() > 1 {
        cmd.args(&cfg.command[1..]);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let verdict = match tokio::time::timeout(
        std::time::Duration::from_millis(cfg.timeout_ms.max(500)),
        cmd.output(),
    )
    .await
    {
        Ok(Ok(out)) => {
            let code = out.status.code().unwrap_or(-1);
            if code == cfg.expect_exit {
                PreflightVerdict::Ok
            } else if cfg.needs_user_exit == Some(code) {
                let text = String::from_utf8_lossy(&out.stdout);
                let detail = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| {
                        v.get("next_action")
                            .or_else(|| v.get("message"))
                            .and_then(Value::as_str)
                            .map(|s| s.to_string())
                    })
                    .unwrap_or_else(|| format!("Preflight command requires user action (exit {code})"));
                PreflightVerdict::NeedsUser(detail)
            } else {
                let err_text = String::from_utf8_lossy(&out.stderr);
                let detail = if err_text.trim().is_empty() {
                    format!("Preflight command exited {code}")
                } else {
                    err_text.trim().chars().take(240).collect()
                };
                PreflightVerdict::Offline(detail)
            }
        }
        Ok(Err(e)) => PreflightVerdict::Offline(format!("Preflight failed to run: {e}")),
        Err(_) => PreflightVerdict::Offline(format!(
            "Preflight timed out after {}ms",
            cfg.timeout_ms
        )),
    };

    *cache = Some(PreflightCacheEntry {
        checked_at: tokio::time::Instant::now(),
        verdict: verdict.clone(),
    });
    verdict
}

pub fn spawn_poller(
    ctx: Arc<PollerContext>,
    mut refresh_rx: mpsc::UnboundedReceiver<RefreshRequest>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut preflight_cache: HashMap<String, Option<PreflightCacheEntry>> = HashMap::new();
        let mut last_tick_by_profile: HashMap<String, tokio::time::Instant> = HashMap::new();
        let mut last_prune = tokio::time::Instant::now();

        loop {
            // Drain any immediate write-through key refreshes first
            let mut immediate_refreshes: HashMap<String, BTreeSet<String>> = HashMap::new();
            while let Ok(req) = refresh_rx.try_recv() {
                let set = immediate_refreshes.entry(req.profile).or_default();
                for k in req.keys {
                    set.insert(k);
                }
            }
            for (profile_id, keys) in immediate_refreshes {
                let key_vec: Vec<String> = keys.into_iter().collect();
                if let Ok(client) = get_or_build_client(&ctx, &profile_id).await {
                    let _ = hydrate_and_emit(
                        &ctx,
                        &client,
                        &profile_id,
                        &key_vec,
                        &[],
                        false,
                    )
                    .await;
                }
            }

            // Compute active subscriptions grouped by profile
            let subs = {
                let guard = ctx.store.lock().unwrap();
                guard.list_subscriptions().unwrap_or_default()
            };
            let mut by_profile: HashMap<String, Vec<Subscription>> = HashMap::new();
            for sub in subs {
                if sub.enabled {
                    by_profile.entry(sub.profile.clone()).or_default().push(sub);
                }
            }

            let mut next_sleep_ms: u64 = 1_000;
            let now_inst = tokio::time::Instant::now();

            for (profile_id, profile_subs) in &by_profile {
                let min_interval = profile_subs
                    .iter()
                    .map(|s| s.interval_ms)
                    .min()
                    .unwrap_or(5_000)
                    .clamp(250, 3_600_000);

                // Check error backoff stored in profile_state
                let health_row = {
                    let guard = ctx.store.lock().unwrap();
                    guard.get_profile_health(profile_id).ok().flatten()
                };
                if let Some(ref hr) = health_row {
                    if let Some(ref retry_str) = hr.next_retry_at {
                        if let Ok(retry_dt) = DateTime::parse_from_rfc3339(retry_str) {
                            let rem = retry_dt.with_timezone(&Utc) - Utc::now();
                            if rem.num_milliseconds() > 0 {
                                next_sleep_ms =
                                    next_sleep_ms.min((rem.num_milliseconds() as u64).max(100));
                                continue;
                            }
                        }
                    }
                }

                let due = match last_tick_by_profile.get(profile_id) {
                    None => true,
                    Some(prev) => prev.elapsed() >= std::time::Duration::from_millis(min_interval),
                };

                if !due {
                    let elapsed = last_tick_by_profile
                        .get(profile_id)
                        .map(|t| t.elapsed().as_millis() as u64)
                        .unwrap_or(0);
                    let remaining = min_interval.saturating_sub(elapsed).max(50);
                    next_sleep_ms = next_sleep_ms.min(remaining);
                    continue;
                }

                last_tick_by_profile.insert(profile_id.clone(), now_inst);
                let pf_entry = preflight_cache.entry(profile_id.clone()).or_insert(None);
                let _ = poll_profile_once(&ctx, profile_id, profile_subs, pf_entry).await;
                next_sleep_ms = next_sleep_ms.min(min_interval);
            }

            if last_prune.elapsed() > std::time::Duration::from_secs(3600) {
                last_prune = tokio::time::Instant::now();
                let guard = ctx.store.lock().unwrap();
                let _ = guard.prune_old_events(50_000, 14);
            }

            let sleep_dur = std::time::Duration::from_millis(next_sleep_ms.clamp(50, 2_000));
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = ctx.poke.notified() => {
                    // Reset timers so poked profile runs immediately
                    last_tick_by_profile.clear();
                    for entry in preflight_cache.values_mut() {
                        *entry = None;
                    }
                }
                Some(req) = refresh_rx.recv() => {
                    if let Ok(client) = get_or_build_client(&ctx, &req.profile).await {
                        let _ = hydrate_and_emit(
                            &ctx,
                            &client,
                            &req.profile,
                            &req.keys,
                            &[],
                            false,
                        )
                        .await;
                    }
                }
                _ = tokio::time::sleep(sleep_dur) => {}
            }
        }
    });
}

pub async fn get_or_build_client(ctx: &PollerContext, profile_id: &str) -> AppResult<JiraClient> {
    {
        let clients = ctx.clients.read().await;
        if let Some(c) = clients.get(profile_id) {
            return Ok(c.clone());
        }
    }
    let config: Config = load_config(&ctx.config_path)?;
    let explicit = if profile_id.is_empty() || profile_id == "default" {
        None
    } else {
        Some(profile_id)
    };
    let raw_profile = get_profile(&config, explicit)?;
    let hydrated = hydrate_profile_from_keychain(&ctx.config_path, &raw_profile)?;
    let client = JiraClient::new(hydrated)?;
    {
        let mut clients = ctx.clients.write().await;
        clients.insert(profile_id.to_string(), client.clone());
    }
    Ok(client)
}

fn load_profile_only(ctx: &PollerContext, profile_id: &str) -> AppResult<Profile> {
    let config = load_config(&ctx.config_path)?;
    let explicit = if profile_id.is_empty() || profile_id == "default" {
        None
    } else {
        Some(profile_id)
    };
    get_profile(&config, explicit)
}

fn format_jql_since(dt_utc: DateTime<Utc>, tz_name: Option<&str>) -> String {
    let margin = dt_utc - Duration::minutes(2);
    if let Some(name) = tz_name {
        if let Ok(tz) = name.parse::<Tz>() {
            return margin.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string();
        }
    }
    // Unknown Jira timezone: step back 26 hours (more than any UTC offset) so nothing is ever missed
    (margin - Duration::hours(26))
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

fn emit_health_change(
    ctx: &PollerContext,
    profile_id: &str,
    prev_health: Option<&str>,
    new_health: &str,
    detail: Option<&str>,
) {
    if prev_health == Some(new_health) {
        return;
    }
    // Initial startup transition into healthy `ok` is normal, not an incident or recovery.
    if new_health == "ok" && matches!(prev_health, None | Some("idle")) {
        return;
    }
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let dedupe = format!("health:{profile_id}:{new_health}:{now}");
    let inserted = {
        let guard = ctx.store.lock().unwrap();
        guard
            .insert_event(
                &dedupe,
                profile_id,
                "_daemon",
                "daemon.health_changed",
                &now,
                None,
                &json!({
                    "from": prev_health,
                    "to": new_health,
                    "detail": detail,
                }),
            )
            .ok()
            .flatten()
    };
    if let Some(evt) = inserted {
        let _ = ctx.event_tx.send(evt);
    }
}

pub async fn poll_profile_once(
    ctx: &PollerContext,
    profile_id: &str,
    subs: &[Subscription],
    preflight_cache: &mut Option<PreflightCacheEntry>,
) -> AppResult<()> {
    let now = Utc::now();
    let now_iso = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let prev_health_row = {
        let guard = ctx.store.lock().unwrap();
        guard.get_profile_health(profile_id).ok().flatten()
    };
    let prev_health_str = prev_health_row.as_ref().map(|r| r.health.clone());

    // 1. Optional profile preflight check (e.g. corporate VPN gate)
    if let Ok(prof) = load_profile_only(ctx, profile_id) {
        if let Some(ref pf) = prof.preflight {
            match check_preflight(pf, preflight_cache).await {
                PreflightVerdict::Ok => {}
                PreflightVerdict::NeedsUser(detail) => {
                    let next_retry = (now + Duration::milliseconds(pf.cooldown_ms as i64))
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                    let row = ProfileHealthRow {
                        profile: profile_id.to_string(),
                        timezone: prev_health_row.as_ref().and_then(|r| r.timezone.clone()),
                        watermark_utc: prev_health_row
                            .as_ref()
                            .and_then(|r| r.watermark_utc.clone()),
                        last_probe_at: prev_health_row
                            .as_ref()
                            .and_then(|r| r.last_probe_at.clone()),
                        last_sweep_at: prev_health_row
                            .as_ref()
                            .and_then(|r| r.last_sweep_at.clone()),
                        health: "needs-user".to_string(),
                        health_detail: Some(detail.clone()),
                        consecutive_errors: prev_health_row
                            .as_ref()
                            .map(|r| r.consecutive_errors + 1)
                            .unwrap_or(1),
                        next_retry_at: Some(next_retry),
                        updated_at: now_iso,
                    };
                    {
                        let guard = ctx.store.lock().unwrap();
                        let _ = guard.upsert_profile_health(&row);
                    }
                    emit_health_change(
                        ctx,
                        profile_id,
                        prev_health_str.as_deref(),
                        "needs-user",
                        Some(&detail),
                    );
                    return Ok(());
                }
                PreflightVerdict::Offline(detail) => {
                    let next_retry = (now + Duration::milliseconds(pf.cooldown_ms as i64))
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                    let row = ProfileHealthRow {
                        profile: profile_id.to_string(),
                        timezone: prev_health_row.as_ref().and_then(|r| r.timezone.clone()),
                        watermark_utc: prev_health_row
                            .as_ref()
                            .and_then(|r| r.watermark_utc.clone()),
                        last_probe_at: prev_health_row
                            .as_ref()
                            .and_then(|r| r.last_probe_at.clone()),
                        last_sweep_at: prev_health_row
                            .as_ref()
                            .and_then(|r| r.last_sweep_at.clone()),
                        health: "offline".to_string(),
                        health_detail: Some(detail.clone()),
                        consecutive_errors: prev_health_row
                            .as_ref()
                            .map(|r| r.consecutive_errors + 1)
                            .unwrap_or(1),
                        next_retry_at: Some(next_retry),
                        updated_at: now_iso,
                    };
                    {
                        let guard = ctx.store.lock().unwrap();
                        let _ = guard.upsert_profile_health(&row);
                    }
                    emit_health_change(
                        ctx,
                        profile_id,
                        prev_health_str.as_deref(),
                        "offline",
                        Some(&detail),
                    );
                    return Ok(());
                }
            }
        }
    }

    let client = match get_or_build_client(ctx, profile_id).await {
        Ok(c) => c,
        Err(err) => {
            record_poll_error(ctx, profile_id, prev_health_row.as_ref(), &err);
            return Err(err);
        }
    };

    // 2. Ensure Jira timezone is known
    let mut timezone = prev_health_row.as_ref().and_then(|r| r.timezone.clone());
    if timezone.is_none() {
        match client.get_current_user().await {
            Ok(me) => {
                timezone = me
                    .get("timeZone")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string());
            }
            Err(err) => {
                record_poll_error(ctx, profile_id, prev_health_row.as_ref(), &err);
                return Err(err);
            }
        }
    }

    // 3. Build union scope across all enabled subscriptions for this profile
    let mut projects: BTreeSet<String> = BTreeSet::new();
    let mut explicit_keys: BTreeSet<String> = BTreeSet::new();
    let mut custom_jqls: Vec<String> = Vec::new();
    let mut extra_fields: BTreeSet<String> = BTreeSet::new();
    let mut emit_initial = false;
    let mut min_sweep_ms: u64 = 180_000;

    for sub in subs {
        for p in &sub.projects {
            projects.insert(p.to_ascii_uppercase());
        }
        for k in &sub.keys {
            explicit_keys.insert(k.to_ascii_uppercase());
        }
        if let Some(ref j) = sub.jql {
            if !j.trim().is_empty() {
                custom_jqls.push(j.trim().to_string());
            }
        }
        for ef in &sub.extra_fields {
            if !ef.trim().is_empty() {
                extra_fields.insert(ef.trim().to_string());
            }
        }
        if sub.emit_initial {
            emit_initial = true;
        }
        min_sweep_ms = min_sweep_ms.min(sub.sweep_interval_ms);
    }

    let extra_fields_vec: Vec<String> = extra_fields.into_iter().collect();

    // Determine whether we need a periodic sweep of explicit keys (catches silent comment deletions)
    let sweep_due = match prev_health_row.as_ref().and_then(|r| r.last_sweep_at.as_deref()) {
        None => true,
        Some(prev_s) => DateTime::parse_from_rfc3339(prev_s)
            .map(|dt| (now - dt.with_timezone(&Utc)).num_milliseconds() >= min_sweep_ms as i64)
            .unwrap_or(true),
    };

    // Determine watermark for Tier A lightweight probe
    let existing_watermark = prev_health_row
        .as_ref()
        .and_then(|r| r.watermark_utc.as_deref())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let is_first_probe = existing_watermark.is_none();
    let probe_since = existing_watermark.unwrap_or_else(|| now - Duration::minutes(10));
    let jql_since = format_jql_since(probe_since, timezone.as_deref());

    let mut keys_to_hydrate: BTreeSet<String> = BTreeSet::new();
    let mut missing_candidates: BTreeSet<String> = BTreeSet::new();
    let mut max_seen_updated: Option<DateTime<Utc>> = existing_watermark;

    // 4. Tier A: Fast Watermark Probe (only requests `fields: ["updated"]`!)
    let mut active_explicit: Vec<String> = explicit_keys.iter().cloned().collect();
    if !projects.is_empty() || !active_explicit.is_empty() || !custom_jqls.is_empty() {
        for _ in 0..=MAX_STRIP_ROUNDS {
            let mut scope_clauses: Vec<String> = Vec::new();
            if !projects.is_empty() {
                let list: Vec<&str> = projects.iter().map(|s| s.as_str()).collect();
                scope_clauses.push(format!("project in ({})", list.join(", ")));
            }
            if !active_explicit.is_empty() {
                scope_clauses.push(format!("key in ({})", active_explicit.join(",")));
            }
            for cj in &custom_jqls {
                scope_clauses.push(format!("({cj})"));
            }
            if scope_clauses.is_empty() {
                break;
            }
            let scope = if scope_clauses.len() == 1 {
                scope_clauses[0].clone()
            } else {
                format!("({})", scope_clauses.join(" OR "))
            };
            let jql = if is_first_probe && !active_explicit.is_empty() && projects.is_empty() && custom_jqls.is_empty() {
                format!("{scope} ORDER BY updated DESC")
            } else {
                format!("{scope} AND updated >= \"{jql_since}\" ORDER BY updated DESC")
            };

            match probe_updated_pages(&client, &jql).await {
                Ok(rows) => {
                    for (key, upd_str) in rows {
                        let norm_upd = normalize_utc_iso(Some(&upd_str));
                        if let Some(ref nu) = norm_upd {
                            if let Ok(dt) = DateTime::parse_from_rfc3339(nu) {
                                let dt_utc = dt.with_timezone(&Utc);
                                if max_seen_updated.is_none_or(|m| dt_utc > m) {
                                    max_seen_updated = Some(dt_utc);
                                }
                            }
                        }
                        let needs_hydrate = {
                            let guard = ctx.store.lock().unwrap();
                            match guard.get_issue_state(profile_id, &key).ok().flatten() {
                                None => true,
                                Some(prev) => {
                                    prev.missing
                                        || norm_upd.as_deref() != Some(prev.updated_at.as_str())
                                }
                            }
                        };
                        if needs_hydrate {
                            keys_to_hydrate.insert(key);
                        }
                    }
                    break;
                }
                Err(err) => {
                    if let Some(absent) = extract_absent_key(&err) {
                        if active_explicit.iter().any(|k| k == &absent) {
                            active_explicit.retain(|k| k != &absent);
                            missing_candidates.insert(absent);
                            continue;
                        }
                    }
                    record_poll_error(ctx, profile_id, prev_health_row.as_ref(), &err);
                    return Err(err);
                }
            }
        }
    }

    // Ensure explicit keys that have never been hydrated (or when sweep is due) are hydrated too!
    for key in &active_explicit {
        let unseen = {
            let guard = ctx.store.lock().unwrap();
            guard.get_issue_state(profile_id, key).ok().flatten().is_none()
        };
        if unseen || sweep_due {
            keys_to_hydrate.insert(key.clone());
        }
    }

    // 5. Tier B: Batch Hydration + Precision Diff
    let hydrate_vec: Vec<String> = keys_to_hydrate.into_iter().collect();
    if !hydrate_vec.is_empty() {
        let should_emit_baseline = !is_first_probe || emit_initial;
        let newly_missing = hydrate_and_emit(
            ctx,
            &client,
            profile_id,
            &hydrate_vec,
            &extra_fields_vec,
            should_emit_baseline,
        )
        .await?;
        for mk in newly_missing {
            missing_candidates.insert(mk);
        }
    }

    // 6. Verify missing keys before emitting `issue.missing`
    for mk in missing_candidates {
        verify_and_emit_missing(ctx, &client, profile_id, &mk).await;
    }

    // 7. Update profile health + watermark
    let new_watermark = max_seen_updated
        .unwrap_or(now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let last_sweep = if sweep_due {
        Some(now_iso.clone())
    } else {
        prev_health_row
            .as_ref()
            .and_then(|r| r.last_sweep_at.clone())
    };
    let health_row = ProfileHealthRow {
        profile: profile_id.to_string(),
        timezone,
        watermark_utc: Some(new_watermark),
        last_probe_at: Some(now_iso.clone()),
        last_sweep_at: last_sweep,
        health: "ok".to_string(),
        health_detail: None,
        consecutive_errors: 0,
        next_retry_at: None,
        updated_at: now_iso,
    };
    {
        let guard = ctx.store.lock().unwrap();
        let _ = guard.upsert_profile_health(&health_row);
    }
    emit_health_change(ctx, profile_id, prev_health_str.as_deref(), "ok", None);
    Ok(())
}

async fn probe_updated_pages(client: &JiraClient, jql: &str) -> AppResult<Vec<(String, String)>> {
    let mut results = Vec::new();
    let mut start_at = 0u64;
    let page_size = 100u64;
    let max_total = 1000u64;

    while (results.len() as u64) < max_total {
        let resp = client
            .search(jql, page_size, start_at, Some(vec!["updated".into()]), None)
            .await?;
        let issues = resp
            .get("issues")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total = resp.get("total").and_then(Value::as_u64).unwrap_or(0);
        for issue in &issues {
            if let (Some(key), Some(upd)) = (
                issue.get("key").and_then(Value::as_str),
                issue.pointer("/fields/updated").and_then(Value::as_str),
            ) {
                results.push((key.to_string(), upd.to_string()));
            }
        }
        start_at += issues.len() as u64;
        if issues.is_empty() || start_at >= total {
            break;
        }
    }
    Ok(results)
}

pub async fn hydrate_and_emit(
    ctx: &PollerContext,
    client: &JiraClient,
    profile_id: &str,
    keys: &[String],
    extra_fields: &[String],
    emit_baseline: bool,
) -> AppResult<Vec<String>> {
    let mut fields: Vec<String> = BASE_HYDRATE_FIELDS.iter().map(|s| (*s).to_string()).collect();
    for ef in extra_fields {
        if !fields.iter().any(|f| f == ef) {
            fields.push(ef.clone());
        }
    }
    let mut missing_keys = Vec::new();

    for chunk in keys.chunks(MAX_KEYS_PER_BATCH) {
        let mut remaining: Vec<String> = chunk.to_vec();
        let mut fetched_issues: Vec<Value> = Vec::new();

        for _ in 0..=MAX_STRIP_ROUNDS {
            if remaining.is_empty() {
                break;
            }
            let jql = format!("key in ({})", remaining.join(","));
            match client
                .search(
                    &jql,
                    MAX_KEYS_PER_BATCH as u64,
                    0,
                    Some(fields.clone()),
                    Some(vec!["changelog".into()]),
                )
                .await
            {
                Ok(resp) => {
                    fetched_issues = resp
                        .get("issues")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    break;
                }
                Err(err) => {
                    if let Some(absent) = extract_absent_key(&err) {
                        if remaining.iter().any(|k| k == &absent) {
                            remaining.retain(|k| k != &absent);
                            missing_keys.push(absent);
                            continue;
                        }
                    }
                    return Err(err);
                }
            }
        }

        let returned_keys: BTreeSet<String> = fetched_issues
            .iter()
            .filter_map(|i| i.get("key").and_then(Value::as_str).map(|s| s.to_string()))
            .collect();
        for req_key in &remaining {
            if !returned_keys.contains(req_key) {
                missing_keys.push(req_key.clone());
            }
        }

        for mut issue in fetched_issues {
            let Some(key) = issue.get("key").and_then(Value::as_str).map(|s| s.to_string()) else {
                continue;
            };
            // Paginate truncated comments
            let comments_complete = paginate_comments(client, &key, &mut issue).await;
            // Fetch full changelog if search truncated it
            let changelog_complete = hydrate_full_changelog(client, &key, &mut issue).await;

            let prev = {
                let guard = ctx.store.lock().unwrap();
                guard.get_issue_state(profile_id, &key).ok().flatten()
            };
            let diff = diff_issue(
                profile_id,
                prev.as_ref(),
                &issue,
                comments_complete,
                changelog_complete,
                emit_baseline,
            );

            let mut emitted: Vec<JiraEvent> = Vec::new();
            {
                let guard = ctx.store.lock().unwrap();
                let _ = guard.upsert_issue_state(&diff.new_state);
                for pe in &diff.events {
                    if let Ok(Some(evt)) = guard.insert_event(
                        &pe.dedupe_key,
                        &pe.profile,
                        &pe.issue_key,
                        &pe.event_type,
                        &pe.occurred_at,
                        pe.actor.as_ref(),
                        &pe.payload,
                    ) {
                        emitted.push(evt);
                    }
                }
            }
            for evt in emitted {
                let _ = ctx.event_tx.send(evt);
            }
        }
    }

    Ok(missing_keys)
}

async fn paginate_comments(client: &JiraClient, key: &str, issue: &mut Value) -> bool {
    let Some(total) = issue.pointer("/fields/comment/total").and_then(Value::as_u64) else {
        return false;
    };
    let mut comments = issue
        .pointer("/fields/comment/comments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total_usize = total as usize;
    let mut guard_pages = 0;
    while comments.len() < total_usize && guard_pages < 10 {
        guard_pages += 1;
        let Ok(page) = client
            .get_comments_paged(key, comments.len(), COMMENT_PAGE_SIZE)
            .await
        else {
            break;
        };
        let rows = page
            .get("comments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if rows.is_empty() {
            break;
        }
        comments.extend(rows);
    }
    let complete = comments.len() >= total_usize;
    if let Some(c_obj) = issue
        .pointer_mut("/fields/comment")
        .and_then(Value::as_object_mut)
    {
        c_obj.insert("comments".into(), Value::Array(comments));
    }
    complete
}

async fn hydrate_full_changelog(client: &JiraClient, key: &str, issue: &mut Value) -> bool {
    let total = issue.pointer("/changelog/total").and_then(Value::as_u64);
    let current_len = issue
        .pointer("/changelog/histories")
        .and_then(Value::as_array)
        .map(|a| a.len() as u64)
        .unwrap_or(0);
    if let Some(t) = total {
        if current_len >= t {
            return true;
        }
    }
    if let Ok(full) = client
        .get_issue(key, Some("summary"), Some("changelog"))
        .await
    {
        if let Some(full_log) = full.get("changelog") {
            let new_len = full_log
                .get("histories")
                .and_then(Value::as_array)
                .map(|a| a.len() as u64)
                .unwrap_or(0);
            let new_total = full_log.get("total").and_then(Value::as_u64);
            if new_len >= current_len {
                if let Some(obj) = issue.as_object_mut() {
                    obj.insert("changelog".into(), full_log.clone());
                }
                return new_total.is_some_and(|t| new_len >= t);
            }
        }
    }
    total.is_some_and(|t| current_len >= t)
}

async fn verify_and_emit_missing(
    ctx: &PollerContext,
    client: &JiraClient,
    profile_id: &str,
    key: &str,
) {
    let gone_reason = match client.get_issue(key, Some("summary"), None).await {
        Ok(issue) => {
            let returned = issue.get("key").and_then(Value::as_str);
            if returned != Some(key) {
                Some(json!({ "reason": "moved", "movedTo": returned }))
            } else {
                None
            }
        }
        Err(err) if err.status_code() == Some(404) => {
            Some(json!({ "reason": "not_found", "statusCode": 404 }))
        }
        Err(_) => None,
    };

    let Some(payload) = gone_reason else {
        return;
    };

    let now_iso = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let already_missing = {
        let guard = ctx.store.lock().unwrap();
        guard
            .get_issue_state(profile_id, key)
            .ok()
            .flatten()
            .is_some_and(|r| r.missing)
    };
    if already_missing {
        return;
    }

    let emitted = {
        let guard = ctx.store.lock().unwrap();
        let row = IssueStateRow {
            profile: profile_id.to_string(),
            issue_key: key.to_string(),
            updated_at: now_iso.clone(),
            history_head: 0,
            comment_ids: Vec::new(),
            raw_issue: json!({ "key": key, "missing": true }),
            comments_complete: true,
            changelog_complete: true,
            missing: true,
            hydrated_at: now_iso.clone(),
        };
        let _ = guard.upsert_issue_state(&row);
        guard
            .insert_event(
                &format!("missing:{profile_id}:{key}"),
                profile_id,
                key,
                "issue.missing",
                &now_iso,
                None,
                &payload,
            )
            .ok()
            .flatten()
    };
    if let Some(evt) = emitted {
        let _ = ctx.event_tx.send(evt);
    }
}

fn record_poll_error(
    ctx: &PollerContext,
    profile_id: &str,
    prev: Option<&ProfileHealthRow>,
    err: &AppError,
) {
    let now = Utc::now();
    let now_iso = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let errors = prev.map(|r| r.consecutive_errors + 1).unwrap_or(1);
    let health = match err.status_code() {
        Some(401) | Some(403) => "auth-error",
        Some(429) => "rate-limited",
        _ => "degraded",
    };
    let backoff_secs: i64 = match errors {
        1 => 5,
        2 => 15,
        3 => 45,
        _ => 120,
    };
    let next_retry = (now + Duration::seconds(backoff_secs))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let detail = err.to_string();
    let row = ProfileHealthRow {
        profile: profile_id.to_string(),
        timezone: prev.and_then(|r| r.timezone.clone()),
        watermark_utc: prev.and_then(|r| r.watermark_utc.clone()),
        last_probe_at: prev.and_then(|r| r.last_probe_at.clone()),
        last_sweep_at: prev.and_then(|r| r.last_sweep_at.clone()),
        health: health.to_string(),
        health_detail: Some(detail.clone()),
        consecutive_errors: errors,
        next_retry_at: Some(next_retry),
        updated_at: now_iso,
    };
    {
        let guard = ctx.store.lock().unwrap();
        let _ = guard.upsert_profile_health(&row);
    }
    let prev_h = prev.map(|r| r.health.as_str());
    emit_health_change(ctx, profile_id, prev_h, health, Some(&detail));
}

pub fn extract_affected_keys_from_mutation(args: &Value, result: &Value) -> Vec<String> {
    let mut keys = BTreeSet::new();
    for src in [args, result] {
        for field in ["issueKey", "key", "inwardIssueKey", "outwardIssueKey"] {
            if let Some(k) = src.get(field).and_then(Value::as_str) {
                if k.contains('-') {
                    keys.insert(k.to_string());
                }
            }
        }
        if let Some(arr) = src.get("issues").and_then(Value::as_array) {
            for item in arr {
                if let Some(k) = item.as_str() {
                    if k.contains('-') {
                        keys.insert(k.to_string());
                    }
                }
            }
        }
    }
    keys.into_iter().collect()
}
