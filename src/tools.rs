use crate::cache_store::CacheStore;
use crate::client::JiraClient;
use crate::errors::{AppError, AppResult};
use crate::release_board::read_release_board;
use crate::transition::select_transition;
use crate::utils::{compact_value, is_mutating_tool, parse_csv_value};
use crate::wiki_text::insert_decoded_view;
use base64::Engine as _;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct InvokeOptions {
    pub perform_action: bool,
    pub cache: Option<CacheStore>,
}

fn def(
    name: &str,
    group: &str,
    mutates: bool,
    description: &str,
    properties: Value,
    required: &[&str],
) -> Value {
    json!({
        "name": name,
        "group": group,
        "mutates": mutates,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
        }
    })
}

pub fn tool_definitions() -> Vec<Value> {
    let issue_key = json!({ "type": "string" });
    let perform_action = json!({ "type": "boolean" });
    vec![
        def("jira_get_current_user", "users", false, "Get the authenticated Jira user.", json!({}), &[]),
        def("jira_get_user", "users", false, "Look up a Jira user by username.", json!({ "username": { "type": "string" } }), &["username"]),
        def("jira_search_users", "users", false, "Search Jira users by username/query.", json!({ "username": { "type": "string" }, "query": { "type": "string" }, "startAt": { "type": "number" }, "maxResults": { "type": "number" }, "includeActive": { "type": "boolean" }, "includeInactive": { "type": "boolean" } }), &[]),
        def("jira_search_assignable_users", "users", false, "Search users assignable to a project or issue.", json!({ "username": { "type": "string" }, "query": { "type": "string" }, "projectKey": { "type": "string" }, "issueKey": issue_key, "startAt": { "type": "number" }, "maxResults": { "type": "number" } }), &[]),
        def("jira_get_board_users", "users", false, "List users available for assignment in a board/project, cached for 30 days by default.", json!({ "boardId": { "type": "string" }, "projectKey": { "type": "string" }, "projectKeys": { "type": "string" }, "issueKey": issue_key, "query": { "type": "string" }, "maxResults": { "type": "number" }, "issueSampleSize": { "type": "number" }, "refreshCache": { "type": "boolean" } }), &[]),
        def("jira_get_server_info", "metadata", false, "Get Jira Server information.", json!({}), &[]),
        def("jira_get_fields", "metadata", false, "List Jira fields visible to the user.", json!({}), &[]),
        def("jira_get_priorities", "metadata", false, "List Jira priorities.", json!({}), &[]),
        def("jira_get_statuses", "metadata", false, "List Jira statuses.", json!({}), &[]),
        def("jira_get_issue_types", "metadata", false, "List Jira issue types.", json!({}), &[]),
        def("jira_get_create_meta", "metadata", false, "Get issue create metadata.", json!({ "projectKeys": { "type": "string" }, "projectIds": { "type": "string" }, "issueTypeIds": { "type": "string" }, "issueTypeNames": { "type": "string" }, "expand": { "type": "string" } }), &[]),
        def("jira_get_edit_meta", "metadata", false, "Get issue edit metadata.", json!({ "issueKey": issue_key }), &["issueKey"]),
        def("jira_list_projects", "projects", false, "List Jira projects visible to the profile.", json!({}), &[]),
        def("jira_get_project", "projects", false, "Get a Jira project by key or id.", json!({ "projectKey": { "type": "string" } }), &["projectKey"]),
        def("jira_get_release_board", "releases", false, "Get a complete Jira release board from a project version URL or numeric version id, including paginated direct issues and hydrated Jira subtasks.", json!({ "releaseBoard": { "type": "string" } }), &["releaseBoard"]),
        def("jira_search", "issues", false, "Search Jira issues with JQL.", json!({ "jql": { "type": "string" }, "maxResults": { "type": "number", "default": 50 }, "startAt": { "type": "number", "default": 0 }, "fields": { "type": "array", "items": { "type": "string" } } }), &["jql"]),
        def("jira_get_issue", "issues", false, "Get issue details by key or id.", json!({ "issueKey": issue_key, "fields": { "type": "string" }, "expand": { "type": "string" } }), &["issueKey"]),
        def("jira_create_issue", "issues", true, "Create a Jira issue. Requires performAction:true.", json!({ "projectKey": { "type": "string" }, "summary": { "type": "string" }, "issueType": { "type": "string", "default": "Task" }, "description": { "type": "string" }, "assignee": { "type": "string" }, "priority": { "type": "string" }, "labels": { "type": "array", "items": { "type": "string" } }, "fields": { "type": "object" }, "update": { "type": "object" }, "performAction": perform_action }), &["projectKey", "summary"]),
        def("jira_update_issue", "issues", true, "Update issue fields or raw edit payload. Requires performAction:true.", json!({ "issueKey": issue_key, "summary": { "type": "string" }, "description": { "type": "string" }, "assignee": { "type": ["string", "null"] }, "priority": { "type": "string" }, "labels": { "type": "array", "items": { "type": "string" } }, "fields": { "type": "object" }, "update": { "type": "object" }, "notifyUsers": { "type": "boolean" }, "performAction": perform_action }), &["issueKey"]),
        def("jira_assign_issue", "issues", true, "Assign an issue to a username/person, with optional board/project cached user resolution. Requires performAction:true.", json!({ "issueKey": issue_key, "username": { "type": ["string", "null"] }, "person": { "type": "string" }, "boardId": { "type": "string" }, "projectKey": { "type": "string" }, "projectKeys": { "type": "string" }, "refreshCache": { "type": "boolean" }, "performAction": perform_action }), &["issueKey"]),
        def("jira_update_labels", "issues", true, "Add, remove, or set issue labels. Requires performAction:true.", json!({ "issueKey": issue_key, "add": { "type": "array", "items": { "type": "string" } }, "remove": { "type": "array", "items": { "type": "string" } }, "set": { "type": "array", "items": { "type": "string" } }, "performAction": perform_action }), &["issueKey"]),
        def("jira_delete_issue", "issues", true, "Permanently delete an issue. Requires performAction:true.", json!({ "issueKey": issue_key, "deleteSubtasks": { "type": "boolean", "default": false }, "performAction": perform_action }), &["issueKey"]),
        def("jira_get_comments", "comments", false, "List comments on an issue.", json!({ "issueKey": issue_key }), &["issueKey"]),
        def("jira_add_comment", "comments", true, "Add a comment to an issue. Requires performAction:true.", json!({ "issueKey": issue_key, "body": { "type": "string" }, "performAction": perform_action }), &["issueKey", "body"]),
        def("jira_update_comment", "comments", true, "Update a comment body. Requires performAction:true.", json!({ "issueKey": issue_key, "commentId": { "type": "string" }, "body": { "type": "string" }, "performAction": perform_action }), &["issueKey", "commentId", "body"]),
        def("jira_delete_comment", "comments", true, "Delete a comment. Requires performAction:true.", json!({ "issueKey": issue_key, "commentId": { "type": "string" }, "performAction": perform_action }), &["issueKey", "commentId"]),
        def("jira_comment_with_attachments", "common", true, "Upload local files then add a comment in one call. inlineImages appends Jira wiki image markup after upload; thumbnail is the default. Requires performAction:true.", json!({
            "issueKey": issue_key,
            "body": { "type": "string" },
            "attachments": { "type": "array", "items": { "oneOf": [{ "type": "string" }, { "type": "object" }] } },
            "filePath": { "type": "string" },
            "filename": { "type": "string" },
            "inlineImages": {
                "type": "array",
                "items": {
                    "oneOf": [
                        { "type": "string" },
                        {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string" },
                                "filePath": { "type": "string" },
                                "filename": { "type": "string" },
                                "mode": { "type": "string", "enum": ["thumbnail", "full"] }
                            }
                        }
                    ]
                }
            },
            "inlineImageMode": { "type": "string", "enum": ["thumbnail", "full"], "default": "thumbnail" },
            "performAction": perform_action
        }), &["issueKey", "body"]),
        def("jira_get_transitions", "transitions", false, "List available workflow transitions for an issue.", json!({ "issueKey": issue_key }), &["issueKey"]),
        def("jira_transition_issue", "transitions", true, "Move an issue via workflow transition id. Requires performAction:true.", json!({ "issueKey": issue_key, "transitionId": { "type": "string" }, "comment": { "type": "string" }, "fields": { "type": "object" }, "update": { "type": "object" }, "performAction": perform_action }), &["issueKey", "transitionId"]),
        def("jira_transition_issue_by_name", "common", true, "Move an issue by an unambiguous transition id, transition name, or destination status. Requires performAction:true.", json!({ "issueKey": issue_key, "transition": { "type": "string" }, "comment": { "type": "string" }, "fields": { "type": "object" }, "update": { "type": "object" }, "performAction": perform_action }), &["issueKey", "transition"]),
        def("jira_list_attachments", "attachments", false, "List attachments on an issue.", json!({ "issueKey": issue_key }), &["issueKey"]),
        def("jira_add_attachment", "attachments", true, "Upload one or more local files to an issue. Requires performAction:true.", json!({ "issueKey": issue_key, "filePath": { "type": "string" }, "filename": { "type": "string" }, "attachments": { "type": "array", "items": { "oneOf": [{ "type": "string" }, { "type": "object" }] } }, "performAction": perform_action }), &["issueKey"]),
        def("jira_get_attachment", "attachments", false, "Download an attachment by id, or by issueKey and filename.", json!({ "attachmentId": { "type": "string" }, "issueKey": issue_key, "filename": { "type": "string" }, "inlineBase64": { "type": "boolean" } }), &[]),
        def("jira_get_voters", "votes", false, "List voters for an issue.", json!({ "issueKey": issue_key }), &["issueKey"]),
        def("jira_add_vote", "votes", true, "Vote for an issue as the current user. Requires performAction:true.", json!({ "issueKey": issue_key, "performAction": perform_action }), &["issueKey"]),
        def("jira_remove_vote", "votes", true, "Remove the current user's vote. Requires performAction:true.", json!({ "issueKey": issue_key, "performAction": perform_action }), &["issueKey"]),
        def("jira_get_watchers", "watchers", false, "List watchers for an issue.", json!({ "issueKey": issue_key }), &["issueKey"]),
        def("jira_add_watcher", "watchers", true, "Add a watcher by username or me. Requires performAction:true.", json!({ "issueKey": issue_key, "username": { "type": "string" }, "performAction": perform_action }), &["issueKey", "username"]),
        def("jira_remove_watcher", "watchers", true, "Remove a watcher by username or me. Requires performAction:true.", json!({ "issueKey": issue_key, "username": { "type": "string" }, "performAction": perform_action }), &["issueKey", "username"]),
        def("jira_get_worklogs", "worklogs", false, "List issue worklogs.", json!({ "issueKey": issue_key }), &["issueKey"]),
        def("jira_add_worklog", "worklogs", true, "Add a worklog. Requires performAction:true.", json!({ "issueKey": issue_key, "timeSpent": { "type": "string" }, "timeSpentSeconds": { "type": "number" }, "comment": { "type": "string" }, "started": { "type": "string" }, "visibility": { "type": "object" }, "adjustEstimate": { "type": "string" }, "newEstimate": { "type": "string" }, "reduceBy": { "type": "string" }, "performAction": perform_action }), &["issueKey"]),
        def("jira_update_worklog", "worklogs", true, "Update a worklog. Requires performAction:true.", json!({ "issueKey": issue_key, "worklogId": { "type": "string" }, "timeSpent": { "type": "string" }, "timeSpentSeconds": { "type": "number" }, "comment": { "type": "string" }, "started": { "type": "string" }, "visibility": { "type": "object" }, "adjustEstimate": { "type": "string" }, "newEstimate": { "type": "string" }, "performAction": perform_action }), &["issueKey", "worklogId"]),
        def("jira_delete_worklog", "worklogs", true, "Delete a worklog. Requires performAction:true.", json!({ "issueKey": issue_key, "worklogId": { "type": "string" }, "adjustEstimate": { "type": "string" }, "newEstimate": { "type": "string" }, "increaseBy": { "type": "string" }, "performAction": perform_action }), &["issueKey", "worklogId"]),
        def("jira_get_issue_link_types", "links", false, "List issue link types.", json!({}), &[]),
        def("jira_get_issue_link", "links", false, "Get an issue link by id.", json!({ "linkId": { "type": "string" } }), &["linkId"]),
        def("jira_link_issues", "links", true, "Create an issue link. Requires performAction:true.", json!({ "inwardIssueKey": issue_key, "outwardIssueKey": issue_key, "linkType": { "type": "string" }, "comment": { "type": "string" }, "performAction": perform_action }), &["inwardIssueKey", "outwardIssueKey", "linkType"]),
        def("jira_delete_issue_link", "links", true, "Delete an issue link by id. Requires performAction:true.", json!({ "linkId": { "type": "string" }, "performAction": perform_action }), &["linkId"]),
        def("jira_get_remote_links", "remote-links", false, "List remote links on an issue, optionally by globalId.", json!({ "issueKey": issue_key, "globalId": { "type": "string" } }), &["issueKey"]),
        def("jira_get_remote_link", "remote-links", false, "Get one remote link by id.", json!({ "issueKey": issue_key, "linkId": { "type": "string" } }), &["issueKey", "linkId"]),
        def("jira_upsert_remote_link", "remote-links", true, "Create/update a remote link by URL/globalId. Requires performAction:true.", json!({ "issueKey": issue_key, "url": { "type": "string" }, "title": { "type": "string" }, "globalId": { "type": "string" }, "relationship": { "type": "string" }, "summary": { "type": "string" }, "applicationType": { "type": "string" }, "applicationName": { "type": "string" }, "object": { "type": "object" }, "application": { "type": "object" }, "performAction": perform_action }), &["issueKey", "url", "title"]),
        def("jira_update_remote_link", "remote-links", true, "Update a remote link by internal id. Requires performAction:true.", json!({ "issueKey": issue_key, "linkId": { "type": "string" }, "url": { "type": "string" }, "title": { "type": "string" }, "globalId": { "type": "string" }, "relationship": { "type": "string" }, "summary": { "type": "string" }, "object": { "type": "object" }, "application": { "type": "object" }, "performAction": perform_action }), &["issueKey", "linkId", "url", "title"]),
        def("jira_delete_remote_link", "remote-links", true, "Delete a remote link by id or globalId. Requires performAction:true.", json!({ "issueKey": issue_key, "linkId": { "type": "string" }, "globalId": { "type": "string" }, "performAction": perform_action }), &["issueKey"]),
        def("jira_list_boards", "agile", false, "List Jira Agile boards.", json!({ "startAt": { "type": "number" }, "maxResults": { "type": "number" }, "type": { "type": "string" }, "name": { "type": "string" }, "projectKeyOrId": { "type": "string" } }), &[]),
        def("jira_get_board", "agile", false, "Get a Jira Agile board.", json!({ "boardId": { "type": "string" } }), &["boardId"]),
        def("jira_get_board_issues", "agile", false, "List issues for a board.", json!({ "boardId": { "type": "string" }, "startAt": { "type": "number" }, "maxResults": { "type": "number" }, "jql": { "type": "string" }, "validateQuery": { "type": "boolean" }, "fields": { "type": "string" }, "expand": { "type": "string" } }), &["boardId"]),
        def("jira_get_backlog_issues", "agile", false, "List backlog issues for a board.", json!({ "boardId": { "type": "string" }, "startAt": { "type": "number" }, "maxResults": { "type": "number" }, "jql": { "type": "string" }, "validateQuery": { "type": "boolean" }, "fields": { "type": "string" }, "expand": { "type": "string" } }), &["boardId"]),
        def("jira_get_sprints", "agile", false, "List sprints for a board.", json!({ "boardId": { "type": "string" }, "startAt": { "type": "number" }, "maxResults": { "type": "number" }, "state": { "type": "string" } }), &["boardId"]),
        def("jira_get_sprint_issues", "agile", false, "List issues for a sprint.", json!({ "sprintId": { "type": "string" }, "startAt": { "type": "number" }, "maxResults": { "type": "number" }, "jql": { "type": "string" }, "validateQuery": { "type": "boolean" }, "fields": { "type": "string" }, "expand": { "type": "string" } }), &["sprintId"]),
        def("jira_move_issues_to_sprint", "agile", true, "Move up to 50 issues to an open/active sprint. Requires performAction:true.", json!({ "sprintId": { "type": "string" }, "issues": { "type": "array", "items": { "type": "string" } }, "performAction": perform_action }), &["sprintId", "issues"]),
        def("jira_move_issues_to_backlog", "agile", true, "Move up to 50 issues to backlog. Requires performAction:true.", json!({ "issues": { "type": "array", "items": { "type": "string" } }, "performAction": perform_action }), &["issues"]),
        def("jira_get", "raw", false, "Generic low-level GET against Jira REST. Use for uncommon read endpoints.", json!({ "apiName": { "type": "string", "default": "api" }, "apiVersion": { "type": "string" }, "path": { "type": "string" }, "query": { "type": "object" } }), &["path"]),
        def("jira_request", "raw", true, "Generic low-level mutating request against Jira REST. Requires performAction:true.", json!({ "method": { "type": "string" }, "apiName": { "type": "string", "default": "api" }, "apiVersion": { "type": "string" }, "path": { "type": "string" }, "query": { "type": "object" }, "body": { "type": "object" }, "performAction": perform_action }), &["method", "path"]),
    ]
}

fn alias_lookup(normalized: &str) -> Option<&'static str> {
    match normalized {
        "me" | "users.me" => Some("jira_get_current_user"),
        "users.search" => Some("jira_search_users"),
        "users.assignable" => Some("jira_search_assignable_users"),
        "users.board" | "board.users" => Some("jira_get_board_users"),
        "server.info" => Some("jira_get_server_info"),
        "fields.list" => Some("jira_get_fields"),
        "priorities.list" => Some("jira_get_priorities"),
        "statuses.list" => Some("jira_get_statuses"),
        "issuetypes.list" => Some("jira_get_issue_types"),
        "createmeta" => Some("jira_get_create_meta"),
        "editmeta" => Some("jira_get_edit_meta"),
        "get_issue" | "issue.get" => Some("jira_get_issue"),
        "issue.assign" => Some("jira_assign_issue"),
        "issue.labels" => Some("jira_update_labels"),
        "search" | "issues.search" => Some("jira_search"),
        "projects.list" => Some("jira_list_projects"),
        "project.get" => Some("jira_get_project"),
        "release" | "release.get" | "release.board" | "version.get" => {
            Some("jira_get_release_board")
        }
        "comments.list" => Some("jira_get_comments"),
        "comments.add" => Some("jira_add_comment"),
        "comments.update" => Some("jira_update_comment"),
        "comments.delete" => Some("jira_delete_comment"),
        "comments.add_with_attachments"
        | "comments.add.with.attachments"
        | "comments.add-with-attachments"
        | "comment.attach"
        | "easy.comment" => Some("jira_comment_with_attachments"),
        "transitions.list" => Some("jira_get_transitions"),
        "transitions.apply" => Some("jira_transition_issue"),
        "transitions.apply_by_name"
        | "transitions.apply-by-name"
        | "transitions.apply.by.name"
        | "move" => Some("jira_transition_issue_by_name"),
        "attachments.list" => Some("jira_list_attachments"),
        "attachments.add" | "attachment.add" => Some("jira_add_attachment"),
        "attachments.get" => Some("jira_get_attachment"),
        "votes.list" => Some("jira_get_voters"),
        "votes.add" => Some("jira_add_vote"),
        "votes.remove" => Some("jira_remove_vote"),
        "watchers.list" => Some("jira_get_watchers"),
        "watchers.add" => Some("jira_add_watcher"),
        "watchers.remove" => Some("jira_remove_watcher"),
        "worklogs.list" => Some("jira_get_worklogs"),
        "worklogs.add" => Some("jira_add_worklog"),
        "worklogs.update" => Some("jira_update_worklog"),
        "worklogs.delete" => Some("jira_delete_worklog"),
        "links.types" => Some("jira_get_issue_link_types"),
        "links.get" => Some("jira_get_issue_link"),
        "links.add" => Some("jira_link_issues"),
        "links.delete" => Some("jira_delete_issue_link"),
        "remotelinks.list" => Some("jira_get_remote_links"),
        "remotelinks.get" => Some("jira_get_remote_link"),
        "remotelinks.add" => Some("jira_upsert_remote_link"),
        "remotelinks.update" => Some("jira_update_remote_link"),
        "remotelinks.delete" => Some("jira_delete_remote_link"),
        "boards.list" => Some("jira_list_boards"),
        "boards.get" => Some("jira_get_board"),
        "boards.issues" => Some("jira_get_board_issues"),
        "boards.backlog" => Some("jira_get_backlog_issues"),
        "sprints.list" => Some("jira_get_sprints"),
        "sprints.issues" => Some("jira_get_sprint_issues"),
        "sprints.move" => Some("jira_move_issues_to_sprint"),
        "backlog.move" => Some("jira_move_issues_to_backlog"),
        "get" => Some("jira_get"),
        "request" => Some("jira_request"),
        _ => None,
    }
}

fn normalize_tool_name(name: &str) -> String {
    let trimmed = name.trim();
    let mut snake = String::with_capacity(trimmed.len() + 4);
    let chars: Vec<char> = trimmed.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if i > 0
            && ch.is_ascii_uppercase()
            && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit())
        {
            snake.push('_');
        }
        if matches!(ch, '/' | ':' | ' ' | '-') {
            snake.push('.');
        } else {
            snake.push(ch.to_ascii_lowercase());
        }
    }
    let mut collapsed = String::with_capacity(snake.len());
    let mut prev_dot = false;
    for ch in snake.chars() {
        if ch == '.' {
            if !prev_dot {
                collapsed.push('.');
                prev_dot = true;
            }
        } else {
            collapsed.push(ch);
            prev_dot = false;
        }
    }
    collapsed.trim_matches('.').to_string()
}

pub fn resolve_tool_name(name: &str) -> AppResult<String> {
    let raw = name.trim();
    let defs = tool_definitions();
    let exists = |cand: &str| {
        defs.iter()
            .any(|t| t.get("name").and_then(Value::as_str) == Some(cand))
    };
    if exists(raw) {
        return Ok(raw.to_string());
    }
    let normalized = normalize_tool_name(raw);
    if let Some(mapped) = alias_lookup(&normalized) {
        return Ok(mapped.to_string());
    }
    let underscore = normalized.replace('.', "_");
    if exists(&underscore) {
        return Ok(underscore);
    }
    let prefixed = format!("jira_{underscore}");
    if exists(&prefixed) {
        return Ok(prefixed);
    }
    Err(AppError::generic(format!("Unknown Jira tool: {name}")))
}

fn require_str(args: &Map<String, Value>, key: &str) -> AppResult<String> {
    match args.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        Some(Value::Number(n)) => Ok(n.to_string()),
        _ => Err(AppError::generic(format!("{key} is required"))),
    }
}

fn opt_str(args: &Map<String, Value>, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn opt_u64(args: &Map<String, Value>, key: &str) -> Option<u64> {
    match args.get(key) {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    }
}

fn dry_run(tool: &str, args: &Value, flag_missing: bool) -> Value {
    let operation = tool.strip_prefix("jira_").unwrap_or(tool);
    let message = if flag_missing {
        "Mutation NOT executed: args include performAction:true but the --perform-action flag is missing. Re-run with --perform-action."
    } else {
        "Mutation not executed. Pass --perform-action and include performAction:true in --args."
    };
    json!({
        "ok": true,
        "dryRun": true,
        "tool": tool,
        "wouldPerform": operation,
        "message": message,
        "args": compact_value(args, 220),
    })
}

pub fn user_summary(user: Option<&Value>) -> Value {
    let Some(u) = user.and_then(Value::as_object) else {
        return Value::Null;
    };
    json!({
        "name": u.get("name").cloned().unwrap_or(Value::Null),
        "key": u.get("key").cloned().unwrap_or(Value::Null),
        "displayName": u.get("displayName").cloned().unwrap_or(Value::Null),
        "emailAddress": u.get("emailAddress").cloned().unwrap_or(Value::Null),
        "active": u.get("active").cloned().unwrap_or(Value::Null),
        "timeZone": u.get("timeZone").cloned().unwrap_or(Value::Null),
    })
}

fn clean_comment(comment: &Value) -> Value {
    let body = comment.get("body").and_then(Value::as_str);
    let mut map = Map::new();
    map.insert(
        "id".to_string(),
        comment.get("id").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "author".to_string(),
        comment
            .pointer("/author/displayName")
            .cloned()
            .unwrap_or(Value::Null),
    );
    map.insert(
        "authorName".to_string(),
        comment
            .pointer("/author/name")
            .cloned()
            .unwrap_or(Value::Null),
    );
    map.insert(
        "created".to_string(),
        comment.get("created").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "updated".to_string(),
        comment.get("updated").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "body".to_string(),
        comment.get("body").cloned().unwrap_or(Value::Null),
    );
    insert_decoded_view(&mut map, "decodedBody", body);
    Value::Object(map)
}

fn clean_issue_link(link: &Value) -> Value {
    let inward = link.get("inwardIssue").filter(|v| !v.is_null());
    let other = inward.or_else(|| link.get("outwardIssue").filter(|v| !v.is_null()));
    let direction = if inward.is_some() {
        "inward"
    } else {
        "outward"
    };
    let description = if inward.is_some() {
        link.pointer("/type/inward").cloned().unwrap_or(Value::Null)
    } else {
        link.pointer("/type/outward")
            .cloned()
            .unwrap_or(Value::Null)
    };
    let issue_obj = match other {
        Some(o) => json!({
            "key": o.get("key").cloned().unwrap_or(Value::Null),
            "summary": o.pointer("/fields/summary").cloned().unwrap_or(Value::Null),
            "status": o.pointer("/fields/status/name").cloned().unwrap_or(Value::Null),
        }),
        None => Value::Null,
    };
    json!({
        "id": link.get("id").cloned().unwrap_or(Value::Null),
        "type": link.pointer("/type/name").cloned().unwrap_or(Value::Null),
        "direction": direction,
        "description": description,
        "issue": issue_obj,
    })
}

fn issue_summary(issue: &Value) -> Map<String, Value> {
    let f = issue.get("fields").and_then(Value::as_object);
    let gf = |k: &str| f.and_then(|m| m.get(k));
    let mut out = Map::new();
    out.insert(
        "key".into(),
        issue.get("key").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "id".into(),
        issue.get("id").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "summary".into(),
        gf("summary").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "description".into(),
        gf("description").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "status".into(),
        gf("status")
            .and_then(|v| v.get("name"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "statusCategory".into(),
        gf("status")
            .and_then(|v| v.pointer("/statusCategory/name"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "priority".into(),
        gf("priority")
            .and_then(|v| v.get("name"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "assignee".into(),
        gf("assignee")
            .and_then(|v| v.get("displayName"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "assigneeName".into(),
        gf("assignee")
            .and_then(|v| v.get("name"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "reporter".into(),
        gf("reporter")
            .and_then(|v| v.get("displayName"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "issueType".into(),
        gf("issuetype")
            .and_then(|v| v.get("name"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "project".into(),
        gf("project")
            .and_then(|v| v.get("key"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "labels".into(),
        gf("labels").cloned().unwrap_or_else(|| json!([])),
    );
    let components: Vec<Value> = gf("components")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|c| c.get("name").cloned().unwrap_or(Value::Null))
                .collect()
        })
        .unwrap_or_default();
    out.insert("components".into(), Value::Array(components));
    let fix_versions: Vec<Value> = gf("fixVersions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| v.get("name").cloned().unwrap_or(Value::Null))
                .collect()
        })
        .unwrap_or_default();
    out.insert("fixVersions".into(), Value::Array(fix_versions));
    out.insert(
        "created".into(),
        gf("created").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "updated".into(),
        gf("updated").cloned().unwrap_or(Value::Null),
    );
    out
}

fn comment_block(f: Option<&Map<String, Value>>) -> Value {
    let c = f.and_then(|m| m.get("comment"));
    let comments: Vec<Value> = c
        .and_then(|v| v.get("comments"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(clean_comment).collect())
        .unwrap_or_default();
    let total = c
        .and_then(|v| v.get("total"))
        .and_then(Value::as_u64)
        .unwrap_or(comments.len() as u64);
    json!({
        "total": total,
        "comments": comments,
    })
}

fn issue_projection(issue: &Value, requested: &[String]) -> Value {
    let f = issue.get("fields").and_then(Value::as_object);
    let gf = |k: &str| f.and_then(|m| m.get(k));
    let mut out = Map::new();
    out.insert(
        "key".into(),
        issue.get("key").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "id".into(),
        issue.get("id").cloned().unwrap_or(Value::Null),
    );
    for name in requested {
        match name.to_ascii_lowercase().as_str() {
            "summary" => {
                out.insert("summary".into(), gf("summary").cloned().unwrap_or(Value::Null));
            }
            "description" => {
                out.insert(
                    "description".into(),
                    gf("description").cloned().unwrap_or(Value::Null),
                );
            }
            "status" => {
                out.insert(
                    "status".into(),
                    gf("status")
                        .and_then(|v| v.get("name"))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                out.insert(
                    "statusCategory".into(),
                    gf("status")
                        .and_then(|v| v.pointer("/statusCategory/name"))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            "priority" => {
                out.insert(
                    "priority".into(),
                    gf("priority")
                        .and_then(|v| v.get("name"))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            "assignee" => {
                out.insert(
                    "assignee".into(),
                    gf("assignee")
                        .and_then(|v| v.get("displayName"))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                out.insert(
                    "assigneeName".into(),
                    gf("assignee")
                        .and_then(|v| v.get("name"))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            "reporter" => {
                out.insert(
                    "reporter".into(),
                    gf("reporter")
                        .and_then(|v| v.get("displayName"))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            "issuetype" => {
                out.insert(
                    "issueType".into(),
                    gf("issuetype")
                        .and_then(|v| v.get("name"))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            "project" => {
                out.insert(
                    "project".into(),
                    gf("project")
                        .and_then(|v| v.get("key"))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            "labels" => {
                out.insert(
                    "labels".into(),
                    gf("labels").cloned().unwrap_or_else(|| json!([])),
                );
            }
            "components" => {
                let components: Vec<Value> = gf("components")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|c| c.get("name").cloned().unwrap_or(Value::Null))
                            .collect()
                    })
                    .unwrap_or_default();
                out.insert("components".into(), Value::Array(components));
            }
            "fixversions" => {
                let fv: Vec<Value> = gf("fixVersions")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|v| v.get("name").cloned().unwrap_or(Value::Null))
                            .collect()
                    })
                    .unwrap_or_default();
                out.insert("fixVersions".into(), Value::Array(fv));
            }
            "created" => {
                out.insert("created".into(), gf("created").cloned().unwrap_or(Value::Null));
            }
            "updated" => {
                out.insert("updated".into(), gf("updated").cloned().unwrap_or(Value::Null));
            }
            "comment" => {
                out.insert("comment".into(), comment_block(f));
            }
            "issuelinks" => {
                let links: Vec<Value> = gf("issuelinks")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().map(clean_issue_link).collect())
                    .unwrap_or_default();
                out.insert("issuelinks".into(), Value::Array(links));
            }
            "key" | "id" => {}
            _ => {
                out.insert(name.clone(), gf(name).cloned().unwrap_or(Value::Null));
            }
        }
    }
    Value::Object(out)
}

pub fn issue_view(issue: &Value, fields: &[String]) -> Value {
    if fields.is_empty() {
        return Value::Object(issue_summary(issue));
    }
    if fields.iter().any(|n| n.starts_with('*') || n.starts_with('-')) {
        let f = issue.get("fields").and_then(Value::as_object);
        let mut out = issue_summary(issue);
        if f.and_then(|m| m.get("comment")).is_some() {
            out.insert("comment".into(), comment_block(f));
        }
        if let Some(links) = f.and_then(|m| m.get("issuelinks")).and_then(Value::as_array) {
            out.insert(
                "issuelinks".into(),
                Value::Array(links.iter().map(clean_issue_link).collect()),
            );
        }
        return Value::Object(out);
    }
    issue_projection(issue, fields)
}

fn clean_attachment(a: &Value) -> Value {
    json!({
        "id": a.get("id").cloned().unwrap_or(Value::Null),
        "filename": a.get("filename").cloned().unwrap_or(Value::Null),
        "mimeType": a.get("mimeType").cloned().unwrap_or(Value::Null),
        "size": a.get("size").cloned().unwrap_or(Value::Null),
        "created": a.get("created").cloned().unwrap_or(Value::Null),
        "author": a.pointer("/author/displayName").cloned().unwrap_or(Value::Null),
        "content": a.get("content").cloned().unwrap_or(Value::Null),
        "thumbnail": a.get("thumbnail").cloned().unwrap_or(Value::Null),
    })
}

fn clean_worklog(w: &Value) -> Value {
    let comment = w.get("comment").and_then(Value::as_str);
    let mut map = Map::new();
    map.insert("id".into(), w.get("id").cloned().unwrap_or(Value::Null));
    map.insert(
        "issueId".into(),
        w.get("issueId").cloned().unwrap_or(Value::Null),
    );
    map.insert("author".into(), user_summary(w.get("author")));
    map.insert("updateAuthor".into(), user_summary(w.get("updateAuthor")));
    map.insert(
        "comment".into(),
        w.get("comment").cloned().unwrap_or(Value::Null),
    );
    insert_decoded_view(&mut map, "decodedComment", comment);
    map.insert(
        "started".into(),
        w.get("started").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "timeSpent".into(),
        w.get("timeSpent").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "timeSpentSeconds".into(),
        w.get("timeSpentSeconds").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "created".into(),
        w.get("created").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "updated".into(),
        w.get("updated").cloned().unwrap_or(Value::Null),
    );
    Value::Object(map)
}

struct AttachmentInput {
    path: PathBuf,
    filename: Option<String>,
}

fn attachment_inputs(args: &Map<String, Value>, required: bool) -> AppResult<Vec<AttachmentInput>> {
    let mut inputs = Vec::new();
    let push_val = |inputs: &mut Vec<AttachmentInput>, item: &Value| match item {
        Value::String(s) if !s.is_empty() => inputs.push(AttachmentInput {
            path: PathBuf::from(s),
            filename: None,
        }),
        Value::Object(obj) => {
            if let Some(p) = obj
                .get("path")
                .or_else(|| obj.get("filePath"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                inputs.push(AttachmentInput {
                    path: PathBuf::from(p),
                    filename: obj
                        .get("filename")
                        .and_then(Value::as_str)
                        .map(|s| s.to_string()),
                });
            }
        }
        _ => {}
    };

    if let Some(fp) = opt_str(args, "filePath") {
        inputs.push(AttachmentInput {
            path: PathBuf::from(fp),
            filename: opt_str(args, "filename"),
        });
    }
    if let Some(p) = opt_str(args, "path") {
        inputs.push(AttachmentInput {
            path: PathBuf::from(p),
            filename: opt_str(args, "filename"),
        });
    }
    if let Some(Value::Array(arr)) = args.get("filePaths") {
        for item in arr {
            push_val(&mut inputs, item);
        }
    }
    match args.get("attachments") {
        Some(Value::Array(arr)) => {
            for item in arr {
                push_val(&mut inputs, item);
            }
        }
        Some(single) => push_val(&mut inputs, single),
        None => {}
    }

    if required && inputs.is_empty() {
        return Err(AppError::generic("filePath or attachments is required"));
    }
    Ok(inputs)
}

struct InlineImageInput {
    path: PathBuf,
    filename: Option<String>,
    mode: String,
}

fn inline_image_inputs(args: &Map<String, Value>) -> AppResult<Vec<InlineImageInput>> {
    let default_mode = opt_str(args, "inlineImageMode").unwrap_or_else(|| "thumbnail".to_string());
    let items: Vec<&Value> = match args.get("inlineImages") {
        Some(Value::Array(arr)) => arr.iter().collect(),
        Some(Value::Null) | None => Vec::new(),
        Some(single) => vec![single],
    };
    let mut out = Vec::new();
    for item in items {
        let (path_opt, filename, mode) = match item {
            Value::String(s) if !s.is_empty() => (Some(s.clone()), None, default_mode.clone()),
            Value::Object(obj) => {
                let p = obj
                    .get("path")
                    .or_else(|| obj.get("filePath"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
                let f = obj
                    .get("filename")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string());
                let m = obj
                    .get("mode")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| default_mode.clone());
                (p, f, m)
            }
            _ => (None, None, default_mode.clone()),
        };
        let Some(p) = path_opt else { continue };
        if !matches!(mode.as_str(), "thumbnail" | "full") {
            return Err(AppError::generic(format!(
                "Unsupported inline image mode \"{mode}\". Use thumbnail or full."
            )));
        }
        out.push(InlineImageInput {
            path: PathBuf::from(p),
            filename,
            mode,
        });
    }
    Ok(out)
}

fn append_inline_images(body: &str, images: &[Value]) -> String {
    if images.is_empty() {
        return body.to_string();
    }
    let sep = if body.ends_with("\n\n") {
        ""
    } else if body.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let markups: Vec<&str> = images
        .iter()
        .filter_map(|img| img.get("markup").and_then(Value::as_str))
        .collect();
    format!("{body}{sep}{}", markups.join("\n"))
}

fn to_string_vec(val: Option<&Value>) -> Vec<String> {
    match val {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) if s.is_empty() => Vec::new(),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| match v {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect(),
        Some(other) => vec![other.to_string()],
    }
}

fn worklog_payload(args: &Map<String, Value>) -> AppResult<Map<String, Value>> {
    let mut payload = Map::new();
    for key in [
        "comment",
        "started",
        "timeSpent",
        "timeSpentSeconds",
        "visibility",
    ] {
        if let Some(v) = args.get(key) {
            if !v.is_null() {
                payload.insert(key.to_string(), v.clone());
            }
        }
    }
    if !payload.contains_key("timeSpent") && !payload.contains_key("timeSpentSeconds") {
        return Err(AppError::generic(
            "timeSpent or timeSpentSeconds is required",
        ));
    }
    Ok(payload)
}

fn worklog_query(args: &Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    let mut q = Map::new();
    for &k in keys {
        if let Some(v) = args.get(k) {
            if !v.is_null() {
                q.insert(k.to_string(), v.clone());
            }
        }
    }
    q
}

fn remote_link_payload(args: &Map<String, Value>) -> AppResult<Value> {
    let mut payload = Map::new();
    if let Some(v) = args.get("globalId").filter(|v| !v.is_null()) {
        payload.insert("globalId".into(), v.clone());
    }
    if let Some(v) = args.get("application").filter(|v| !v.is_null()) {
        payload.insert("application".into(), v.clone());
    } else if args.contains_key("applicationType") || args.contains_key("applicationName") {
        payload.insert(
            "application".into(),
            json!({
                "type": opt_str(args, "applicationType").unwrap_or_else(|| "external".to_string()),
                "name": opt_str(args, "applicationName").unwrap_or_else(|| "External Link".to_string()),
            }),
        );
    }
    if let Some(v) = args.get("relationship").filter(|v| !v.is_null()) {
        payload.insert("relationship".into(), v.clone());
    }
    if let Some(v) = args.get("object").filter(|v| !v.is_null()) {
        payload.insert("object".into(), v.clone());
    } else {
        let mut obj = Map::new();
        obj.insert("url".into(), Value::String(require_str(args, "url")?));
        obj.insert("title".into(), Value::String(require_str(args, "title")?));
        for k in ["summary", "icon", "status"] {
            if let Some(v) = args.get(k).filter(|v| !v.is_null()) {
                obj.insert(k.into(), v.clone());
            }
        }
        payload.insert("object".into(), Value::Object(obj));
    }
    Ok(Value::Object(payload))
}

async fn resolve_username(client: &JiraClient, val: Option<&Value>) -> AppResult<Option<String>> {
    match val {
        None => Ok(None),
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => match s.as_str() {
            "none" | "unassigned" => Ok(None),
            "auto" | "automatic" => Ok(Some("-1".to_string())),
            "me" | "currentUser()" => {
                let user = client.get_current_user().await?;
                Ok(user.get("name").and_then(Value::as_str).map(|s| s.to_string()))
            }
            other => Ok(Some(other.to_string())),
        },
        Some(other) => Ok(Some(other.to_string())),
    }
}

fn user_identity(user: &Value) -> String {
    for key in ["name", "key", "emailAddress", "displayName"] {
        if let Some(s) = user.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return s.to_ascii_lowercase();
        }
    }
    String::new()
}

fn merge_user(existing: &mut BTreeMap<String, Value>, user: Option<&Value>, source: &str) {
    let summary = user_summary(user);
    if summary.is_null() {
        return;
    }
    let key = user_identity(&summary);
    if key.is_empty() {
        return;
    }
    if let Some(current) = existing.get_mut(&key) {
        if let Some(arr) = current.get_mut("sources").and_then(Value::as_array_mut) {
            if !arr.iter().any(|v| v.as_str() == Some(source)) {
                arr.push(Value::String(source.to_string()));
            }
        }
    } else {
        let mut obj = summary.as_object().cloned().unwrap_or_default();
        obj.insert("sources".into(), json!([source]));
        existing.insert(key, Value::Object(obj));
    }
}

fn filter_users(users: &[Value], query: Option<&str>, max_results: Option<usize>) -> Vec<Value> {
    let q = query.unwrap_or("").trim().to_ascii_lowercase();
    let filtered: Vec<Value> = if q.is_empty() {
        users.to_vec()
    } else {
        users
            .iter()
            .filter(|u| {
                ["name", "key", "displayName", "emailAddress"]
                    .iter()
                    .any(|k| {
                        u.get(*k)
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                    })
            })
            .cloned()
            .collect()
    };
    let limit = max_results.unwrap_or_else(|| filtered.len().max(1000));
    filtered.into_iter().take(limit).collect()
}

fn exact_user_match<'a>(users: &'a [Value], query: &str) -> Option<&'a Value> {
    let q = query.trim().to_ascii_lowercase();
    users.iter().find(|u| {
        ["name", "key", "displayName", "emailAddress"]
            .iter()
            .any(|k| {
                u.get(*k)
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.to_ascii_lowercase() == q)
            })
    })
}

async fn get_board_users(
    client: &JiraClient,
    args: &Map<String, Value>,
    options: &InvokeOptions,
) -> AppResult<Value> {
    let board_id = opt_str(args, "boardId");
    let issue_key = opt_str(args, "issueKey");
    let project_keys_list = parse_csv_value(args.get("projectKeys").or_else(|| args.get("projectKey")));
    let cache_key = format!(
        "board-users-{}-{}-{}",
        board_id.as_deref().unwrap_or("none"),
        if project_keys_list.is_empty() {
            "no-projects".to_string()
        } else {
            project_keys_list.join("-")
        },
        issue_key.as_deref().unwrap_or("no-issue")
    );
    let has_scope = board_id.is_some() || !project_keys_list.is_empty() || issue_key.is_some();
    let refresh = args
        .get("refreshCache")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let full = if has_scope {
        if let Some(ref cache) = options.cache {
            if let Some(hit) = cache.get(&cache_key, refresh)? {
                Some(hit)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let full_val = match full {
        Some(v) => v,
        None => {
            let mut project_keys: BTreeSet<String> = project_keys_list.into_iter().collect();
            let mut observed: BTreeMap<String, Value> = BTreeMap::new();

            if let Some(ref bid) = board_id {
                let mut q = Map::new();
                q.insert(
                    "maxResults".into(),
                    json!(opt_u64(args, "issueSampleSize").unwrap_or(100)),
                );
                q.insert("fields".into(), json!("project,assignee,reporter"));
                let board_issues = client.get_board_issues(bid, &q).await?;
                let list = board_issues
                    .get("issues")
                    .or_else(|| board_issues.get("values"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for issue in &list {
                    if let Some(pk) = issue.pointer("/fields/project/key").and_then(Value::as_str) {
                        project_keys.insert(pk.to_string());
                    }
                    merge_user(&mut observed, issue.pointer("/fields/assignee"), "board-assignee");
                    merge_user(&mut observed, issue.pointer("/fields/reporter"), "board-reporter");
                }
            }

            let observed_count = observed.len();
            let mut users = observed;
            if let Some(ref ik) = issue_key {
                let mut q = Map::new();
                q.insert("issueKey".into(), json!(ik));
                q.insert("maxResults".into(), json!(1000));
                if let Some(arr) = client.search_assignable_users(&q).await?.as_array() {
                    for u in arr {
                        merge_user(&mut users, Some(u), "assignable-issue");
                    }
                }
            }
            for pk in &project_keys {
                let mut q = Map::new();
                q.insert("project".into(), json!(pk));
                q.insert("maxResults".into(), json!(1000));
                if let Some(arr) = client.search_assignable_users(&q).await?.as_array() {
                    let src = format!("assignable-project:{pk}");
                    for u in arr {
                        merge_user(&mut users, Some(u), &src);
                    }
                }
            }

            let mut sorted_users: Vec<Value> = users.into_values().collect();
            sorted_users.sort_by(|a, b| {
                let al = a
                    .get("displayName")
                    .or_else(|| a.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let bl = b
                    .get("displayName")
                    .or_else(|| b.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                al.cmp(&bl)
            });

            let val = json!({
                "boardId": board_id,
                "issueKey": issue_key,
                "projectKeys": project_keys.into_iter().collect::<Vec<_>>(),
                "observedUserCount": observed_count,
                "users": sorted_users,
            });
            if has_scope {
                if let Some(ref cache) = options.cache {
                    cache.set(&cache_key, val)?
                } else {
                    val
                }
            } else {
                val
            }
        }
    };

    let all_users = full_val
        .get("users")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let max_res = opt_u64(args, "maxResults").map(|n| n as usize);
    let filtered = filter_users(&all_users, opt_str(args, "query").as_deref(), max_res);
    let mut out = full_val.as_object().cloned().unwrap_or_default();
    out.insert("total".into(), json!(filtered.len()));
    out.insert("users".into(), Value::Array(filtered));
    if !out.contains_key("cache") {
        out.insert("cache".into(), json!({ "hit": false }));
    }
    Ok(Value::Object(out))
}

async fn resolve_assignable_username(
    client: &JiraClient,
    args: &Map<String, Value>,
    options: &InvokeOptions,
) -> AppResult<Option<String>> {
    let val = args
        .get("username")
        .or_else(|| args.get("person"))
        .or_else(|| args.get("assignee"));
    match val {
        None | Some(Value::Null) => return resolve_username(client, val).await,
        Some(Value::String(s))
            if matches!(
                s.as_str(),
                "me" | "currentUser()" | "auto" | "automatic" | "none" | "unassigned"
            ) =>
        {
            return resolve_username(client, val).await;
        }
        _ => {}
    }
    let query_str = val
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .unwrap_or_else(|| val.unwrap().to_string());
    let has_scope = opt_str(args, "boardId").is_some()
        || opt_str(args, "projectKey").is_some()
        || opt_str(args, "projectKeys").is_some()
        || opt_str(args, "issueKey").is_some();
    if !has_scope {
        return Ok(Some(query_str));
    }
    let mut lookup_args = args.clone();
    lookup_args.insert("query".into(), Value::String(query_str.clone()));
    lookup_args.insert("maxResults".into(), json!(20));
    let board_users = get_board_users(client, &lookup_args, options).await?;
    let users = board_users
        .get("users")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(exact) = exact_user_match(&users, &query_str) {
        return Ok(exact
            .get("name")
            .or_else(|| exact.get("key"))
            .and_then(Value::as_str)
            .map(|s| s.to_string()));
    }
    if users.len() == 1 {
        return Ok(users[0]
            .get("name")
            .or_else(|| users[0].get("key"))
            .and_then(Value::as_str)
            .map(|s| s.to_string()));
    }
    if users.len() > 1 {
        let list = users
            .iter()
            .map(|u| {
                let dn = u
                    .get("displayName")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let id = u
                    .get("name")
                    .or_else(|| u.get("key"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                format!("{dn} ({id})")
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(AppError::generic(format!(
            "Ambiguous Jira user \"{query_str}\". Matches: {list}"
        )));
    }
    Err(AppError::generic(format!(
        "No assignable Jira user matching \"{query_str}\" found in assignable user cache"
    )))
}

async fn resolve_attachment(client: &JiraClient, args: &Map<String, Value>) -> AppResult<Value> {
    if let (Some(ik), Some(fname)) = (opt_str(args, "issueKey"), opt_str(args, "filename")) {
        let attachments = client.list_attachments(&ik).await?;
        if let Some(found) = attachments
            .into_iter()
            .find(|a| a.get("filename").and_then(Value::as_str) == Some(fname.as_str()))
        {
            return Ok(found);
        }
        return Err(AppError::jira_api(
            format!("No attachment named \"{fname}\" found on issue {ik}"),
            404,
            None,
        ));
    }
    if let Some(aid) = opt_str(args, "attachmentId") {
        if let Some(ik) = opt_str(args, "issueKey") {
            let attachments = client.list_attachments(&ik).await?;
            if let Some(found) = attachments
                .into_iter()
                .find(|a| a.get("id").and_then(Value::as_str) == Some(aid.as_str()))
            {
                return Ok(found);
            }
        }
        return client.get_attachment_meta(&aid).await;
    }
    Err(AppError::jira_api(
        "Provide either attachmentId, or both issueKey and filename",
        400,
        None,
    ))
}

pub async fn invoke_tool(
    client: &JiraClient,
    tool_name: &str,
    raw_args: Value,
    options: &InvokeOptions,
) -> AppResult<Value> {
    let tool = resolve_tool_name(tool_name)?;
    let mut args = raw_args.as_object().cloned().unwrap_or_default();
    let args_requested_action = args.get("performAction").and_then(Value::as_bool) == Some(true);

    if is_mutating_tool(&tool) {
        if options.perform_action && args_requested_action {
            args.insert("performAction".into(), Value::Bool(true));
        } else {
            args.insert("performAction".into(), Value::Bool(false));
            return Ok(dry_run(
                &tool,
                &Value::Object(args),
                args_requested_action && !options.perform_action,
            ));
        }
    }

    match tool.as_str() {
        "jira_get_current_user" => {
            let user = client.get_current_user().await?;
            Ok(user_summary(Some(&user)))
        }
        "jira_get_user" => {
            let user = client.get_user(&require_str(&args, "username")?).await?;
            Ok(user_summary(Some(&user)))
        }
        "jira_search_users" => {
            let mut q = Map::new();
            if let Some(u) = opt_str(&args, "username").or_else(|| opt_str(&args, "query")) {
                q.insert("username".into(), Value::String(u));
            }
            for k in ["startAt", "maxResults", "includeActive", "includeInactive"] {
                if let Some(v) = args.get(k).filter(|v| !v.is_null()) {
                    q.insert(k.into(), v.clone());
                }
            }
            let res = client.search_users(&q).await?;
            let users: Vec<Value> = res
                .as_array()
                .map(|arr| arr.iter().map(|u| user_summary(Some(u))).collect())
                .unwrap_or_default();
            Ok(json!({ "total": users.len(), "users": users }))
        }
        "jira_search_assignable_users" => {
            let mut q = Map::new();
            if let Some(u) = opt_str(&args, "username").or_else(|| opt_str(&args, "query")) {
                q.insert("username".into(), Value::String(u));
            }
            if let Some(pk) = opt_str(&args, "projectKey") {
                q.insert("project".into(), Value::String(pk));
            }
            for k in ["issueKey", "startAt", "maxResults", "actionDescriptorId"] {
                if let Some(v) = args.get(k).filter(|v| !v.is_null()) {
                    q.insert(k.into(), v.clone());
                }
            }
            let res = client.search_assignable_users(&q).await?;
            let users: Vec<Value> = res
                .as_array()
                .map(|arr| arr.iter().map(|u| user_summary(Some(u))).collect())
                .unwrap_or_default();
            Ok(json!({ "total": users.len(), "users": users }))
        }
        "jira_get_board_users" => get_board_users(client, &args, options).await,
        "jira_get_server_info" => client.get_server_info().await,
        "jira_get_fields" => {
            let res = client.get_fields().await?;
            let fields: Vec<Value> = res
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|f| {
                            json!({
                                "id": f.get("id").cloned().unwrap_or(Value::Null),
                                "name": f.get("name").cloned().unwrap_or(Value::Null),
                                "custom": f.get("custom").cloned().unwrap_or(Value::Null),
                                "orderable": f.get("orderable").cloned().unwrap_or(Value::Null),
                                "navigable": f.get("navigable").cloned().unwrap_or(Value::Null),
                                "searchable": f.get("searchable").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({ "total": fields.len(), "fields": fields }))
        }
        "jira_get_priorities" => {
            let res = client.get_priorities().await?;
            let items: Vec<Value> = res
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|p| {
                            json!({
                                "id": p.get("id").cloned().unwrap_or(Value::Null),
                                "name": p.get("name").cloned().unwrap_or(Value::Null),
                                "description": p.get("description").cloned().unwrap_or(Value::Null),
                                "iconUrl": p.get("iconUrl").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({ "total": items.len(), "priorities": items }))
        }
        "jira_get_statuses" => {
            let res = client.get_statuses().await?;
            let items: Vec<Value> = res
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|s| {
                            json!({
                                "id": s.get("id").cloned().unwrap_or(Value::Null),
                                "name": s.get("name").cloned().unwrap_or(Value::Null),
                                "description": s.get("description").cloned().unwrap_or(Value::Null),
                                "category": s.pointer("/statusCategory/name").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({ "total": items.len(), "statuses": items }))
        }
        "jira_get_issue_types" => {
            let res = client.get_issue_types().await?;
            let items: Vec<Value> = res
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|i| {
                            json!({
                                "id": i.get("id").cloned().unwrap_or(Value::Null),
                                "name": i.get("name").cloned().unwrap_or(Value::Null),
                                "description": i.get("description").cloned().unwrap_or(Value::Null),
                                "subtask": i.get("subtask").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({ "total": items.len(), "issueTypes": items }))
        }
        "jira_get_create_meta" => {
            let mut q = Map::new();
            for (src, dst) in [
                ("projectKeys", "projectKeys"),
                ("projectIds", "projectIds"),
                ("issueTypeIds", "issuetypeIds"),
                ("issueTypeNames", "issuetypeNames"),
                ("expand", "expand"),
            ] {
                if let Some(v) = args.get(src).filter(|v| !v.is_null()) {
                    q.insert(dst.into(), v.clone());
                }
            }
            client.get_create_meta(&q).await
        }
        "jira_get_edit_meta" => client.get_edit_meta(&require_str(&args, "issueKey")?).await,
        "jira_list_projects" => {
            let res = client.get_projects().await?;
            let projects: Vec<Value> = res
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|p| {
                            json!({
                                "key": p.get("key").cloned().unwrap_or(Value::Null),
                                "name": p.get("name").cloned().unwrap_or(Value::Null),
                                "id": p.get("id").cloned().unwrap_or(Value::Null),
                                "projectType": p.get("projectTypeKey").cloned().unwrap_or(Value::Null),
                                "lead": p.pointer("/lead/displayName").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({ "total": projects.len(), "projects": projects }))
        }
        "jira_get_project" => {
            let item = client
                .get_project(&require_str(&args, "projectKey")?)
                .await?;
            Ok(json!({
                "key": item.get("key").cloned().unwrap_or(Value::Null),
                "name": item.get("name").cloned().unwrap_or(Value::Null),
                "id": item.get("id").cloned().unwrap_or(Value::Null),
                "description": item.get("description").cloned().unwrap_or(Value::Null),
                "projectType": item.get("projectTypeKey").cloned().unwrap_or(Value::Null),
                "lead": item.pointer("/lead/displayName").cloned().unwrap_or(Value::Null),
            }))
        }
        "jira_get_release_board" => {
            let rb = require_str(&args, "releaseBoard")?;
            read_release_board(client, &rb, opt_u64(&args, "pageSize"), None).await
        }
        "jira_search" => {
            let jql = require_str(&args, "jql")?;
            let max_results = opt_u64(&args, "maxResults").unwrap_or(50);
            let start_at = opt_u64(&args, "startAt").unwrap_or(0);
            let field_list = parse_csv_value(args.get("fields"));
            let res = client
                .search(
                    &jql,
                    max_results,
                    start_at,
                    if field_list.is_empty() {
                        None
                    } else {
                        Some(field_list.clone())
                    },
                    None,
                )
                .await?;
            let issues: Vec<Value> = res
                .get("issues")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|i| issue_view(i, &field_list)).collect())
                .unwrap_or_default();
            Ok(json!({
                "total": res.get("total").cloned().unwrap_or(json!(issues.len())),
                "startAt": res.get("startAt").cloned().unwrap_or(json!(start_at)),
                "maxResults": res.get("maxResults").cloned().unwrap_or(json!(max_results)),
                "issues": issues,
            }))
        }
        "jira_get_issue" => {
            let ik = require_str(&args, "issueKey")?;
            let field_list = parse_csv_value(args.get("fields"));
            let fields_csv = if field_list.is_empty() {
                None
            } else {
                Some(field_list.join(","))
            };
            let expand = opt_str(&args, "expand");
            let issue = client
                .get_issue(&ik, fields_csv.as_deref(), expand.as_deref())
                .await?;
            Ok(issue_view(&issue, &field_list))
        }
        "jira_create_issue" => {
            let mut fields = args
                .get("fields")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(pk) = opt_str(&args, "projectKey") {
                fields.insert("project".into(), json!({ "key": pk }));
            }
            if let Some(s) = opt_str(&args, "summary") {
                fields.insert("summary".into(), Value::String(s));
            }
            if let Some(it) = opt_str(&args, "issueType") {
                fields.insert("issuetype".into(), json!({ "name": it }));
            } else if !fields.contains_key("issuetype") {
                fields.insert("issuetype".into(), json!({ "name": "Task" }));
            }
            if !fields.contains_key("project")
                || !fields.contains_key("summary")
                || !fields.contains_key("issuetype")
            {
                return Err(AppError::generic(
                    "projectKey, summary, and issueType (or equivalent fields) are required",
                ));
            }
            if let Some(d) = args.get("description").filter(|v| !v.is_null()) {
                fields.insert("description".into(), d.clone());
            }
            if let Some(a) = opt_str(&args, "assignee") {
                fields.insert("assignee".into(), json!({ "name": a }));
            }
            if let Some(p) = opt_str(&args, "priority") {
                fields.insert("priority".into(), json!({ "name": p }));
            }
            if let Some(l) = args.get("labels").filter(|v| !v.is_null()) {
                fields.insert("labels".into(), l.clone());
            }
            let res = client.create_issue(Value::Object(fields)).await?;
            Ok(json!({
                "success": true,
                "key": res.get("key").cloned().unwrap_or(Value::Null),
                "id": res.get("id").cloned().unwrap_or(Value::Null),
                "self": res.get("self").cloned().unwrap_or(Value::Null),
            }))
        }
        "jira_update_issue" => {
            let ik = require_str(&args, "issueKey")?;
            let fields = if let Some(f) = args.get("fields").and_then(Value::as_object) {
                Some(Value::Object(f.clone()))
            } else {
                let mut f = Map::new();
                if let Some(s) = args.get("summary").filter(|v| !v.is_null()) {
                    f.insert("summary".into(), s.clone());
                }
                if let Some(d) = args.get("description").filter(|v| !v.is_null()) {
                    f.insert("description".into(), d.clone());
                }
                match args.get("assignee") {
                    Some(Value::Null) => {
                        f.insert("assignee".into(), Value::Null);
                    }
                    Some(Value::String(a)) if !a.is_empty() => {
                        f.insert("assignee".into(), json!({ "name": a }));
                    }
                    _ => {}
                }
                if let Some(p) = opt_str(&args, "priority") {
                    f.insert("priority".into(), json!({ "name": p }));
                }
                if let Some(l) = args.get("labels").filter(|v| !v.is_null()) {
                    f.insert("labels".into(), l.clone());
                }
                if f.is_empty() {
                    None
                } else {
                    Some(Value::Object(f))
                }
            };
            let mut payload = Map::new();
            if let Some(f) = fields {
                payload.insert("fields".into(), f);
            }
            if let Some(u) = args.get("update").filter(|v| !v.is_null()) {
                payload.insert("update".into(), u.clone());
            }
            let notify_users = args.get("notifyUsers").and_then(Value::as_bool);
            client.edit_issue(&ik, payload, notify_users).await?;
            Ok(json!({ "success": true, "message": format!("Issue {ik} updated successfully") }))
        }
        "jira_assign_issue" => {
            let ik = require_str(&args, "issueKey")?;
            let username = resolve_assignable_username(client, &args, options).await?;
            client.assign_issue(&ik, username.as_deref()).await?;
            Ok(json!({
                "success": true,
                "issueKey": ik,
                "assignee": username,
            }))
        }
        "jira_update_labels" => {
            let ik = require_str(&args, "issueKey")?;
            if let Some(set_val) = args.get("set").filter(|v| !v.is_null()) {
                let mut payload = Map::new();
                payload.insert("fields".into(), json!({ "labels": set_val }));
                client.edit_issue(&ik, payload, None).await?;
                return Ok(json!({ "success": true, "issueKey": ik, "labels": { "set": set_val } }));
            }
            let mut operations: Vec<Value> = Vec::new();
            for label in to_string_vec(args.get("add")) {
                operations.push(json!({ "add": label }));
            }
            for label in to_string_vec(args.get("remove")) {
                operations.push(json!({ "remove": label }));
            }
            if operations.is_empty() {
                return Err(AppError::generic("Provide add, remove, or set labels"));
            }
            let mut payload = Map::new();
            payload.insert("update".into(), json!({ "labels": operations }));
            client.edit_issue(&ik, payload, None).await?;
            Ok(json!({ "success": true, "issueKey": ik, "labels": { "operations": operations } }))
        }
        "jira_delete_issue" => {
            let ik = require_str(&args, "issueKey")?;
            let delete_subtasks = args
                .get("deleteSubtasks")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            client.delete_issue(&ik, delete_subtasks).await?;
            Ok(json!({ "success": true, "message": format!("Issue {ik} deleted successfully") }))
        }
        "jira_get_comments" => {
            let res = client.get_comments(&require_str(&args, "issueKey")?).await?;
            let comments: Vec<Value> = res
                .get("comments")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|c| {
                            let body = c.get("body").and_then(Value::as_str);
                            let mut m = Map::new();
                            m.insert("id".into(), c.get("id").cloned().unwrap_or(Value::Null));
                            m.insert("author".into(), user_summary(c.get("author")));
                            m.insert("body".into(), c.get("body").cloned().unwrap_or(Value::Null));
                            insert_decoded_view(&mut m, "decodedBody", body);
                            m.insert(
                                "created".into(),
                                c.get("created").cloned().unwrap_or(Value::Null),
                            );
                            m.insert(
                                "updated".into(),
                                c.get("updated").cloned().unwrap_or(Value::Null),
                            );
                            Value::Object(m)
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({
                "total": res.get("total").cloned().unwrap_or(json!(comments.len())),
                "comments": comments,
            }))
        }
        "jira_add_comment" => {
            let ik = require_str(&args, "issueKey")?;
            let body = require_str(&args, "body")?;
            let comment = client.add_comment(&ik, &body).await?;
            Ok(json!({
                "success": true,
                "commentId": comment.get("id").cloned().unwrap_or(Value::Null),
                "author": comment.pointer("/author/displayName").cloned().unwrap_or(Value::Null),
                "created": comment.get("created").cloned().unwrap_or(Value::Null),
            }))
        }
        "jira_update_comment" => {
            let ik = require_str(&args, "issueKey")?;
            let cid = require_str(&args, "commentId")?;
            let body = require_str(&args, "body")?;
            let comment = client.update_comment(&ik, &cid, &body).await?;
            Ok(json!({
                "success": true,
                "commentId": comment.get("id").cloned().unwrap_or(Value::Null),
                "updated": comment.get("updated").cloned().unwrap_or(Value::Null),
            }))
        }
        "jira_delete_comment" => {
            let ik = require_str(&args, "issueKey")?;
            let cid = require_str(&args, "commentId")?;
            client.delete_comment(&ik, &cid).await?;
            Ok(json!({ "success": true, "issueKey": ik, "commentId": cid }))
        }
        "jira_comment_with_attachments" => {
            let ik = require_str(&args, "issueKey")?;
            let body = require_str(&args, "body")?;
            let att_inputs = attachment_inputs(&args, false)?;
            let img_inputs = inline_image_inputs(&args)?;

            let mut attachments = Vec::new();
            for input in att_inputs {
                let uploaded = client
                    .upload_attachment(&ik, &input.path, input.filename.as_deref())
                    .await?;
                attachments.extend(uploaded.iter().map(clean_attachment));
            }
            let mut inline_images = Vec::new();
            for input in img_inputs {
                let uploaded = client
                    .upload_attachment(&ik, &input.path, input.filename.as_deref())
                    .await?;
                for raw_file in uploaded {
                    let mut cleaned = clean_attachment(&raw_file);
                    let fname = cleaned
                        .get("filename")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let markup = if input.mode == "full" {
                        format!("!{fname}!")
                    } else {
                        format!("!{fname}|thumbnail!")
                    };
                    if let Some(obj) = cleaned.as_object_mut() {
                        obj.insert("mode".into(), Value::String(input.mode.clone()));
                        obj.insert("markup".into(), Value::String(markup));
                    }
                    inline_images.push(cleaned);
                }
            }
            let comment_body = append_inline_images(&body, &inline_images);
            let comment = client.add_comment(&ik, &comment_body).await?;
            let mut all_files = attachments;
            for img in &inline_images {
                if let Some(mut obj) = img.as_object().cloned() {
                    obj.remove("mode");
                    obj.remove("markup");
                    all_files.push(Value::Object(obj));
                }
            }
            Ok(json!({
                "success": true,
                "issueKey": ik,
                "comment": {
                    "id": comment.get("id").cloned().unwrap_or(Value::Null),
                    "author": comment.pointer("/author/displayName").cloned().unwrap_or(Value::Null),
                    "created": comment.get("created").cloned().unwrap_or(Value::Null),
                },
                "attachments": { "total": all_files.len(), "files": all_files },
                "inlineImages": { "total": inline_images.len(), "files": inline_images },
            }))
        }
        "jira_get_transitions" => {
            let ik = require_str(&args, "issueKey")?;
            let res = client.get_transitions(&ik).await?;
            let transitions: Vec<Value> = res
                .get("transitions")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|t| {
                            json!({
                                "id": t.get("id").cloned().unwrap_or(Value::Null),
                                "name": t.get("name").cloned().unwrap_or(Value::Null),
                                "toStatus": t.pointer("/to/name").cloned().unwrap_or(Value::Null),
                                "toStatusCategory": t.pointer("/to/statusCategory/name").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({ "issueKey": ik, "transitions": transitions }))
        }
        "jira_transition_issue" => {
            let ik = require_str(&args, "issueKey")?;
            let tid = require_str(&args, "transitionId")?;
            client
                .transition_issue(
                    &ik,
                    &tid,
                    opt_str(&args, "comment").as_deref(),
                    args.get("fields").cloned(),
                    args.get("update").cloned(),
                )
                .await?;
            Ok(json!({ "success": true, "message": format!("Issue {ik} transitioned successfully") }))
        }
        "jira_transition_issue_by_name" => {
            let ik = require_str(&args, "issueKey")?;
            let requested = require_str(&args, "transition")?;
            let res = client.get_transitions(&ik).await?;
            let list = res
                .get("transitions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let chosen = select_transition(&list, &requested, &ik)?;
            let tid = chosen
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::generic("Selected transition missing id"))?;
            client
                .transition_issue(
                    &ik,
                    tid,
                    opt_str(&args, "comment").as_deref(),
                    args.get("fields").cloned(),
                    args.get("update").cloned(),
                )
                .await?;
            Ok(json!({
                "success": true,
                "issueKey": ik,
                "transitionId": tid,
                "transitionName": chosen.get("name").cloned().unwrap_or(Value::Null),
                "toStatus": chosen.pointer("/to/name").cloned().unwrap_or(Value::Null),
            }))
        }
        "jira_list_attachments" => {
            let ik = require_str(&args, "issueKey")?;
            let list = client.list_attachments(&ik).await?;
            let cleaned: Vec<Value> = list.iter().map(clean_attachment).collect();
            Ok(json!({ "issueKey": ik, "total": cleaned.len(), "attachments": cleaned }))
        }
        "jira_add_attachment" => {
            let ik = require_str(&args, "issueKey")?;
            let inputs = attachment_inputs(&args, true)?;
            let mut uploaded = Vec::new();
            for input in inputs {
                let res = client
                    .upload_attachment(&ik, &input.path, input.filename.as_deref())
                    .await?;
                uploaded.extend(res.iter().map(clean_attachment));
            }
            Ok(json!({ "success": true, "issueKey": ik, "total": uploaded.len(), "attachments": uploaded }))
        }
        "jira_get_attachment" => {
            let meta = resolve_attachment(client, &args).await?;
            let content_url = meta
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::generic("Attachment metadata missing content URL"))?;
            let (bytes, content_type) = client.download_attachment(content_url).await?;
            let mime_type = meta
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or(&content_type)
                .to_string();
            let dir = std::env::temp_dir().join("jira-cli");
            tokio::fs::create_dir_all(&dir).await?;
            let id_str = meta.get("id").and_then(Value::as_str).unwrap_or("0");
            let fname_raw = meta
                .get("filename")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("attachment-{id_str}"));
            let safe_name = Path::new(&fname_raw)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| format!("attachment-{id_str}"));
            let saved_path = dir.join(format!("{id_str}-{safe_name}"));
            tokio::fs::write(&saved_path, &bytes).await?;
            let mut out = Map::new();
            out.insert("id".into(), meta.get("id").cloned().unwrap_or(Value::Null));
            out.insert(
                "filename".into(),
                meta.get("filename").cloned().unwrap_or(Value::Null),
            );
            out.insert("mimeType".into(), Value::String(mime_type));
            out.insert(
                "size".into(),
                meta.get("size").cloned().unwrap_or(Value::Null),
            );
            out.insert("bytes".into(), json!(bytes.len()));
            out.insert(
                "created".into(),
                meta.get("created").cloned().unwrap_or(Value::Null),
            );
            out.insert(
                "author".into(),
                meta.pointer("/author/displayName")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            out.insert(
                "savedPath".into(),
                Value::String(saved_path.to_string_lossy().to_string()),
            );
            if args.get("inlineBase64").and_then(Value::as_bool) == Some(true) {
                out.insert(
                    "base64".into(),
                    Value::String(base64::engine::general_purpose::STANDARD.encode(&bytes)),
                );
            }
            Ok(Value::Object(out))
        }
        "jira_get_voters" => {
            let res = client.get_voters(&require_str(&args, "issueKey")?).await?;
            let voters: Vec<Value> = res
                .get("voters")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|u| user_summary(Some(u))).collect())
                .unwrap_or_default();
            Ok(json!({
                "votes": res.get("votes").cloned().unwrap_or(json!(0)),
                "hasVoted": res.get("hasVoted").cloned().unwrap_or(Value::Null),
                "voters": voters,
            }))
        }
        "jira_add_vote" => {
            let ik = require_str(&args, "issueKey")?;
            client.add_vote(&ik).await?;
            Ok(json!({ "success": true, "issueKey": ik, "voted": true }))
        }
        "jira_remove_vote" => {
            let ik = require_str(&args, "issueKey")?;
            client.remove_vote(&ik).await?;
            Ok(json!({ "success": true, "issueKey": ik, "voted": false }))
        }
        "jira_get_watchers" => {
            let res = client
                .get_watchers(&require_str(&args, "issueKey")?)
                .await?;
            let watchers: Vec<Value> = res
                .get("watchers")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|u| user_summary(Some(u))).collect())
                .unwrap_or_default();
            Ok(json!({
                "isWatching": res.get("isWatching").cloned().unwrap_or(Value::Null),
                "watchCount": res.get("watchCount").cloned().unwrap_or(json!(0)),
                "watchers": watchers,
            }))
        }
        "jira_add_watcher" => {
            let ik = require_str(&args, "issueKey")?;
            let u_raw = require_str(&args, "username")?;
            let username = resolve_username(client, Some(&Value::String(u_raw)))
                .await?
                .ok_or_else(|| AppError::generic("username is required"))?;
            client.add_watcher(&ik, &username).await?;
            Ok(json!({ "success": true, "issueKey": ik, "watcher": username }))
        }
        "jira_remove_watcher" => {
            let ik = require_str(&args, "issueKey")?;
            let u_raw = require_str(&args, "username")?;
            let username = resolve_username(client, Some(&Value::String(u_raw)))
                .await?
                .ok_or_else(|| AppError::generic("username is required"))?;
            client.remove_watcher(&ik, &username).await?;
            Ok(json!({ "success": true, "issueKey": ik, "removedWatcher": username }))
        }
        "jira_get_worklogs" => {
            let res = client
                .get_worklogs(&require_str(&args, "issueKey")?)
                .await?;
            let worklogs: Vec<Value> = res
                .get("worklogs")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(clean_worklog).collect())
                .unwrap_or_default();
            Ok(json!({
                "total": res.get("total").cloned().unwrap_or(json!(worklogs.len())),
                "startAt": res.get("startAt").cloned().unwrap_or(json!(0)),
                "maxResults": res.get("maxResults").cloned().unwrap_or(json!(worklogs.len())),
                "worklogs": worklogs,
            }))
        }
        "jira_add_worklog" => {
            let ik = require_str(&args, "issueKey")?;
            let payload = worklog_payload(&args)?;
            let query = worklog_query(&args, &["adjustEstimate", "newEstimate", "reduceBy"]);
            let res = client.add_worklog(&ik, payload, &query).await?;
            Ok(json!({ "success": true, "worklog": clean_worklog(&res) }))
        }
        "jira_update_worklog" => {
            let ik = require_str(&args, "issueKey")?;
            let wid = require_str(&args, "worklogId")?;
            let payload = worklog_payload(&args)?;
            let query = worklog_query(&args, &["adjustEstimate", "newEstimate"]);
            let res = client.update_worklog(&ik, &wid, payload, &query).await?;
            Ok(json!({ "success": true, "worklog": clean_worklog(&res) }))
        }
        "jira_delete_worklog" => {
            let ik = require_str(&args, "issueKey")?;
            let wid = require_str(&args, "worklogId")?;
            let query = worklog_query(&args, &["adjustEstimate", "newEstimate", "increaseBy"]);
            client.delete_worklog(&ik, &wid, &query).await?;
            Ok(json!({ "success": true, "issueKey": ik, "worklogId": wid }))
        }
        "jira_get_issue_link_types" => {
            let res = client.get_issue_link_types().await?;
            Ok(json!({
                "issueLinkTypes": res.get("issueLinkTypes").cloned().unwrap_or_else(|| json!([])),
            }))
        }
        "jira_get_issue_link" => client.get_issue_link(&require_str(&args, "linkId")?).await,
        "jira_link_issues" => {
            let inward = require_str(&args, "inwardIssueKey")?;
            let outward = require_str(&args, "outwardIssueKey")?;
            let link_type = require_str(&args, "linkType")?;
            let mut payload = Map::new();
            payload.insert("type".into(), json!({ "name": link_type }));
            payload.insert("inwardIssue".into(), json!({ "key": inward }));
            payload.insert("outwardIssue".into(), json!({ "key": outward }));
            if let Some(c) = opt_str(&args, "comment") {
                payload.insert("comment".into(), json!({ "body": c }));
            }
            client.link_issues(payload).await?;
            Ok(json!({
                "success": true,
                "inwardIssueKey": inward,
                "outwardIssueKey": outward,
                "linkType": link_type,
            }))
        }
        "jira_delete_issue_link" => {
            let lid = require_str(&args, "linkId")?;
            client.delete_issue_link(&lid).await?;
            Ok(json!({ "success": true, "linkId": lid }))
        }
        "jira_get_remote_links" => {
            let ik = require_str(&args, "issueKey")?;
            client
                .get_remote_links(&ik, opt_str(&args, "globalId").as_deref())
                .await
        }
        "jira_get_remote_link" => {
            let ik = require_str(&args, "issueKey")?;
            let lid = require_str(&args, "linkId")?;
            client.get_remote_link(&ik, &lid).await
        }
        "jira_upsert_remote_link" => {
            let ik = require_str(&args, "issueKey")?;
            let payload = remote_link_payload(&args)?;
            client.upsert_remote_link(&ik, payload).await
        }
        "jira_update_remote_link" => {
            let ik = require_str(&args, "issueKey")?;
            let lid = require_str(&args, "linkId")?;
            let payload = remote_link_payload(&args)?;
            client.update_remote_link(&ik, &lid, payload).await
        }
        "jira_delete_remote_link" => {
            let ik = require_str(&args, "issueKey")?;
            let lid = opt_str(&args, "linkId");
            let gid = opt_str(&args, "globalId");
            if let Some(ref l) = lid {
                client.delete_remote_link(&ik, l).await?;
            } else {
                let g = gid
                    .as_deref()
                    .ok_or_else(|| AppError::generic("linkId or globalId is required"))?;
                client.delete_remote_link_by_global_id(&ik, g).await?;
            }
            Ok(json!({ "success": true, "issueKey": ik, "linkId": lid, "globalId": gid }))
        }
        "jira_list_boards" => {
            let q = worklog_query(
                &args,
                &["startAt", "maxResults", "type", "name", "projectKeyOrId"],
            );
            client.get_boards(&q).await
        }
        "jira_get_board" => client.get_board(&require_str(&args, "boardId")?).await,
        "jira_get_board_issues" => {
            let bid = require_str(&args, "boardId")?;
            let q = worklog_query(
                &args,
                &[
                    "startAt",
                    "maxResults",
                    "jql",
                    "validateQuery",
                    "fields",
                    "expand",
                ],
            );
            client.get_board_issues(&bid, &q).await
        }
        "jira_get_backlog_issues" => {
            let bid = require_str(&args, "boardId")?;
            let q = worklog_query(
                &args,
                &[
                    "startAt",
                    "maxResults",
                    "jql",
                    "validateQuery",
                    "fields",
                    "expand",
                ],
            );
            client.get_backlog_issues(&bid, &q).await
        }
        "jira_get_sprints" => {
            let bid = require_str(&args, "boardId")?;
            let q = worklog_query(&args, &["startAt", "maxResults", "state"]);
            client.get_sprints(&bid, &q).await
        }
        "jira_get_sprint_issues" => {
            let sid = require_str(&args, "sprintId")?;
            let q = worklog_query(
                &args,
                &[
                    "startAt",
                    "maxResults",
                    "jql",
                    "validateQuery",
                    "fields",
                    "expand",
                ],
            );
            client.get_sprint_issues(&sid, &q).await
        }
        "jira_move_issues_to_sprint" => {
            let sid = require_str(&args, "sprintId")?;
            let issues = to_string_vec(args.get("issues"));
            if issues.is_empty() {
                return Err(AppError::generic("issues is required"));
            }
            client.move_issues_to_sprint(&sid, issues.clone()).await?;
            Ok(json!({ "success": true, "sprintId": sid, "issues": issues }))
        }
        "jira_move_issues_to_backlog" => {
            let issues = to_string_vec(args.get("issues"));
            if issues.is_empty() {
                return Err(AppError::generic("issues is required"));
            }
            client.move_issues_to_backlog(issues.clone()).await?;
            Ok(json!({ "success": true, "issues": issues }))
        }
        "jira_get" => {
            let path = require_str(&args, "path")?;
            let api_name = opt_str(&args, "apiName");
            let api_version = opt_str(&args, "apiVersion");
            let query = args.get("query").and_then(Value::as_object);
            client
                .raw_get(api_name.as_deref(), api_version.as_deref(), &path, query)
                .await
        }
        "jira_request" => {
            let method = require_str(&args, "method")?.to_ascii_uppercase();
            if method == "GET" {
                return Err(AppError::generic(
                    "Use jira_get for GET requests so read operations do not require mutation approval",
                ));
            }
            let path = require_str(&args, "path")?;
            let api_name = opt_str(&args, "apiName");
            let api_version = opt_str(&args, "apiVersion");
            let query = args.get("query").and_then(Value::as_object);
            let body = args.get("body").cloned();
            client
                .raw_request(
                    &method,
                    api_name.as_deref(),
                    api_version.as_deref(),
                    &path,
                    query,
                    body,
                )
                .await
        }
        other => Err(AppError::generic(format!("Unhandled Jira tool: {other}"))),
    }
}
