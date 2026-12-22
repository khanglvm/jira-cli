use crate::client::{JiraClient, urlencoding};
use crate::errors::{AppError, AppResult};
use crate::utils::natural_key_cmp;
use futures::stream::{self, StreamExt};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use tokio::sync::Mutex;
use url::Url;

pub const RELEASE_ISSUE_FIELDS: &[&str] = &[
    "summary",
    "status",
    "priority",
    "assignee",
    "reporter",
    "issuetype",
    "project",
    "labels",
    "components",
    "fixVersions",
    "created",
    "updated",
    "resolution",
    "resolutiondate",
    "parent",
    "subtasks",
];

const DEFAULT_PAGE_SIZE: u64 = 100;
const DEFAULT_CHILD_CONCURRENCY: usize = 6;
const MAX_RELEASE_ISSUES: u64 = 5000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseBoardReference {
    pub input: String,
    pub version_id: String,
    pub project_key: Option<String>,
    pub url: Option<String>,
}

fn text_val(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(other) => Value::String(other.to_string()),
    }
}

fn str_opt(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    }
}

fn user_summary(user: Option<&Value>) -> Value {
    let Some(u) = user.and_then(Value::as_object) else {
        return Value::Null;
    };
    json!({
        "name": text_val(u.get("name")),
        "key": text_val(u.get("key")),
        "displayName": text_val(u.get("displayName")),
        "active": u.get("active").cloned().unwrap_or(Value::Null),
    })
}

fn normalize_issue(issue: &Value, relationship: &str, parent_key: Option<&str>) -> Value {
    let fields = issue.get("fields").and_then(Value::as_object);
    let get_f = |k: &str| fields.and_then(|f| f.get(k));

    let resolved_parent = get_f("parent")
        .and_then(|p| p.get("key"))
        .and_then(Value::as_str)
        .or(parent_key);

    let labels = get_f("labels")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let components: Vec<Value> = get_f("components")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| str_opt(c.get("name")).map(Value::String))
                .collect()
        })
        .unwrap_or_default();

    let fix_versions: Vec<Value> = get_f("fixVersions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| {
                    json!({
                        "id": text_val(v.get("id")),
                        "name": text_val(v.get("name")),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    json!({
        "key": text_val(issue.get("key")),
        "id": text_val(issue.get("id")),
        "relationship": relationship,
        "parentKey": resolved_parent.map(|s| Value::String(s.to_string())).unwrap_or(Value::Null),
        "summary": text_val(get_f("summary")),
        "issueType": text_val(get_f("issuetype").and_then(|v| v.get("name"))),
        "subtask": get_f("issuetype").and_then(|v| v.get("subtask")).cloned().unwrap_or(Value::Null),
        "status": text_val(get_f("status").and_then(|v| v.get("name"))),
        "statusCategory": text_val(get_f("status").and_then(|v| v.pointer("/statusCategory/name"))),
        "resolution": text_val(get_f("resolution").and_then(|v| v.get("name"))),
        "priority": text_val(get_f("priority").and_then(|v| v.get("name"))),
        "assignee": user_summary(get_f("assignee")),
        "reporter": user_summary(get_f("reporter")),
        "projectKey": text_val(get_f("project").and_then(|v| v.get("key"))),
        "labels": labels,
        "components": components,
        "fixVersions": fix_versions,
        "created": text_val(get_f("created")),
        "updated": text_val(get_f("updated")),
        "resolutionDate": text_val(get_f("resolutiondate")),
    })
}

pub fn parse_release_board_reference(
    reference: &str,
    expected_base_url: Option<&str>,
) -> AppResult<ReleaseBoardReference> {
    let value = reference.trim();
    if !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()) {
        return Ok(ReleaseBoardReference {
            input: value.to_string(),
            version_id: value.to_string(),
            project_key: None,
            url: None,
        });
    }

    let url = Url::parse(value).map_err(|_| {
        AppError::generic("releaseBoard must be a Jira version URL or numeric version id")
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(AppError::generic("releaseBoard URL must use http or https"));
    }
    if let Some(expected_raw) = expected_base_url.filter(|s| !s.is_empty()) {
        if let Ok(expected) = Url::parse(expected_raw) {
            if url.origin() != expected.origin() {
                return Err(AppError::generic(format!(
                    "releaseBoard host {} does not match Jira profile {}",
                    url.origin().ascii_serialization(),
                    expected.origin().ascii_serialization()
                )));
            }
        }
    }

    let re = Regex::new(r"(?i)/projects/([^/]+)/versions/(\d+)/?$").unwrap();
    let Some(caps) = re.captures(url.path()) else {
        return Err(AppError::generic(
            "releaseBoard URL must match /projects/<project-key>/versions/<version-id>",
        ));
    };
    let project_key = percent_decode(&caps[1]).to_ascii_uppercase();
    let version_id = caps[2].to_string();
    Ok(ReleaseBoardReference {
        input: value.to_string(),
        version_id,
        project_key: Some(project_key),
        url: Some(url.to_string()),
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub async fn read_release_board(
    client: &JiraClient,
    release_board: &str,
    page_size: Option<u64>,
    child_concurrency: Option<usize>,
) -> AppResult<Value> {
    let size = page_size.unwrap_or(DEFAULT_PAGE_SIZE).clamp(1, 1000);
    let concurrency = child_concurrency
        .unwrap_or(DEFAULT_CHILD_CONCURRENCY)
        .clamp(1, 20);
    let reference = parse_release_board_reference(release_board, Some(&client.profile.base_url))?;
    let version = client.get_version(&reference.version_id).await?;
    let project_id = str_opt(version.get("projectId")).ok_or_else(|| {
        AppError::generic(format!(
            "Jira version {} has no readable project",
            reference.version_id
        ))
    })?;

    let (project, unresolved_counts, related_counts) = tokio::try_join!(
        client.get_project(&project_id),
        client.get_version_unresolved_issue_count(&reference.version_id),
        client.get_version_related_issue_counts(&reference.version_id),
    )?;

    let project_key = str_opt(project.get("key"))
        .map(|s| s.to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::generic(format!(
                "Jira version {} has no readable project",
                reference.version_id
            ))
        })?;

    if let Some(ref ref_proj) = reference.project_key {
        if ref_proj != &project_key {
            return Err(AppError::generic(format!(
                "Release board project {ref_proj} does not match Jira version project {project_key}"
            )));
        }
    }

    // Paginate direct issues
    let escaped_project = project_key.replace('"', "\\\"");
    let jql = format!(
        "project = \"{escaped_project}\" AND fixVersion = {} ORDER BY key ASC",
        reference.version_id
    );
    let fields: Vec<String> = RELEASE_ISSUE_FIELDS.iter().map(|s| (*s).to_string()).collect();

    let mut direct_issues: Vec<Value> = Vec::new();
    let mut start_at: u64 = 0;
    let mut total: Option<u64> = None;
    let mut pages: u64 = 0;

    while total.is_none() || start_at < total.unwrap() {
        let page = client
            .search(&jql, size, start_at, Some(fields.clone()), None)
            .await?;
        let page_issues = page
            .get("issues")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let page_total = page
            .get("total")
            .and_then(Value::as_u64)
            .unwrap_or(page_issues.len() as u64);
        total = Some(page_total);
        pages += 1;
        if page_total > MAX_RELEASE_ISSUES {
            return Err(AppError::generic(format!(
                "Release board contains {page_total} direct issues; limit is {MAX_RELEASE_ISSUES}"
            )));
        }
        if page_issues.is_empty() && start_at < page_total {
            return Err(AppError::generic(format!(
                "Jira returned an empty release page at {start_at} of {page_total}"
            )));
        }
        start_at += page_issues.len() as u64;
        direct_issues.extend(page_issues);
    }

    let direct_total = total.unwrap_or(0);

    // Collect unique subtasks
    let mut unique_children_map: HashMap<String, (String, Value)> = HashMap::new();
    for issue in &direct_issues {
        let Some(parent_key) = issue.get("key").and_then(Value::as_str) else {
            continue;
        };
        if let Some(subtasks) = issue.pointer("/fields/subtasks").and_then(Value::as_array) {
            for child in subtasks {
                if let Some(ck) = child.get("key").and_then(Value::as_str) {
                    unique_children_map
                        .entry(ck.to_string())
                        .or_insert_with(|| (parent_key.to_string(), child.clone()));
                }
            }
        }
    }
    let mut unique_children: Vec<(String, String, Value)> = unique_children_map
        .into_iter()
        .map(|(ck, (pk, val))| (ck, pk, val))
        .collect();
    unique_children.sort_by(|a, b| natural_key_cmp(&a.0, &b.0));

    let child_errors: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let fields_csv = RELEASE_ISSUE_FIELDS.join(",");
    let hydrated_children: Vec<Value> = stream::iter(unique_children.iter().cloned())
        .map(|(child_key, parent_key, fallback_issue)| {
            let fields_csv = fields_csv.clone();
            let child_errors = Arc::clone(&child_errors);
            async move {
                match client.get_issue(&child_key, Some(&fields_csv), None).await {
                    Ok(hydrated) => normalize_issue(&hydrated, "child", Some(&parent_key)),
                    Err(err) => {
                        let mut errs = child_errors.lock().await;
                        errs.push(json!({
                            "parentKey": parent_key,
                            "issueKey": child_key,
                            "phase": "child_hydration",
                            "statusCode": err.status_code(),
                            "error": err.error_name(),
                            "message": err.to_string(),
                        }));
                        normalize_issue(&fallback_issue, "child", Some(&parent_key))
                    }
                }
            }
        })
        .buffer_unordered(concurrency)
        .collect()
        .await;

    let mut children_by_parent: HashMap<String, Vec<Value>> = HashMap::new();
    for child in &hydrated_children {
        if let Some(pk) = child.get("parentKey").and_then(Value::as_str) {
            children_by_parent
                .entry(pk.to_string())
                .or_default()
                .push(child.clone());
        }
    }
    for list in children_by_parent.values_mut() {
        list.sort_by(|a, b| {
            natural_key_cmp(
                a.get("key").and_then(Value::as_str).unwrap_or(""),
                b.get("key").and_then(Value::as_str).unwrap_or(""),
            )
        });
    }

    let mut issues: Vec<Value> = direct_issues
        .iter()
        .map(|issue| {
            let mut norm = normalize_issue(issue, "direct", None);
            let parent = issue
                .pointer("/fields/parent")
                .map(|p| normalize_issue(p, "parent", None))
                .unwrap_or(Value::Null);
            let key = issue.get("key").and_then(Value::as_str).unwrap_or("");
            let children = children_by_parent.get(key).cloned().unwrap_or_default();
            if let Some(obj) = norm.as_object_mut() {
                obj.insert("parent".to_string(), parent);
                obj.insert("children".to_string(), Value::Array(children));
            }
            norm
        })
        .collect();
    issues.sort_by(|a, b| {
        natural_key_cmp(
            a.get("key").and_then(Value::as_str).unwrap_or(""),
            b.get("key").and_then(Value::as_str).unwrap_or(""),
        )
    });

    let mut by_status_category: BTreeMap<String, u64> = BTreeMap::new();
    let mut issue_keys_set: BTreeSet<String> = BTreeSet::new();
    for issue in issues.iter().chain(hydrated_children.iter()) {
        let cat = issue
            .get("statusCategory")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string();
        *by_status_category.entry(cat).or_insert(0) += 1;
        if let Some(k) = issue.get("key").and_then(Value::as_str) {
            issue_keys_set.insert(k.to_string());
        }
        if let Some(pk) = issue.get("parentKey").and_then(Value::as_str) {
            issue_keys_set.insert(pk.to_string());
        }
    }
    let mut issue_keys: Vec<String> = issue_keys_set.into_iter().collect();
    issue_keys.sort_by(|a, b| natural_key_cmp(a, b));

    let expected_fixed = related_counts
        .get("issuesFixedCount")
        .and_then(Value::as_u64)
        .unwrap_or(direct_total);
    let mut errors = child_errors.lock().await.clone();
    let child_error_count = errors.len();
    if expected_fixed != direct_total {
        errors.push(json!({
            "phase": "membership_count",
            "expected": expected_fixed,
            "returned": direct_total,
            "message": "Jira related issue count differs from the paginated fixVersion search",
        }));
    }

    let base_url = client.profile.base_url.trim_end_matches('/');
    let version_id_str = str_opt(version.get("id")).unwrap_or_else(|| reference.version_id.clone());
    let canonical_url = if !base_url.is_empty() {
        Some(format!(
            "{base_url}/projects/{}/versions/{}",
            urlencoding(&project_key),
            urlencoding(&version_id_str)
        ))
    } else {
        reference.url.clone()
    };

    let release_summary = json!({
        "id": text_val(version.get("id")),
        "name": text_val(version.get("name")),
        "description": text_val(version.get("description")),
        "project": {
            "id": text_val(project.get("id")),
            "key": text_val(project.get("key")),
            "name": text_val(project.get("name")),
        },
        "startDate": text_val(version.get("startDate")),
        "releaseDate": text_val(version.get("releaseDate")),
        "released": version.get("released").and_then(Value::as_bool).unwrap_or(false),
        "archived": version.get("archived").and_then(Value::as_bool).unwrap_or(false),
        "overdue": version.get("overdue").cloned().unwrap_or(Value::Null),
        "url": canonical_url,
    });

    let mut cat_map = Map::new();
    for (k, v) in by_status_category {
        cat_map.insert(k, Value::Number(v.into()));
    }

    Ok(json!({
        "source": reference,
        "release": release_summary,
        "counts": {
            "direct": direct_total,
            "children": hydrated_children.len(),
            "total": issues.len() + hydrated_children.len(),
            "unresolvedDirect": unresolved_counts.get("issuesUnresolvedCount").and_then(Value::as_u64).unwrap_or(0),
            "affected": related_counts.get("issuesAffectedCount").and_then(Value::as_u64).unwrap_or(0),
            "byStatusCategory": Value::Object(cat_map),
        },
        "issues": issues,
        "issueKeys": issue_keys,
        "completeness": {
            "complete": errors.is_empty(),
            "directIssuePages": pages,
            "childrenRequested": unique_children.len(),
            "childrenHydrated": unique_children.len().saturating_sub(child_error_count),
            "errors": errors,
        },
    }))
}
