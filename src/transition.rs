use crate::errors::{AppError, AppResult};
use serde_json::Value;

fn normalize(value: Option<&str>) -> String {
    value.unwrap_or("").trim().to_ascii_lowercase()
}

fn describe_transition(t: &Value) -> String {
    let id = t.get("id").and_then(Value::as_str).unwrap_or("");
    let name = t.get("name").and_then(Value::as_str).unwrap_or("");
    let dest = t
        .pointer("/to/name")
        .and_then(Value::as_str)
        .map(|s| format!(" -> {s}"))
        .unwrap_or_default();
    format!("{id}:{name}{dest}")
}

pub fn select_transition<'a>(
    transitions: &'a [Value],
    requested: &str,
    issue_key: &str,
) -> AppResult<&'a Value> {
    let wanted = normalize(Some(requested));

    let selectors: [fn(&Value) -> Option<&str>; 3] = [
        |t| t.get("id").and_then(Value::as_str),
        |t| t.get("name").and_then(Value::as_str),
        |t| t.pointer("/to/name").and_then(Value::as_str),
    ];

    for selector in selectors {
        let matches: Vec<&Value> = transitions
            .iter()
            .filter(|t| normalize(selector(t)) == wanted)
            .collect();
        if matches.len() == 1 {
            return Ok(matches[0]);
        }
        if matches.len() > 1 {
            let desc = matches
                .iter()
                .map(|t| describe_transition(t))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(AppError::generic(format!(
                "Transition \"{requested}\" is ambiguous for {issue_key}. Matches: {desc}. Use a transition id."
            )));
        }
    }

    let available = transitions
        .iter()
        .map(describe_transition)
        .collect::<Vec<_>>()
        .join(", ");
    Err(AppError::generic(format!(
        "No transition matching \"{requested}\" for {issue_key}. Available: {available}"
    )))
}
