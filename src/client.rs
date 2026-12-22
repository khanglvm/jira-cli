use crate::config::Profile;
use crate::errors::{AppError, AppResult};
use crate::wiki_text::{encode_comment_operations, encode_comment_text};
use base64::Engine as _;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::time::Duration;
use url::Url;

#[derive(Clone)]
pub struct JiraClient {
    pub profile: Profile,
    http: Client,
    auth_header: String,
}

impl JiraClient {
    pub fn new(profile: Profile) -> AppResult<Self> {
        let timeout = Duration::from_millis(if profile.timeout_ms == 0 {
            30_000
        } else {
            profile.timeout_ms
        });
        let http = Client::builder()
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(16)
            .tcp_keepalive(Duration::from_secs(30))
            .user_agent(concat!("jira-cli/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| AppError::generic(format!("Failed to build HTTP client: {e}")))?;
        Self::with_http_client(profile, http)
    }

    pub fn with_http_client(profile: Profile, http: Client) -> AppResult<Self> {
        let password = profile.auth.password.as_deref().unwrap_or("");
        let raw_creds = format!("{}:{}", profile.auth.username, password);
        let auth_header = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(raw_creds.as_bytes())
        );
        Ok(Self {
            profile,
            http,
            auth_header,
        })
    }

    fn supp_mode(&self) -> Option<&str> {
        self.profile.supplementary_characters.as_deref()
    }

    fn encode_comment(&self, text: &str) -> String {
        encode_comment_text(text, self.supp_mode())
    }

    fn api_base_url(&self, api_name: Option<&str>, api_version: Option<&str>) -> String {
        let base = self.profile.base_url.trim_end_matches('/');
        let name = api_name.filter(|s| !s.is_empty()).unwrap_or("api");
        let version = api_version
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if self.profile.api_version.is_empty() {
                    "2"
                } else {
                    self.profile.api_version.as_str()
                }
            });
        format!("{base}/rest/{name}/{version}")
    }

    fn auth_base_url(&self) -> String {
        let base = self.profile.base_url.trim_end_matches('/');
        format!("{base}/rest/auth/1")
    }

    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        api_name: Option<&str>,
        api_version: Option<&str>,
        auth_endpoint: bool,
        query: Option<&Map<String, Value>>,
    ) -> AppResult<Value> {
        let base = if auth_endpoint {
            self.auth_base_url()
        } else {
            self.api_base_url(api_name, api_version)
        };
        let normalized_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        let mut url = Url::parse(&format!("{base}{normalized_path}"))
            .map_err(|e| AppError::generic(format!("Invalid request URL: {e}")))?;

        if let Some(q) = query {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in q {
                match v {
                    Value::Null => {}
                    Value::String(s) if s.is_empty() => {}
                    Value::String(s) => {
                        pairs.append_pair(k, s);
                    }
                    Value::Bool(b) => {
                        pairs.append_pair(k, if *b { "true" } else { "false" });
                    }
                    Value::Number(n) => {
                        pairs.append_pair(k, &n.to_string());
                    }
                    other => {
                        pairs.append_pair(k, &other.to_string());
                    }
                }
            }
        }

        let http_method = Method::from_bytes(method.as_bytes())
            .map_err(|e| AppError::generic(format!("Invalid HTTP method {method}: {e}")))?;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&self.auth_header)
                .map_err(|e| AppError::generic(format!("Invalid auth header: {e}")))?,
        );
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

        let mut req = self.http.request(http_method, url).headers(headers);
        if let Some(payload) = body {
            req = req
                .header(CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(&payload)?);
        }

        let timeout_ms = if self.profile.timeout_ms == 0 {
            30_000
        } else {
            self.profile.timeout_ms
        };
        let response = req.send().await.map_err(|err| {
            if err.is_timeout() {
                AppError::jira_api(format!("Request timeout after {timeout_ms}ms"), 408, None)
            } else {
                AppError::generic(format!("fetch failed: {err}"))
            }
        })?;

        let status = response.status();
        let content_len_zero = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            == Some("0");

        if status == StatusCode::NO_CONTENT || (status.is_success() && content_len_zero) {
            return Ok(json!({}));
        }

        let text = response.text().await.map_err(|err| {
            if err.is_timeout() {
                AppError::jira_api(format!("Request timeout after {timeout_ms}ms"), 408, None)
            } else {
                AppError::generic(format!("Failed reading Jira response: {err}"))
            }
        })?;

        let parsed: Value = if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.clone()))
        };

        if !status.is_success() {
            let mut message = format!("Request failed with status {}", status.as_u16());
            if let Some(obj) = parsed.as_object() {
                if let Some(first) = obj
                    .get("errorMessages")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                {
                    if let Some(s) = first.as_str() {
                        message = s.to_string();
                    } else {
                        message = first.to_string();
                    }
                } else if let Some(msg) = obj.get("message").and_then(Value::as_str) {
                    message = msg.to_string();
                }
            }
            return Err(AppError::jira_api(message, status.as_u16(), Some(parsed)));
        }

        Ok(parsed)
    }

    pub async fn get_current_session(&self) -> AppResult<Value> {
        self.request("GET", "/session", None, None, None, true, None)
            .await
    }

    pub async fn get_current_user(&self) -> AppResult<Value> {
        self.request("GET", "/myself", None, None, None, false, None)
            .await
    }

    pub async fn get_server_info(&self) -> AppResult<Value> {
        self.request("GET", "/serverInfo", None, None, None, false, None)
            .await
    }

    pub async fn get_user(&self, username: &str) -> AppResult<Value> {
        let mut q = Map::new();
        q.insert("username".to_string(), Value::String(username.to_string()));
        self.request("GET", "/user", None, None, None, false, Some(&q))
            .await
    }

    pub async fn search_users(&self, query: &Map<String, Value>) -> AppResult<Value> {
        self.request("GET", "/user/search", None, None, None, false, Some(query))
            .await
    }

    pub async fn search_assignable_users(&self, query: &Map<String, Value>) -> AppResult<Value> {
        self.request(
            "GET",
            "/user/assignable/search",
            None,
            None,
            None,
            false,
            Some(query),
        )
        .await
    }

    pub async fn get_issue(
        &self,
        issue_key: &str,
        fields: Option<&str>,
        expand: Option<&str>,
    ) -> AppResult<Value> {
        let mut q = Map::new();
        if let Some(f) = fields.filter(|s| !s.is_empty()) {
            q.insert("fields".to_string(), Value::String(f.to_string()));
        }
        if let Some(e) = expand.filter(|s| !s.is_empty()) {
            q.insert("expand".to_string(), Value::String(e.to_string()));
        }
        let path = format!("/issue/{}", urlencoding(issue_key));
        self.request("GET", &path, None, None, None, false, Some(&q))
            .await
    }

    pub async fn create_issue(&self, fields: Value) -> AppResult<Value> {
        self.request(
            "POST",
            "/issue",
            Some(json!({ "fields": fields })),
            None,
            None,
            false,
            None,
        )
        .await
    }

    pub async fn edit_issue(
        &self,
        issue_key: &str,
        mut payload: Map<String, Value>,
        notify_users: Option<bool>,
    ) -> AppResult<Value> {
        if let Some(update) = payload.get("update").cloned() {
            payload.insert(
                "update".to_string(),
                encode_comment_operations(&update, self.supp_mode()),
            );
        }
        let mut q = Map::new();
        if let Some(nu) = notify_users {
            q.insert("notifyUsers".to_string(), Value::Bool(nu));
        }
        let path = format!("/issue/{}", urlencoding(issue_key));
        self.request(
            "PUT",
            &path,
            Some(Value::Object(payload)),
            None,
            None,
            false,
            if q.is_empty() { None } else { Some(&q) },
        )
        .await
    }

    pub async fn delete_issue(&self, issue_key: &str, delete_subtasks: bool) -> AppResult<Value> {
        let mut q = Map::new();
        if delete_subtasks {
            q.insert("deleteSubtasks".to_string(), Value::Bool(true));
        }
        let path = format!("/issue/{}", urlencoding(issue_key));
        self.request(
            "DELETE",
            &path,
            None,
            None,
            None,
            false,
            if q.is_empty() { None } else { Some(&q) },
        )
        .await
    }

    pub async fn get_comments(&self, issue_key: &str) -> AppResult<Value> {
        let path = format!("/issue/{}/comment", urlencoding(issue_key));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn get_comments_paged(
        &self,
        issue_key: &str,
        start_at: usize,
        max_results: usize,
    ) -> AppResult<Value> {
        let mut q = Map::new();
        q.insert("startAt".to_string(), json!(start_at));
        q.insert("maxResults".to_string(), json!(max_results));
        let path = format!("/issue/{}/comment", urlencoding(issue_key));
        self.request("GET", &path, None, None, None, false, Some(&q))
            .await
    }

    pub async fn add_comment(&self, issue_key: &str, body: &str) -> AppResult<Value> {
        let encoded = self.encode_comment(body);
        let path = format!("/issue/{}/comment", urlencoding(issue_key));
        self.request(
            "POST",
            &path,
            Some(json!({ "body": encoded })),
            None,
            None,
            false,
            None,
        )
        .await
    }

    pub async fn update_comment(
        &self,
        issue_key: &str,
        comment_id: &str,
        body: &str,
    ) -> AppResult<Value> {
        let encoded = self.encode_comment(body);
        let path = format!(
            "/issue/{}/comment/{}",
            urlencoding(issue_key),
            urlencoding(comment_id)
        );
        self.request(
            "PUT",
            &path,
            Some(json!({ "body": encoded })),
            None,
            None,
            false,
            None,
        )
        .await
    }

    pub async fn delete_comment(&self, issue_key: &str, comment_id: &str) -> AppResult<Value> {
        let path = format!(
            "/issue/{}/comment/{}",
            urlencoding(issue_key),
            urlencoding(comment_id)
        );
        self.request("DELETE", &path, None, None, None, false, None)
            .await
    }

    pub async fn assign_issue(&self, issue_key: &str, username: Option<&str>) -> AppResult<Value> {
        let path = format!("/issue/{}/assignee", urlencoding(issue_key));
        let name_val = match username {
            Some(u) => Value::String(u.to_string()),
            None => Value::Null,
        };
        self.request(
            "PUT",
            &path,
            Some(json!({ "name": name_val })),
            None,
            None,
            false,
            None,
        )
        .await
    }

    pub async fn get_transitions(&self, issue_key: &str) -> AppResult<Value> {
        let path = format!("/issue/{}/transitions", urlencoding(issue_key));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn transition_issue(
        &self,
        issue_key: &str,
        transition_id: &str,
        comment: Option<&str>,
        fields: Option<Value>,
        update: Option<Value>,
    ) -> AppResult<Value> {
        let mut body = Map::new();
        body.insert("transition".to_string(), json!({ "id": transition_id }));
        let mut merged_update = Map::new();
        if let Some(c) = comment.filter(|s| !s.is_empty()) {
            merged_update.insert("comment".to_string(), json!([{ "add": { "body": c } }]));
        }
        if let Some(f) = fields {
            body.insert("fields".to_string(), f);
        }
        if let Some(Value::Object(u)) = update {
            for (k, v) in u {
                merged_update.insert(k, v);
            }
        }
        if !merged_update.is_empty() {
            let encoded = encode_comment_operations(&Value::Object(merged_update), self.supp_mode());
            body.insert("update".to_string(), encoded);
        }
        let path = format!("/issue/{}/transitions", urlencoding(issue_key));
        self.request(
            "POST",
            &path,
            Some(Value::Object(body)),
            None,
            None,
            false,
            None,
        )
        .await
    }

    pub async fn get_edit_meta(&self, issue_key: &str) -> AppResult<Value> {
        let path = format!("/issue/{}/editmeta", urlencoding(issue_key));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn search(
        &self,
        jql: &str,
        max_results: u64,
        start_at: u64,
        fields: Option<Vec<String>>,
        expand: Option<Vec<String>>,
    ) -> AppResult<Value> {
        let field_vec = fields.unwrap_or_else(|| {
            vec![
                "summary".into(),
                "status".into(),
                "assignee".into(),
                "reporter".into(),
                "priority".into(),
                "issuetype".into(),
                "project".into(),
                "labels".into(),
                "components".into(),
                "fixVersions".into(),
                "created".into(),
                "updated".into(),
            ]
        });
        let mut body = json!({
            "jql": jql,
            "maxResults": max_results,
            "startAt": start_at,
            "fields": field_vec,
        });
        if let Some(exp) = expand.filter(|v| !v.is_empty()) {
            body["expand"] = json!(exp);
        }
        self.request("POST", "/search", Some(body), None, None, false, None)
            .await
    }

    pub async fn get_projects(&self) -> AppResult<Value> {
        self.request("GET", "/project", None, None, None, false, None)
            .await
    }

    pub async fn get_project(&self, project_key: &str) -> AppResult<Value> {
        let path = format!("/project/{}", urlencoding(project_key));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn get_version(&self, version_id: &str) -> AppResult<Value> {
        let path = format!("/version/{}", urlencoding(version_id));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn get_version_unresolved_issue_count(&self, version_id: &str) -> AppResult<Value> {
        let path = format!("/version/{}/unresolvedIssueCount", urlencoding(version_id));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn get_version_related_issue_counts(&self, version_id: &str) -> AppResult<Value> {
        let path = format!("/version/{}/relatedIssueCounts", urlencoding(version_id));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn get_fields(&self) -> AppResult<Value> {
        self.request("GET", "/field", None, None, None, false, None)
            .await
    }

    pub async fn get_priorities(&self) -> AppResult<Value> {
        self.request("GET", "/priority", None, None, None, false, None)
            .await
    }

    pub async fn get_statuses(&self) -> AppResult<Value> {
        self.request("GET", "/status", None, None, None, false, None)
            .await
    }

    pub async fn get_issue_types(&self) -> AppResult<Value> {
        self.request("GET", "/issuetype", None, None, None, false, None)
            .await
    }

    pub async fn get_create_meta(&self, query: &Map<String, Value>) -> AppResult<Value> {
        self.request(
            "GET",
            "/issue/createmeta",
            None,
            None,
            None,
            false,
            Some(query),
        )
        .await
    }

    pub async fn list_attachments(&self, issue_key: &str) -> AppResult<Vec<Value>> {
        let issue = self.get_issue(issue_key, Some("attachment"), None).await?;
        Ok(issue
            .pointer("/fields/attachment")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn get_attachment_meta(&self, attachment_id: &str) -> AppResult<Value> {
        let path = format!("/attachment/{}", urlencoding(attachment_id));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn download_attachment(&self, content_url: &str) -> AppResult<(Vec<u8>, String)> {
        let response = self
            .http
            .get(content_url)
            .header(AUTHORIZATION, &self.auth_header)
            .send()
            .await
            .map_err(|e| AppError::generic(format!("Failed to download attachment: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(AppError::jira_api(
                format!(
                    "Failed to download attachment from {content_url} (status {})",
                    status.as_u16()
                ),
                status.as_u16(),
                None,
            ));
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| AppError::generic(format!("Failed reading attachment bytes: {e}")))?
            .to_vec();
        Ok((bytes, content_type))
    }

    pub async fn upload_attachment(
        &self,
        issue_key: &str,
        file_path: &Path,
        filename: Option<&str>,
    ) -> AppResult<Vec<Value>> {
        let bytes = tokio::fs::read(file_path).await.map_err(|e| {
            AppError::generic(format!(
                "Failed to read attachment {}: {e}",
                file_path.display()
            ))
        })?;
        let name = filename
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| {
                file_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| "attachment".to_string());
        let part = reqwest::multipart::Part::bytes(bytes).file_name(name);
        let form = reqwest::multipart::Form::new().part("file", part);
        let url = format!(
            "{}/issue/{}/attachments",
            self.api_base_url(None, None),
            urlencoding(issue_key)
        );
        let timeout_ms = if self.profile.timeout_ms == 0 {
            30_000
        } else {
            self.profile.timeout_ms
        };
        let response = self
            .http
            .post(&url)
            .header(AUTHORIZATION, &self.auth_header)
            .header(ACCEPT, "application/json")
            .header("X-Atlassian-Token", "no-check")
            .multipart(form)
            .send()
            .await
            .map_err(|err| {
                if err.is_timeout() {
                    AppError::jira_api(
                        format!("Request timeout after {timeout_ms}ms"),
                        408,
                        None,
                    )
                } else {
                    AppError::generic(format!("Attachment upload failed: {err}"))
                }
            })?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let parsed: Value = if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text))
        };
        if !status.is_success() {
            let mut message = format!("Attachment upload failed with status {}", status.as_u16());
            if let Some(obj) = parsed.as_object() {
                if let Some(first) = obj
                    .get("errorMessages")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                {
                    message = first.to_string();
                } else if let Some(msg) = obj.get("message").and_then(Value::as_str) {
                    message = msg.to_string();
                }
            }
            return Err(AppError::jira_api(message, status.as_u16(), Some(parsed)));
        }
        match parsed {
            Value::Array(arr) => Ok(arr),
            other => Ok(vec![other]),
        }
    }

    pub async fn get_voters(&self, issue_key: &str) -> AppResult<Value> {
        let path = format!("/issue/{}/votes", urlencoding(issue_key));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn add_vote(&self, issue_key: &str) -> AppResult<Value> {
        let path = format!("/issue/{}/votes", urlencoding(issue_key));
        self.request("POST", &path, None, None, None, false, None)
            .await
    }

    pub async fn remove_vote(&self, issue_key: &str) -> AppResult<Value> {
        let path = format!("/issue/{}/votes", urlencoding(issue_key));
        self.request("DELETE", &path, None, None, None, false, None)
            .await
    }

    pub async fn get_watchers(&self, issue_key: &str) -> AppResult<Value> {
        let path = format!("/issue/{}/watchers", urlencoding(issue_key));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn add_watcher(&self, issue_key: &str, username: &str) -> AppResult<Value> {
        let path = format!("/issue/{}/watchers", urlencoding(issue_key));
        self.request(
            "POST",
            &path,
            Some(Value::String(username.to_string())),
            None,
            None,
            false,
            None,
        )
        .await
    }

    pub async fn remove_watcher(&self, issue_key: &str, username: &str) -> AppResult<Value> {
        let mut q = Map::new();
        q.insert("username".to_string(), Value::String(username.to_string()));
        let path = format!("/issue/{}/watchers", urlencoding(issue_key));
        self.request("DELETE", &path, None, None, None, false, Some(&q))
            .await
    }

    pub async fn get_worklogs(&self, issue_key: &str) -> AppResult<Value> {
        let path = format!("/issue/{}/worklog", urlencoding(issue_key));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn add_worklog(
        &self,
        issue_key: &str,
        mut worklog: Map<String, Value>,
        query: &Map<String, Value>,
    ) -> AppResult<Value> {
        if let Some(Value::String(c)) = worklog.get("comment").cloned() {
            worklog.insert("comment".to_string(), Value::String(self.encode_comment(&c)));
        }
        let path = format!("/issue/{}/worklog", urlencoding(issue_key));
        self.request(
            "POST",
            &path,
            Some(Value::Object(worklog)),
            None,
            None,
            false,
            Some(query),
        )
        .await
    }

    pub async fn update_worklog(
        &self,
        issue_key: &str,
        worklog_id: &str,
        mut worklog: Map<String, Value>,
        query: &Map<String, Value>,
    ) -> AppResult<Value> {
        if let Some(Value::String(c)) = worklog.get("comment").cloned() {
            worklog.insert("comment".to_string(), Value::String(self.encode_comment(&c)));
        }
        let path = format!(
            "/issue/{}/worklog/{}",
            urlencoding(issue_key),
            urlencoding(worklog_id)
        );
        self.request(
            "PUT",
            &path,
            Some(Value::Object(worklog)),
            None,
            None,
            false,
            Some(query),
        )
        .await
    }

    pub async fn delete_worklog(
        &self,
        issue_key: &str,
        worklog_id: &str,
        query: &Map<String, Value>,
    ) -> AppResult<Value> {
        let path = format!(
            "/issue/{}/worklog/{}",
            urlencoding(issue_key),
            urlencoding(worklog_id)
        );
        self.request("DELETE", &path, None, None, None, false, Some(query))
            .await
    }

    pub async fn get_issue_link_types(&self) -> AppResult<Value> {
        self.request("GET", "/issueLinkType", None, None, None, false, None)
            .await
    }

    pub async fn get_issue_link(&self, link_id: &str) -> AppResult<Value> {
        let path = format!("/issueLink/{}", urlencoding(link_id));
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn link_issues(&self, mut payload: Map<String, Value>) -> AppResult<Value> {
        if let Some(Value::Object(mut c)) = payload.get("comment").cloned() {
            if let Some(Value::String(body)) = c.get("body").cloned() {
                c.insert("body".to_string(), Value::String(self.encode_comment(&body)));
            }
            payload.insert("comment".to_string(), Value::Object(c));
        }
        self.request(
            "POST",
            "/issueLink",
            Some(Value::Object(payload)),
            None,
            None,
            false,
            None,
        )
        .await
    }

    pub async fn delete_issue_link(&self, link_id: &str) -> AppResult<Value> {
        let path = format!("/issueLink/{}", urlencoding(link_id));
        self.request("DELETE", &path, None, None, None, false, None)
            .await
    }

    pub async fn get_remote_links(
        &self,
        issue_key: &str,
        global_id: Option<&str>,
    ) -> AppResult<Value> {
        let mut q = Map::new();
        if let Some(g) = global_id.filter(|s| !s.is_empty()) {
            q.insert("globalId".to_string(), Value::String(g.to_string()));
        }
        let path = format!("/issue/{}/remotelink", urlencoding(issue_key));
        self.request("GET", &path, None, None, None, false, Some(&q))
            .await
    }

    pub async fn get_remote_link(&self, issue_key: &str, link_id: &str) -> AppResult<Value> {
        let path = format!(
            "/issue/{}/remotelink/{}",
            urlencoding(issue_key),
            urlencoding(link_id)
        );
        self.request("GET", &path, None, None, None, false, None)
            .await
    }

    pub async fn upsert_remote_link(&self, issue_key: &str, payload: Value) -> AppResult<Value> {
        let path = format!("/issue/{}/remotelink", urlencoding(issue_key));
        self.request("POST", &path, Some(payload), None, None, false, None)
            .await
    }

    pub async fn update_remote_link(
        &self,
        issue_key: &str,
        link_id: &str,
        payload: Value,
    ) -> AppResult<Value> {
        let path = format!(
            "/issue/{}/remotelink/{}",
            urlencoding(issue_key),
            urlencoding(link_id)
        );
        self.request("PUT", &path, Some(payload), None, None, false, None)
            .await
    }

    pub async fn delete_remote_link(&self, issue_key: &str, link_id: &str) -> AppResult<Value> {
        let path = format!(
            "/issue/{}/remotelink/{}",
            urlencoding(issue_key),
            urlencoding(link_id)
        );
        self.request("DELETE", &path, None, None, None, false, None)
            .await
    }

    pub async fn delete_remote_link_by_global_id(
        &self,
        issue_key: &str,
        global_id: &str,
    ) -> AppResult<Value> {
        let mut q = Map::new();
        q.insert("globalId".to_string(), Value::String(global_id.to_string()));
        let path = format!("/issue/{}/remotelink", urlencoding(issue_key));
        self.request("DELETE", &path, None, None, None, false, Some(&q))
            .await
    }

    pub async fn agile_request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        query: Option<&Map<String, Value>>,
    ) -> AppResult<Value> {
        self.request(method, path, body, Some("agile"), Some("1.0"), false, query)
            .await
    }

    pub async fn get_boards(&self, query: &Map<String, Value>) -> AppResult<Value> {
        self.agile_request("GET", "/board", None, Some(query)).await
    }

    pub async fn get_board(&self, board_id: &str) -> AppResult<Value> {
        let path = format!("/board/{}", urlencoding(board_id));
        self.agile_request("GET", &path, None, None).await
    }

    pub async fn get_board_issues(
        &self,
        board_id: &str,
        query: &Map<String, Value>,
    ) -> AppResult<Value> {
        let path = format!("/board/{}/issue", urlencoding(board_id));
        self.agile_request("GET", &path, None, Some(query)).await
    }

    pub async fn get_backlog_issues(
        &self,
        board_id: &str,
        query: &Map<String, Value>,
    ) -> AppResult<Value> {
        let path = format!("/board/{}/backlog", urlencoding(board_id));
        self.agile_request("GET", &path, None, Some(query)).await
    }

    pub async fn get_sprints(
        &self,
        board_id: &str,
        query: &Map<String, Value>,
    ) -> AppResult<Value> {
        let path = format!("/board/{}/sprint", urlencoding(board_id));
        self.agile_request("GET", &path, None, Some(query)).await
    }

    pub async fn get_sprint_issues(
        &self,
        sprint_id: &str,
        query: &Map<String, Value>,
    ) -> AppResult<Value> {
        let path = format!("/sprint/{}/issue", urlencoding(sprint_id));
        self.agile_request("GET", &path, None, Some(query)).await
    }

    pub async fn move_issues_to_sprint(
        &self,
        sprint_id: &str,
        issues: Vec<String>,
    ) -> AppResult<Value> {
        let path = format!("/sprint/{}/issue", urlencoding(sprint_id));
        self.agile_request("POST", &path, Some(json!({ "issues": issues })), None)
            .await
    }

    pub async fn move_issues_to_backlog(&self, issues: Vec<String>) -> AppResult<Value> {
        self.agile_request("POST", "/backlog/issue", Some(json!({ "issues": issues })), None)
            .await
    }

    pub async fn raw_get(
        &self,
        api_name: Option<&str>,
        api_version: Option<&str>,
        path: &str,
        query: Option<&Map<String, Value>>,
    ) -> AppResult<Value> {
        self.request("GET", path, None, api_name, api_version, false, query)
            .await
    }

    pub async fn raw_request(
        &self,
        method: &str,
        api_name: Option<&str>,
        api_version: Option<&str>,
        path: &str,
        query: Option<&Map<String, Value>>,
        body: Option<Value>,
    ) -> AppResult<Value> {
        self.request(method, path, body, api_name, api_version, false, query)
            .await
    }
}

pub fn urlencoding(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}
