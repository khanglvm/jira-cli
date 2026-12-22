use crate::errors::{AppError, AppResult};
use serde_json::{Map, Value};
use std::io::Read;
use std::path::Path;

pub fn parse_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

pub fn parse_csv_value(value: Option<&Value>) -> Vec<String> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => parse_csv(s),
        Some(Value::Array(arr)) => arr
            .iter()
            .flat_map(|item| parse_csv_value(Some(item)))
            .collect(),
        Some(other) => parse_csv(&other.to_string()),
    }
}

pub fn read_json_arg(
    value: Option<&str>,
    file: Option<&Path>,
    stdin: bool,
    fallback: Value,
) -> AppResult<Value> {
    let raw = if let Some(path) = file {
        Some(std::fs::read_to_string(path).map_err(|e| {
            AppError::generic(format!("Failed to read {}: {e}", path.display()))
        })?)
    } else if stdin {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        Some(buf)
    } else {
        value.map(|s| s.to_string())
    };
    match raw {
        None => Ok(fallback),
        Some(s) if s.trim().is_empty() => Ok(fallback),
        Some(s) => serde_json::from_str(&s)
            .map_err(|e| AppError::generic(format!("Invalid JSON argument: {e}"))),
    }
}

pub fn read_text_arg(
    value: Option<&str>,
    file: Option<&Path>,
    stdin: bool,
) -> AppResult<Option<String>> {
    if let Some(path) = file {
        return Ok(Some(std::fs::read_to_string(path).map_err(|e| {
            AppError::generic(format!("Failed to read {}: {e}", path.display()))
        })?));
    }
    if stdin {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        return Ok(Some(buf));
    }
    Ok(value.map(|s| s.to_string()))
}

pub fn sanitize_file_token(value: &str) -> String {
    let raw = if value.is_empty() { "result" } else { value };
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let truncated: String = trimmed.chars().take(80).collect();
    if truncated.is_empty() {
        "result".to_string()
    } else {
        truncated
    }
}

pub fn compact_value(value: &Value, max_string: usize) -> Value {
    match value {
        Value::String(s) => {
            if s.chars().count() > max_string {
                let prefix: String = s.chars().take(max_string).collect();
                Value::String(format!("{prefix}..."))
            } else {
                Value::String(s.clone())
            }
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .take(5)
                .map(|item| compact_value(item, max_string))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map.iter().take(16) {
                out.insert(k.clone(), compact_value(v, max_string));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub fn is_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "jira_create_issue"
            | "jira_update_issue"
            | "jira_assign_issue"
            | "jira_update_labels"
            | "jira_delete_issue"
            | "jira_add_comment"
            | "jira_update_comment"
            | "jira_delete_comment"
            | "jira_add_attachment"
            | "jira_comment_with_attachments"
            | "jira_transition_issue"
            | "jira_transition_issue_by_name"
            | "jira_add_vote"
            | "jira_remove_vote"
            | "jira_add_watcher"
            | "jira_remove_watcher"
            | "jira_add_worklog"
            | "jira_update_worklog"
            | "jira_delete_worklog"
            | "jira_link_issues"
            | "jira_delete_issue_link"
            | "jira_upsert_remote_link"
            | "jira_update_remote_link"
            | "jira_delete_remote_link"
            | "jira_move_issues_to_sprint"
            | "jira_move_issues_to_backlog"
            | "jira_request"
    )
}

pub fn redact_secret(secret: &str) -> String {
    if secret.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitJql {
    pub where_clause: String,
    pub order_by: String,
}

/// Split a trailing ORDER BY clause off a JQL string. Quoted strings are skipped
/// so a literal like "ORDER BY" inside a value is not treated as a clause.
pub fn split_jql_order_by(jql: &str) -> SplitJql {
    let bytes = jql.as_bytes();
    let mut quote: Option<u8> = None;
    let mut found: Option<usize> = None;
    let mut i = 0;

    while i < bytes.len() {
        let ch = bytes[i];
        if let Some(q) = quote {
            if ch == b'\\' {
                i += 2;
                continue;
            } else if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == b'"' || ch == b'\'' {
            quote = Some(ch);
            i += 1;
            continue;
        }
        if (i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b')')
            && starts_with_order_by(&jql[i..])
        {
            found = Some(i);
            break;
        }
        i += 1;
    }

    match found {
        None => SplitJql {
            where_clause: jql.trim().to_string(),
            order_by: String::new(),
        },
        Some(idx) => {
            let where_clause = jql[..idx].trim().to_string();
            let rest = &jql[idx..];
            // Strip "ORDER" + whitespace + "BY" + optional whitespace
            let after_order = rest[5..].trim_start();
            let after_by = after_order[2..].trim();
            SplitJql {
                where_clause,
                order_by: after_by.to_string(),
            }
        }
    }
}

fn starts_with_order_by(s: &str) -> bool {
    if s.len() < 8 {
        return false;
    }
    if !s.as_bytes()[..5].eq_ignore_ascii_case(b"order") {
        return false;
    }
    let after_order = &s[5..];
    let trimmed = after_order.trim_start();
    if trimmed.len() == after_order.len() || trimmed.len() < 2 {
        return false;
    }
    if !trimmed.as_bytes()[..2].eq_ignore_ascii_case(b"by") {
        return false;
    }
    match trimmed.as_bytes().get(2) {
        None => true,
        Some(b) => !b.is_ascii_alphanumeric() && *b != b'_',
    }
}

pub fn home_dir() -> std::path::PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return std::path::PathBuf::from(home);
        }
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        if !profile.is_empty() {
            return std::path::PathBuf::from(profile);
        }
    }
    std::path::PathBuf::from(".")
}

pub fn natural_key_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ac), Some(bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut an = String::new();
                while let Some(&c) = ai.peek() {
                    if c.is_ascii_digit() {
                        an.push(c);
                        ai.next();
                    } else {
                        break;
                    }
                }
                let mut bn = String::new();
                while let Some(&c) = bi.peek() {
                    if c.is_ascii_digit() {
                        bn.push(c);
                        bi.next();
                    } else {
                        break;
                    }
                }
                let ord = an
                    .parse::<u128>()
                    .unwrap_or(0)
                    .cmp(&bn.parse::<u128>().unwrap_or(0))
                    .then_with(|| an.len().cmp(&bn.len()));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), Some(_)) => {
                let ac = ai.next().unwrap().to_ascii_lowercase();
                let bc = bi.next().unwrap().to_ascii_lowercase();
                let ord = ac.cmp(&bc);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}
