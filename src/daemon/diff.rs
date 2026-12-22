use crate::daemon::store::{EventFilter, IssueStateRow, JiraEvent, Subscription, normalize_utc_iso};
use crate::wiki_text::insert_decoded_view;
use chrono::Utc;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone)]
pub struct PendingEvent {
    pub dedupe_key: String,
    pub profile: String,
    pub issue_key: String,
    pub event_type: String,
    pub occurred_at: String,
    pub actor: Option<Value>,
    pub payload: Value,
}

pub struct DiffOutput {
    pub new_state: IssueStateRow,
    pub events: Vec<PendingEvent>,
}

fn actor_of(raw: Option<&Value>) -> Option<Value> {
    let u = raw.and_then(Value::as_object)?;
    let name = u.get("name").and_then(Value::as_str);
    let display = u.get("displayName").and_then(Value::as_str);
    if name.is_none() && display.is_none() {
        return None;
    }
    Some(json!({
        "name": name,
        "displayName": display,
    }))
}

fn history_id_of(h: &Value) -> i64 {
    match h.get("id") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

fn comment_map(issue: &Value) -> BTreeMap<String, &Value> {
    let mut map = BTreeMap::new();
    if let Some(arr) = issue.pointer("/fields/comment/comments").and_then(Value::as_array) {
        for c in arr {
            if let Some(id) = c
                .get("id")
                .and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| v.as_i64().map(|n| n.to_string())))
            {
                map.insert(id, c);
            }
        }
    }
    map
}

fn comment_payload(c: &Value) -> Value {
    let body = c.get("body").and_then(Value::as_str);
    let mut map = Map::new();
    map.insert(
        "commentId".into(),
        c.get("id").cloned().unwrap_or(Value::Null),
    );
    map.insert("body".into(), c.get("body").cloned().unwrap_or(Value::Null));
    insert_decoded_view(&mut map, "decodedBody", body);
    map.insert(
        "created".into(),
        c.get("created").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "updated".into(),
        c.get("updated").cloned().unwrap_or(Value::Null),
    );
    Value::Object(map)
}

pub fn diff_issue(
    profile: &str,
    prev: Option<&IssueStateRow>,
    raw_issue: &Value,
    comments_complete: bool,
    changelog_complete: bool,
    emit_baseline: bool,
) -> DiffOutput {
    let now_iso = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let issue_key = raw_issue
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let updated_at = normalize_utc_iso(raw_issue.pointer("/fields/updated").and_then(Value::as_str))
        .unwrap_or_else(|| now_iso.clone());

    let new_comments = comment_map(raw_issue);
    let new_comment_ids: Vec<String> = new_comments.keys().cloned().collect();

    let mut histories: Vec<&Value> = raw_issue
        .pointer("/changelog/histories")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().collect())
        .unwrap_or_default();
    histories.sort_by_key(|h| history_id_of(h));
    let new_history_head = histories.iter().map(|h| history_id_of(h)).max().unwrap_or(0);

    let mut events = Vec::new();

    match prev {
        None => {
            if emit_baseline {
                events.push(PendingEvent {
                    dedupe_key: format!("discovered:{profile}:{issue_key}"),
                    profile: profile.to_string(),
                    issue_key: issue_key.clone(),
                    event_type: "issue.discovered".to_string(),
                    occurred_at: normalize_utc_iso(
                        raw_issue.pointer("/fields/created").and_then(Value::as_str),
                    )
                    .unwrap_or_else(|| updated_at.clone()),
                    actor: actor_of(raw_issue.pointer("/fields/reporter")),
                    payload: json!({
                        "summary": raw_issue.pointer("/fields/summary").cloned().unwrap_or(Value::Null),
                        "status": raw_issue.pointer("/fields/status/name").cloned().unwrap_or(Value::Null),
                        "assignee": raw_issue.pointer("/fields/assignee/name").cloned().unwrap_or(Value::Null),
                        "issueType": raw_issue.pointer("/fields/issuetype/name").cloned().unwrap_or(Value::Null),
                    }),
                });
            }
        }
        Some(prev_row) => {
            let prev_head = prev_row.history_head;
            let mut changed_fields_from_history: BTreeSet<String> = BTreeSet::new();

            // 1. Changelog diffs (strictly newer history entries)
            for h in &histories {
                let hid = history_id_of(h);
                if hid <= prev_head {
                    continue;
                }
                let occurred_at = normalize_utc_iso(h.get("created").and_then(Value::as_str))
                    .unwrap_or_else(|| updated_at.clone());
                let actor = actor_of(h.get("author"));
                let items = h
                    .get("items")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();

                for (idx, item) in items.iter().enumerate() {
                    let field = item.get("field").and_then(Value::as_str).unwrap_or("");
                    if field.is_empty() || field == "Rank" {
                        continue;
                    }
                    changed_fields_from_history.insert(field.to_ascii_lowercase());

                    if field == "Comment" && item.get("to").is_none_or(Value::is_null) {
                        events.push(PendingEvent {
                            dedupe_key: format!("history:{profile}:{issue_key}:{hid}:{idx}"),
                            profile: profile.to_string(),
                            issue_key: issue_key.clone(),
                            event_type: "comment.deleted".to_string(),
                            occurred_at: occurred_at.clone(),
                            actor: actor.clone(),
                            payload: json!({
                                "historyId": hid,
                                "previousText": item.get("from").cloned().unwrap_or(Value::Null),
                            }),
                        });
                        continue;
                    }

                    let from_str = item
                        .get("fromString")
                        .filter(|v| !v.is_null())
                        .or_else(|| item.get("from"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let to_str = item
                        .get("toString")
                        .filter(|v| !v.is_null())
                        .or_else(|| item.get("to"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let from_id = item.get("from").cloned().unwrap_or(Value::Null);
                    let to_id = item.get("to").cloned().unwrap_or(Value::Null);

                    let event_type = match field.to_ascii_lowercase().as_str() {
                        "status" => "issue.status_changed",
                        "assignee" => "issue.assignee_changed",
                        _ => "issue.field_changed",
                    };

                    events.push(PendingEvent {
                        dedupe_key: format!("history:{profile}:{issue_key}:{hid}:{idx}"),
                        profile: profile.to_string(),
                        issue_key: issue_key.clone(),
                        event_type: event_type.to_string(),
                        occurred_at: occurred_at.clone(),
                        actor: actor.clone(),
                        payload: json!({
                            "historyId": hid,
                            "field": field,
                            "from": from_str,
                            "to": to_str,
                            "fromId": from_id,
                            "toId": to_id,
                            "summary": raw_issue.pointer("/fields/summary").cloned().unwrap_or(Value::Null),
                        }),
                    });
                }
            }

            // 2. Comment diffs (added, updated, and silent deletions!)
            let prev_comments = comment_map(&prev_row.raw_issue);
            for (cid, new_c) in &new_comments {
                match prev_comments.get(cid) {
                    None => {
                        let occurred_at =
                            normalize_utc_iso(new_c.get("created").and_then(Value::as_str))
                                .unwrap_or_else(|| updated_at.clone());
                        events.push(PendingEvent {
                            dedupe_key: format!("comment:add:{profile}:{issue_key}:{cid}"),
                            profile: profile.to_string(),
                            issue_key: issue_key.clone(),
                            event_type: "comment.added".to_string(),
                            occurred_at,
                            actor: actor_of(new_c.get("author")),
                            payload: comment_payload(new_c),
                        });
                    }
                    Some(old_c) => {
                        let old_body = old_c.get("body").and_then(Value::as_str).unwrap_or("");
                        let new_body = new_c.get("body").and_then(Value::as_str).unwrap_or("");
                        let old_upd = old_c.get("updated").and_then(Value::as_str).unwrap_or("");
                        let new_upd = new_c.get("updated").and_then(Value::as_str).unwrap_or("");
                        if old_body != new_body || old_upd != new_upd {
                            let occurred_at = normalize_utc_iso(Some(new_upd))
                                .unwrap_or_else(|| updated_at.clone());
                            events.push(PendingEvent {
                                dedupe_key: format!(
                                    "comment:upd:{profile}:{issue_key}:{cid}:{new_upd}"
                                ),
                                profile: profile.to_string(),
                                issue_key: issue_key.clone(),
                                event_type: "comment.updated".to_string(),
                                occurred_at,
                                actor: actor_of(
                                    new_c
                                        .get("updateAuthor")
                                        .or_else(|| new_c.get("author")),
                                ),
                                payload: comment_payload(new_c),
                            });
                        }
                    }
                }
            }

            if comments_complete && prev_row.comments_complete {
                let new_id_set: BTreeSet<&str> =
                    new_comment_ids.iter().map(|s| s.as_str()).collect();
                for old_cid in &prev_row.comment_ids {
                    if !new_id_set.contains(old_cid.as_str()) {
                        let old_body = prev_comments
                            .get(old_cid)
                            .and_then(|c| c.get("body"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        events.push(PendingEvent {
                            dedupe_key: format!("comment:del:{profile}:{issue_key}:{old_cid}"),
                            profile: profile.to_string(),
                            issue_key: issue_key.clone(),
                            event_type: "comment.deleted".to_string(),
                            occurred_at: updated_at.clone(),
                            actor: None,
                            payload: json!({
                                "commentId": old_cid,
                                "previousText": old_body,
                                "detectedVia": "comment_set_diff",
                            }),
                        });
                    }
                }
            }

            // 3. Fallback field diff if status or assignee changed without changelog entry
            if !changed_fields_from_history.contains("status") {
                let old_s = prev_row
                    .raw_issue
                    .pointer("/fields/status/name")
                    .and_then(Value::as_str);
                let new_s = raw_issue
                    .pointer("/fields/status/name")
                    .and_then(Value::as_str);
                if old_s != new_s {
                    events.push(PendingEvent {
                        dedupe_key: format!(
                            "field:status:{profile}:{issue_key}:{}:{updated_at}",
                            new_s.unwrap_or("")
                        ),
                        profile: profile.to_string(),
                        issue_key: issue_key.clone(),
                        event_type: "issue.status_changed".to_string(),
                        occurred_at: updated_at.clone(),
                        actor: None,
                        payload: json!({
                            "field": "status",
                            "from": old_s,
                            "to": new_s,
                            "detectedVia": "snapshot_diff",
                        }),
                    });
                }
            }

            if !changed_fields_from_history.contains("assignee") {
                let old_a = prev_row
                    .raw_issue
                    .pointer("/fields/assignee/name")
                    .and_then(Value::as_str);
                let new_a = raw_issue
                    .pointer("/fields/assignee/name")
                    .and_then(Value::as_str);
                if old_a != new_a {
                    events.push(PendingEvent {
                        dedupe_key: format!(
                            "field:assignee:{profile}:{issue_key}:{}:{updated_at}",
                            new_a.unwrap_or("")
                        ),
                        profile: profile.to_string(),
                        issue_key: issue_key.clone(),
                        event_type: "issue.assignee_changed".to_string(),
                        occurred_at: updated_at.clone(),
                        actor: None,
                        payload: json!({
                            "field": "assignee",
                            "from": prev_row.raw_issue.pointer("/fields/assignee/displayName").cloned().unwrap_or(Value::Null),
                            "to": raw_issue.pointer("/fields/assignee/displayName").cloned().unwrap_or(Value::Null),
                            "fromId": old_a,
                            "toId": new_a,
                            "detectedVia": "snapshot_diff",
                        }),
                    });
                }
            }
        }
    }

    let final_head = prev
        .map(|p| p.history_head.max(new_history_head))
        .unwrap_or(new_history_head);

    DiffOutput {
        new_state: IssueStateRow {
            profile: profile.to_string(),
            issue_key,
            updated_at,
            history_head: final_head,
            comment_ids: new_comment_ids,
            raw_issue: raw_issue.clone(),
            comments_complete,
            changelog_complete,
            missing: false,
            hydrated_at: now_iso,
        },
        events,
    }
}

pub fn event_matches_filter(event: &JiraEvent, filter: &EventFilter) -> bool {
    if !filter.event_types.is_empty()
        && !filter
            .event_types
            .iter()
            .any(|t| t == "*" || t.eq_ignore_ascii_case(&event.event_type))
    {
        return false;
    }

    if !filter.projects.is_empty() {
        let proj = event.issue_key.split('-').next().unwrap_or("");
        if !filter
            .projects
            .iter()
            .any(|p| p.eq_ignore_ascii_case(proj))
        {
            return false;
        }
    }

    if !filter.keys.is_empty()
        && !filter
            .keys
            .iter()
            .any(|k| k.eq_ignore_ascii_case(&event.issue_key))
    {
        return false;
    }

    if !filter.fields.is_empty() {
        let field = event
            .payload
            .get("field")
            .and_then(Value::as_str)
            .unwrap_or("");
        if field.is_empty()
            || !filter
                .fields
                .iter()
                .any(|f| f.eq_ignore_ascii_case(field))
        {
            return false;
        }
    }

    let actor_name = event
        .actor
        .as_ref()
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");

    if let Some(ref want_actor) = filter.actor {
        if !actor_name.eq_ignore_ascii_case(want_actor) {
            return false;
        }
    }

    if let Some(ref skip_actor) = filter.not_actor {
        if !actor_name.is_empty() && actor_name.eq_ignore_ascii_case(skip_actor) {
            return false;
        }
    }

    if let Some(ref prefix) = filter.not_body_prefix {
        let body = event
            .payload
            .get("decodedBody")
            .or_else(|| event.payload.get("body"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if body.trim_start().starts_with(prefix.as_str()) {
            return false;
        }
    }

    if let Some(ref to_st) = filter.to_status {
        let actual = event
            .payload
            .get("to")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !actual.eq_ignore_ascii_case(to_st) {
            return false;
        }
    }

    if let Some(ref from_st) = filter.from_status {
        let actual = event
            .payload
            .get("from")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !actual.eq_ignore_ascii_case(from_st) {
            return false;
        }
    }

    if let Some(ref mention) = filter.mention {
        let body = event
            .payload
            .get("decodedBody")
            .or_else(|| event.payload.get("body"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !body.contains(mention.as_str()) {
            return false;
        }
    }

    true
}

pub fn event_matches_subscription(event: &JiraEvent, sub: &Subscription) -> bool {
    if !sub.enabled || sub.profile != event.profile {
        return false;
    }
    if event.event_type == "daemon.health_changed" {
        return sub
            .filter
            .event_types
            .iter()
            .any(|t| t == "*" || t.eq_ignore_ascii_case("daemon.health_changed"));
    }
    let scope_match = if sub.projects.is_empty() && sub.keys.is_empty() && sub.jql.is_some() {
        true
    } else if sub.projects.is_empty() && sub.keys.is_empty() {
        true
    } else {
        let proj = event.issue_key.split('-').next().unwrap_or("");
        sub.projects.iter().any(|p| p.eq_ignore_ascii_case(proj))
            || sub.keys.iter().any(|k| k.eq_ignore_ascii_case(&event.issue_key))
    };
    if !scope_match {
        return false;
    }
    event_matches_filter(event, &sub.filter)
}
