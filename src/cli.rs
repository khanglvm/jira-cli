use crate::cache_store::CacheStore;
use crate::client::JiraClient;
use crate::config::{
    BuildProfileInput, PreflightConfig, build_profile, default_cache_dir, default_config_path,
    default_daemon_socket, default_tmp_dir, get_profile, list_profiles, load_config,
    redact_profile, resolve_path, save_config,
};
use crate::daemon::ipc::{ping_socket, stream_ndjson_to_stdout, try_daemon_invoke, unix_request_json};
use crate::daemon::store::{EventFilter, Sink, Subscription};
use crate::daemon::{DaemonOptions, WorkflowManifest, ensure_default_config_matches, run_daemon};
use crate::errors::{AppError, AppResult};
use crate::keyring::{
    hydrate_profile_from_keychain, remove_profile_from_keychain, secure_profile_for_storage,
};
use crate::result_store::ResultStore;
use crate::tools::{InvokeOptions, invoke_tool, resolve_tool_name, tool_definitions};
use crate::utils::{is_mutating_tool, parse_csv, read_json_arg, read_text_arg, split_jql_order_by};
use clap::{Args, Parser, Subcommand};
use futures::stream::{self, StreamExt};
use hyper::Method;
use serde_json::{Map, Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(
    name = "jira-cli",
    about = "Fast Rust Jira Server 7.x CLI and instant-event runtime service for agents and consumers",
    disable_version_flag = true,
    after_help = "Common shortcuts:\n  jira-cli mine\n  jira-cli show PROJ-123\n  jira-cli release https://jira.example.com/projects/PROJ/versions/12345\n  jira-cli comment PROJ-123 --body \"Done.\" --perform-action\n  jira-cli daemon start\n  jira-cli events subscribe my-watch --projects PROJ --interval-ms 5000\n  jira-cli events stream --subscription my-watch\n  jira-cli hooks add notify --kind exec --subscription my-watch --command ./on-jira.sh\n\nRun 'jira-cli easy' for JSON recipes."
)]
pub struct Cli {
    /// Print version
    #[arg(short = 'V', long = "version")]
    pub version: bool,

    #[command(flatten)]
    pub shared: SharedOpts,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Args, Debug, Clone)]
pub struct SharedOpts {
    /// Config file path
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// Profile ID
    #[arg(long, global = true)]
    pub profile: Option<String>,

    /// Result mode: auto|inline|file
    #[arg(long, global = true, default_value = "auto")]
    pub result_mode: String,

    /// Max inline JSON bytes
    #[arg(long, global = true, default_value_t = 12000)]
    pub inline_max_bytes: usize,

    /// Temp result directory
    #[arg(long, global = true)]
    pub tmp_dir: Option<PathBuf>,

    /// Cache directory
    #[arg(long, global = true)]
    pub cache_dir: Option<PathBuf>,

    /// Cache TTL in days
    #[arg(long, global = true, default_value_t = 30)]
    pub cache_ttl_days: i64,

    /// Disable local cache
    #[arg(long, global = true, default_value_t = false)]
    pub no_cache: bool,

    /// Pretty-print JSON output
    #[arg(long, global = true, default_value_t = false)]
    pub pretty: bool,

    /// Bypass running runtime daemon and connect directly to Jira
    #[arg(long, global = true, default_value_t = false)]
    pub direct: bool,

    /// Explicit runtime daemon Unix socket path
    #[arg(long, global = true)]
    pub daemon_socket: Option<PathBuf>,

    /// Redaction preset, comma-separated pack IDs/paths, or "off" (default: secrets, credentials, strict PII)
    #[arg(long, env = "JIRA_CLI_REDACT", global = true, default_value = "default")]
    pub redact: String,

    /// Disable output redaction
    #[arg(long, global = true, default_value_t = false)]
    pub no_redact: bool,

    /// Optional TOML/JSON config file for custom redact packs and rules
    #[arg(long, env = "JIRA_CLI_REDACT_CONFIG", global = true)]
    pub redact_config: Option<PathBuf>,
}

impl SharedOpts {
    pub fn config_path(&self) -> PathBuf {
        self.config
            .as_deref()
            .map(resolve_path)
            .unwrap_or_else(default_config_path)
    }

    pub fn cache_dir_path(&self) -> PathBuf {
        self.cache_dir
            .as_deref()
            .map(resolve_path)
            .unwrap_or_else(default_cache_dir)
    }

    pub fn tmp_dir_path(&self) -> PathBuf {
        self.tmp_dir
            .as_deref()
            .map(resolve_path)
            .unwrap_or_else(default_tmp_dir)
    }

    pub fn socket_path(&self) -> PathBuf {
        self.daemon_socket
            .as_deref()
            .map(resolve_path)
            .unwrap_or_else(|| default_daemon_socket(&self.cache_dir_path()))
    }

    pub fn should_try_daemon(&self) -> bool {
        if self.direct {
            return false;
        }
        if self.daemon_socket.is_some()
            || std::env::var("JIRA_CLI_DAEMON_SOCKET")
                .ok()
                .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
        ensure_default_config_matches(&self.config_path())
    }

    pub fn build_masker(&self) -> Option<Arc<redact_core::Masker>> {
        let trimmed = self.redact.trim();
        if self.no_redact
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("false")
            || trimmed == "0"
        {
            return None;
        }
        let mut builder = redact_core::Masker::builder()
            .allow_pattern(r"\b[A-Z]{2,10}-\d{1,7}\b");
        if let Some(ref cfg_path) = self.redact_config {
            if let Ok(cfg) = redact_core::ConfigFile::from_file(cfg_path)
                && let Ok(b) = builder.apply_config(cfg)
            {
                return b.build().ok().map(Arc::new);
            }
            return None;
        }
        if trimmed.eq_ignore_ascii_case("default") {
            builder = builder
                .use_preset("default")
                .and_then(|b| b.use_pack("pii-vn"))
                .ok()?
                .disable_rule("vn-address")
                .disable_rule("vn-phone-mobile");
        } else if matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "secrets" | "pii" | "strict"
        ) {
            builder = builder.use_preset(&trimmed.to_ascii_lowercase()).ok()?;
        } else {
            for part in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                builder = builder.use_pack(part).ok()?;
            }
        }
        builder.build().ok().map(Arc::new)
    }

    pub fn result_store(&self) -> ResultStore {
        ResultStore::new(
            self.tmp_dir_path(),
            self.result_mode.clone(),
            self.inline_max_bytes,
            self.pretty,
        )
        .with_masker(self.build_masker())
    }
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Manage Jira workspaces/accounts
    Profile {
        #[command(subcommand)]
        cmd: ProfileCmd,
    },
    /// Inspect Jira tool contracts
    Tools {
        #[command(subcommand)]
        cmd: ToolsCmd,
    },
    /// Show quick agent recipes for common Jira work
    Easy,
    /// Quick list current user's unresolved issues
    Mine {
        #[arg(long, default_value_t = 20)]
        max_results: u64,
    },
    /// Quick search issues with useful daily filters
    Search {
        jql: Option<String>,
        #[arg(long)]
        mine: bool,
        #[arg(long)]
        reported: bool,
        #[arg(long)]
        watched: bool,
        #[arg(long)]
        open: bool,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        status_category: Option<String>,
        #[arg(long, default_value = "updated DESC")]
        order_by: String,
        #[arg(long, default_value_t = 20)]
        max_results: u64,
        #[arg(long)]
        fields: Option<String>,
    },
    /// Quick show one issue
    Show {
        issue_key: String,
        #[arg(long)]
        fields: Option<String>,
        #[arg(long)]
        expand: Option<String>,
    },
    /// Get a Jira release board from a project version URL or numeric version id
    Release { release_board: String },
    /// Quick create an issue
    Create {
        project_key: String,
        summary: String,
        #[arg(long, default_value = "Task")]
        issue_type: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        description_file: Option<PathBuf>,
        #[arg(long)]
        assignee: Option<String>,
        #[arg(long)]
        priority: Option<String>,
        #[arg(long)]
        label: Vec<String>,
        #[arg(long)]
        fields: Option<String>,
        #[arg(long)]
        perform_action: bool,
    },
    /// Quick assign issue to username/display name/email, me, auto, or none
    Assign(AssignArgs),
    /// Natural Jira ticket shortcuts
    Ticket {
        #[command(subcommand)]
        cmd: TicketCmd,
    },
    /// Quick transition issue by transition id/name or destination status
    Move {
        issue_key: String,
        transition: String,
        #[arg(long)]
        comment: Option<String>,
        #[arg(long)]
        fields: Option<String>,
        #[arg(long)]
        update: Option<String>,
        #[arg(long)]
        perform_action: bool,
    },
    /// Quick add, remove, or set labels
    Label {
        issue_key: String,
        #[arg(long)]
        add: Option<String>,
        #[arg(long)]
        remove: Option<String>,
        #[arg(long)]
        set: Option<String>,
        #[arg(long)]
        perform_action: bool,
    },
    /// Quick add a comment, optionally with attachments or inline images
    Comment {
        issue_key: String,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        body_file: Option<PathBuf>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        attach: Vec<String>,
        #[arg(long)]
        inline_image: Vec<String>,
        #[arg(long, default_value = "thumbnail")]
        inline_image_mode: String,
        #[arg(long)]
        perform_action: bool,
    },
    /// Quick add a worklog
    Worklog {
        issue_key: String,
        time_spent: String,
        #[arg(long)]
        comment: Option<String>,
        #[arg(long)]
        started: Option<String>,
        #[arg(long)]
        perform_action: bool,
    },
    /// Quick link two issues
    Link {
        inward_issue_key: String,
        outward_issue_key: String,
        #[arg(long = "type", default_value = "Relates")]
        link_type: String,
        #[arg(long)]
        comment: Option<String>,
        #[arg(long)]
        perform_action: bool,
    },
    /// Quick add/update a remote link
    RemoteLink {
        issue_key: String,
        url: String,
        title: String,
        #[arg(long)]
        relationship: Option<String>,
        #[arg(long)]
        global_id: Option<String>,
        #[arg(long)]
        summary: Option<String>,
        #[arg(long, default_value = "external")]
        application_type: String,
        #[arg(long, default_value = "External Link")]
        application_name: String,
        #[arg(long)]
        perform_action: bool,
    },
    /// Quick watch or unwatch an issue
    Watch {
        issue_key: String,
        #[arg(default_value = "me")]
        username: String,
        #[arg(long)]
        remove: bool,
        #[arg(long)]
        perform_action: bool,
    },
    /// Quick vote or unvote an issue
    Vote {
        issue_key: String,
        #[arg(long)]
        remove: bool,
        #[arg(long)]
        perform_action: bool,
    },
    /// Quick list cached assignable users for a board/project/issue
    Users {
        #[arg(long)]
        board: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        issue: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 50)]
        max_results: u64,
        #[arg(long, default_value_t = 100)]
        issue_sample_size: u64,
        #[arg(long)]
        refresh_cache: bool,
    },
    /// Quick upload one or more attachments
    Attach {
        issue_key: String,
        #[arg(required = true)]
        files: Vec<String>,
        #[arg(long)]
        perform_action: bool,
    },
    /// Quick list Jira Agile boards
    Boards {
        #[arg(long)]
        project: Option<String>,
        #[arg(long = "type")]
        board_type: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value_t = 20)]
        max_results: u64,
    },
    /// Quick list sprints for a board
    Sprints {
        board_id: String,
        #[arg(long)]
        state: Option<String>,
        #[arg(long, default_value_t = 20)]
        max_results: u64,
    },
    /// Invoke one Jira tool
    Invoke {
        tool: String,
        #[arg(long)]
        args: Option<String>,
        #[arg(long)]
        args_file: Option<PathBuf>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        perform_action: bool,
    },
    /// Invoke independent Jira tools in one process (parallel for reads!)
    Batch {
        #[arg(long)]
        ops: Option<String>,
        #[arg(long)]
        ops_file: Option<PathBuf>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        perform_action: bool,
        /// Max concurrent read operations
        #[arg(long, default_value_t = 6)]
        concurrency: usize,
        /// Force sequential execution
        #[arg(long, default_value_t = false)]
        sequential: bool,
    },
    /// Inspect temp result files
    Tmp {
        #[command(subcommand)]
        cmd: TmpCmd,
    },
    /// Manage the persistent jira-cli runtime service (connection pooling + instant Jira v7 event engine)
    Daemon {
        #[command(subcommand)]
        cmd: DaemonCmd,
    },
    /// Real-time Jira v7 event subscriptions, streaming, fast local poll, and warm snapshots
    Events {
        #[command(subcommand)]
        cmd: EventsCmd,
    },
    /// Register open extendable push hooks (exec, http, jsonl) on Jira events
    Hooks {
        #[command(subcommand)]
        cmd: HooksCmd,
    },
    /// Declaratively apply or export multi-subscription & hook workflow manifests
    Workflow {
        #[command(subcommand)]
        cmd: WorkflowCmd,
    },
}

#[derive(Args, Debug, Clone)]
pub struct AssignArgs {
    pub issue_key: String,
    pub username: String,
    #[arg(long)]
    pub board: Option<String>,
    #[arg(long)]
    pub project: Option<String>,
    #[arg(long)]
    pub refresh_cache: bool,
    #[arg(long)]
    pub resolve_only: bool,
    #[arg(long)]
    pub perform_action: bool,
}

#[derive(Subcommand, Debug)]
pub enum TicketCmd {
    /// Alias for assign, with optional board/project user resolution
    Assign(AssignArgs),
}

#[derive(Subcommand, Debug)]
pub enum ProfileCmd {
    /// Add or update a Jira profile
    Add {
        id: String,
        #[arg(long)]
        base_url: String,
        #[arg(long)]
        username: String,
        #[arg(long)]
        password: String,
        #[arg(long, default_value = "2")]
        api_version: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        keyword: Option<String>,
        #[arg(long)]
        supplementary_characters: Option<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(long)]
        default: bool,
    },
    /// List saved profiles
    List,
    /// Show a redacted profile
    Show { id: Option<String> },
    /// Set default profile
    Use { id: String },
    /// Remove a profile
    Remove {
        id: String,
        #[arg(long)]
        keep_secret: bool,
    },
    /// Verify profile authentication
    Test { id: Option<String> },
    /// Configure or clear an optional connectivity/VPN preflight command on a profile
    Preflight {
        id: String,
        /// Command argv to run before daemon polling (repeatable or pass multiple args after --)
        #[arg(long = "cmd", num_args = 1..)]
        command: Vec<String>,
        #[arg(long, default_value_t = 0)]
        expect_exit: i32,
        #[arg(long)]
        needs_user_exit: Option<i32>,
        #[arg(long, default_value_t = 30000)]
        cooldown_ms: u64,
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ToolsCmd {
    List,
    Help { tool: Option<String> },
}

#[derive(Subcommand, Debug)]
pub enum TmpCmd {
    List,
    Cat { file: String },
    Gc {
        #[arg(long, default_value_t = 24)]
        older_than_hours: i64,
    },
}

#[derive(Subcommand, Debug)]
pub enum DaemonCmd {
    /// Start the runtime service (daemonizes in background unless --foreground is set)
    Start {
        /// Run in foreground (ideal for launchd / systemd / tests)
        #[arg(long)]
        foreground: bool,
        /// Optional loopback HTTP/SSE bind address (e.g. 127.0.0.1:4789)
        #[arg(long)]
        http: Option<String>,
        /// Optional explicit bearer token for loopback HTTP/SSE
        #[arg(long)]
        http_token: Option<String>,
    },
    /// Gracefully stop the running daemon
    Stop,
    /// Full daemon status including stats, profile health, subscriptions, and hooks
    Status,
    /// Lightweight daemon health check
    Health,
    /// Verify daemon liveness over Unix socket
    Ping,
    /// Trigger an immediate poll pass across active subscriptions
    Poke,
    /// Reload profiles/credentials in the running daemon and poke pollers
    Reload,
}

#[derive(Subcommand, Debug)]
pub enum EventsCmd {
    /// Create or update a durable Jira event subscription
    Subscribe {
        id: String,
        #[arg(long)]
        projects: Option<String>,
        #[arg(long)]
        keys: Option<String>,
        #[arg(long)]
        jql: Option<String>,
        #[arg(long)]
        extra_fields: Option<String>,
        #[arg(long)]
        event_types: Option<String>,
        #[arg(long)]
        filter_json: Option<String>,
        #[arg(long, default_value_t = 5000)]
        interval_ms: u64,
        #[arg(long, default_value_t = 180000)]
        sweep_ms: u64,
        #[arg(long)]
        emit_initial: bool,
        #[arg(long)]
        disabled: bool,
    },
    /// Delete a subscription
    Unsubscribe { id: String },
    /// List active subscriptions
    Subscriptions,
    /// Fast local poll of events from daemon SQLite journal
    Poll {
        #[arg(long)]
        after_seq: Option<i64>,
        #[arg(long)]
        consumer: Option<String>,
        #[arg(long)]
        subscription: Option<String>,
        #[arg(long)]
        issue: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        event_types: Option<String>,
        #[arg(long, default_value_t = 200)]
        limit: usize,
        #[arg(long)]
        auto_ack: bool,
    },
    /// Advance a named consumer's event cursor
    Ack { consumer: String, seq: i64 },
    /// Stream live Jira events as NDJSON (replays from --after-seq or --consumer cursor first)
    Stream {
        #[arg(long)]
        after_seq: Option<i64>,
        #[arg(long)]
        consumer: Option<String>,
        #[arg(long)]
        subscription: Option<String>,
        #[arg(long)]
        issue: Option<String>,
        #[arg(long)]
        event_types: Option<String>,
        #[arg(long)]
        max_events: Option<usize>,
        #[arg(long)]
        timeout_secs: Option<u64>,
    },
    /// Instant local query of issues updated since an ISO timestamp (with freshness flag)
    Changed {
        #[arg(long)]
        projects: Option<String>,
        #[arg(long)]
        also: Option<String>,
        #[arg(long)]
        since: String,
        #[arg(long, default_value_t = 60000)]
        max_stale_ms: u64,
    },
    /// Instant local read of hydrated Jira issue snapshots from the daemon's warm state
    Snapshots {
        #[arg(required = true)]
        keys: Vec<String>,
        #[arg(long, default_value_t = 60000)]
        max_stale_ms: u64,
    },
}

#[derive(Subcommand, Debug)]
pub enum HooksCmd {
    /// Register or update an extendable push hook (exec, http, or jsonl)
    Add {
        id: String,
        /// Sink kind: exec | http | jsonl
        #[arg(long)]
        kind: String,
        #[arg(long)]
        subscription: Option<String>,
        /// Command argv for kind=exec (repeatable or multiple args)
        #[arg(long = "command", num_args = 1..)]
        command: Vec<String>,
        /// Working directory for kind=exec
        #[arg(long)]
        cwd: Option<String>,
        /// Target URL for kind=http
        #[arg(long)]
        url: Option<String>,
        /// HTTP method for kind=http
        #[arg(long, default_value = "POST")]
        method: String,
        /// Custom HTTP header "Key: Value" (repeatable)
        #[arg(long = "header")]
        headers: Vec<String>,
        /// Optional HMAC-SHA256 signing secret for kind=http
        #[arg(long)]
        secret: Option<String>,
        /// Static JSON body override for kind=http (e.g. fixed trigger payload)
        #[arg(long)]
        static_body: Option<String>,
        /// Output file path for kind=jsonl
        #[arg(long)]
        path: Option<String>,
        /// Optional event filter JSON
        #[arg(long)]
        filter_json: Option<String>,
        /// Optional comma-separated event types filter
        #[arg(long)]
        event_types: Option<String>,
        #[arg(long, default_value_t = 300)]
        debounce_ms: u64,
        #[arg(long, default_value_t = 100)]
        max_batch: usize,
        #[arg(long, default_value_t = 15000)]
        timeout_ms: u64,
        #[arg(long, default_value_t = 3)]
        max_retries: u32,
        #[arg(long)]
        disabled: bool,
    },
    /// List registered hooks and delivery status
    List,
    /// Remove a hook
    Remove { id: String },
    /// Send a synthetic test event to verify a hook works
    Test { id: String },
    /// Replay stored journal events to a hook
    Replay {
        id: String,
        #[arg(long, default_value_t = 0)]
        after_seq: i64,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
}

#[derive(Subcommand, Debug)]
pub enum WorkflowCmd {
    /// Declaratively apply subscriptions and hooks from a JSON manifest file or stdin
    Apply {
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        #[arg(long)]
        stdin: bool,
    },
    /// Export current daemon subscriptions and hooks as a reusable JSON manifest
    Export,
}

fn easy_recipes() -> Value {
    json!([
        {
            "name": "my-open-issues",
            "command": "jira-cli mine --max-results 20",
            "toolCall": "jira-cli invoke search --args '{\"jql\":\"assignee = currentUser() AND resolution IS EMPTY ORDER BY priority DESC, updated DESC\",\"maxResults\":20}'"
        },
        {
            "name": "show-issue",
            "command": "jira-cli show PROJ-123",
            "toolCall": "jira-cli invoke get_issue --args '{\"issueKey\":\"PROJ-123\"}'"
        },
        {
            "name": "release-board",
            "command": "jira-cli release https://jira.example.com/projects/PROJ/versions/12345",
            "toolCall": "jira-cli invoke release.get --args '{\"releaseBoard\":\"https://jira.example.com/projects/PROJ/versions/12345\"}'"
        },
        {
            "name": "create-task",
            "command": "jira-cli create PROJ \"Fix login edge case\" --issue-type Bug --description \"Steps...\" --perform-action",
            "toolCall": "jira-cli invoke jira_create_issue --perform-action --args '{\"projectKey\":\"PROJ\",\"summary\":\"Fix login edge case\",\"issueType\":\"Bug\",\"description\":\"Steps...\",\"performAction\":true}'"
        },
        {
            "name": "comment-with-attachments",
            "command": "jira-cli comment PROJ-123 --body \"Done.\" --attach screenshot.png --perform-action",
            "toolCall": "jira-cli invoke comments.add-with-attachments --perform-action --args '{\"issueKey\":\"PROJ-123\",\"body\":\"Done.\",\"attachments\":[\"screenshot.png\"],\"performAction\":true}'"
        },
        {
            "name": "comment-with-inline-images",
            "command": "jira-cli comment PROJ-123 --body \"Evidence:\" --inline-image screenshot.png --perform-action",
            "toolCall": "jira-cli invoke comments.add-with-attachments --perform-action --args '{\"issueKey\":\"PROJ-123\",\"body\":\"Evidence:\",\"inlineImages\":[\"screenshot.png\"],\"performAction\":true}'"
        },
        {
            "name": "assign-to-me",
            "command": "jira-cli assign PROJ-123 me --perform-action",
            "toolCall": "jira-cli invoke issue.assign --perform-action --args '{\"issueKey\":\"PROJ-123\",\"username\":\"me\",\"performAction\":true}'"
        },
        {
            "name": "board-users-cache",
            "command": "jira-cli users --board 130 --query khang",
            "toolCall": "jira-cli invoke users.board --args '{\"boardId\":\"130\",\"query\":\"khang\",\"maxResults\":10}'"
        },
        {
            "name": "ticket-assign-from-board-users",
            "command": "jira-cli ticket assign PROJ-123 \"Khang Le\" --board 130 --resolve-only",
            "toolCall": "jira-cli invoke issue.assign --perform-action --args '{\"issueKey\":\"PROJ-123\",\"username\":\"Khang Le\",\"boardId\":\"130\",\"performAction\":true}'"
        },
        {
            "name": "upload-attachments",
            "command": "jira-cli attach PROJ-123 screenshot.png notes.txt --perform-action",
            "toolCall": "jira-cli invoke attachments.add --perform-action --args '{\"issueKey\":\"PROJ-123\",\"attachments\":[\"screenshot.png\",\"notes.txt\"],\"performAction\":true}'"
        },
        {
            "name": "transition-by-name",
            "command": "jira-cli move PROJ-123 \"Done\" --comment \"Fixed.\" --perform-action",
            "toolCall": "jira-cli invoke transitions.apply-by-name --perform-action --args '{\"issueKey\":\"PROJ-123\",\"transition\":\"Done\",\"comment\":\"Fixed.\",\"performAction\":true}'"
        },
        {
            "name": "worklog",
            "command": "jira-cli worklog PROJ-123 30m --comment \"Investigated logs\" --perform-action",
            "toolCall": "jira-cli invoke worklogs.add --perform-action --args '{\"issueKey\":\"PROJ-123\",\"timeSpent\":\"30m\",\"comment\":\"Investigated logs\",\"performAction\":true}'"
        },
        {
            "name": "link-issues",
            "command": "jira-cli link PROJ-123 PROJ-456 --type Blocks --perform-action",
            "toolCall": "jira-cli invoke links.add --perform-action --args '{\"inwardIssueKey\":\"PROJ-123\",\"outwardIssueKey\":\"PROJ-456\",\"linkType\":\"Blocks\",\"performAction\":true}'"
        },
        {
            "name": "instant-events-daemon",
            "command": "jira-cli daemon start && jira-cli events subscribe proj-watch --projects PROJ --interval-ms 5000 && jira-cli events stream --subscription proj-watch",
            "toolCall": "jira-cli hooks add on-comment --kind exec --subscription proj-watch --event-types comment.added --command ./handle-event.sh"
        }
    ])
}

fn absolutize_file_paths_in_args(args: &mut Value) {
    let Some(obj) = args.as_object_mut() else {
        return;
    };
    let resolve_str = |s: &str| -> String { resolve_path(Path::new(s)).to_string_lossy().to_string() };
    for key in ["filePath", "path"] {
        if let Some(Value::String(s)) = obj.get(key).cloned() {
            obj.insert(key.to_string(), Value::String(resolve_str(&s)));
        }
    }
    for key in ["filePaths", "attachments", "inlineImages"] {
        if let Some(val) = obj.get_mut(key) {
            match val {
                Value::String(s) => *s = resolve_str(s),
                Value::Array(arr) => {
                    for item in arr.iter_mut() {
                        match item {
                            Value::String(s) => *s = resolve_str(s),
                            Value::Object(m) => {
                                for pk in ["path", "filePath"] {
                                    if let Some(Value::String(s)) = m.get(pk).cloned() {
                                        m.insert(pk.to_string(), Value::String(resolve_str(&s)));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

async fn execute_tool(
    shared: &SharedOpts,
    tool: &str,
    mut args: Value,
    perform_action: bool,
) -> AppResult<Value> {
    absolutize_file_paths_in_args(&mut args);
    let config_path = shared.config_path();
    let cache_dir = shared.cache_dir_path();

    // Transparently accelerate through the running runtime daemon (warm TLS pool + single-flight)
    if shared.should_try_daemon() {
        let sock = shared.socket_path();
        if let Some(res) = try_daemon_invoke(
            &sock,
            &config_path,
            shared.profile.as_deref(),
            tool,
            &args,
            perform_action,
            shared.no_cache,
            &cache_dir,
            shared.cache_ttl_days,
        )
        .await?
        {
            return Ok(res);
        }
    }

    let config = load_config(&config_path)?;
    let profile = hydrate_profile_from_keychain(
        &config_path,
        &get_profile(&config, shared.profile.as_deref())?,
    )?;
    let profile_id = profile.id.clone().unwrap_or_else(|| "default".to_string());
    let client = JiraClient::new(profile)?;
    let cache = if shared.no_cache {
        None
    } else {
        Some(CacheStore::new(cache_dir, shared.cache_ttl_days, &profile_id))
    };
    invoke_tool(
        &client,
        tool,
        args,
        &InvokeOptions {
            perform_action,
            cache,
        },
    )
    .await
}

fn emit_envelope(shared: &SharedOpts, mut value: Value, label: &str) -> AppResult<()> {
    if value.pointer("/result/dryRun").and_then(Value::as_bool) == Some(true)
        && value.get("dryRun").is_none()
    {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("dryRun".into(), Value::Bool(true));
        }
    }
    shared.result_store().emit(&value, label)
}

fn parse_optional_json(raw: Option<&str>) -> AppResult<Option<Value>> {
    match raw {
        None => Ok(None),
        Some(s) if s.trim().is_empty() => Ok(None),
        Some(s) => Ok(Some(serde_json::from_str(s)?)),
    }
}

async fn handle_assign(shared: &SharedOpts, a: AssignArgs, label: &str) -> AppResult<()> {
    if a.resolve_only {
        let result = execute_tool(
            shared,
            "users.board",
            json!({
                "boardId": a.board,
                "projectKey": a.project,
                "issueKey": a.issue_key,
                "query": a.username,
                "maxResults": 10,
                "refreshCache": a.refresh_cache,
            }),
            false,
        )
        .await?;
        emit_envelope(
            shared,
            json!({ "ok": true, "tool": "jira_get_board_users", "mode": "resolve-only", "result": result }),
            &format!("{label}-resolve"),
        )
    } else {
        let result = execute_tool(
            shared,
            "issue.assign",
            json!({
                "issueKey": a.issue_key,
                "username": a.username,
                "boardId": a.board,
                "projectKey": a.project,
                "refreshCache": a.refresh_cache,
                "performAction": a.perform_action,
            }),
            a.perform_action,
        )
        .await?;
        emit_envelope(
            shared,
            json!({ "ok": true, "tool": "jira_assign_issue", "result": result }),
            label,
        )
    }
}

pub async fn run_cli() -> AppResult<()> {
    let cli = Cli::parse();
    if cli.version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let Some(cmd) = cli.command else {
        use clap::CommandFactory;
        Cli::command().print_help()?;
        println!();
        return Ok(());
    };
    let shared = cli.shared;

    match cmd {
        Commands::Profile { cmd } => handle_profile(&shared, cmd).await,
        Commands::Tools { cmd } => match cmd {
            ToolsCmd::List => emit_envelope(
                &shared,
                json!({ "ok": true, "tools": tool_definitions() }),
                "tools-list",
            ),
            ToolsCmd::Help { tool } => {
                let defs = tool_definitions();
                if let Some(t) = tool {
                    let resolved = resolve_tool_name(&t)?;
                    let selected = defs
                        .into_iter()
                        .find(|d| d.get("name").and_then(Value::as_str) == Some(resolved.as_str()));
                    emit_envelope(&shared, json!({ "ok": true, "tool": selected }), "tools-help")
                } else {
                    emit_envelope(&shared, json!({ "ok": true, "tools": defs }), "tools-help")
                }
            }
        },
        Commands::Easy => emit_envelope(
            &shared,
            json!({ "ok": true, "recipes": easy_recipes() }),
            "easy",
        ),
        Commands::Mine { max_results } => {
            let result = execute_tool(
                &shared,
                "search",
                json!({
                    "jql": "assignee = currentUser() AND resolution IS EMPTY ORDER BY priority DESC, updated DESC",
                    "maxResults": max_results,
                }),
                false,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_search", "result": result }),
                "mine",
            )
        }
        Commands::Search {
            jql,
            mine,
            reported,
            watched,
            open,
            project,
            status_category,
            order_by,
            max_results,
            fields,
        } => {
            let mut clauses = Vec::new();
            let user_jql = split_jql_order_by(jql.as_deref().unwrap_or(""));
            if !user_jql.where_clause.is_empty() {
                clauses.push(format!("({})", user_jql.where_clause));
            }
            if mine {
                clauses.push("assignee = currentUser()".to_string());
            }
            if reported {
                clauses.push("reporter = currentUser()".to_string());
            }
            if watched {
                clauses.push("issue in watchedIssues()".to_string());
            }
            if open {
                clauses.push("resolution IS EMPTY".to_string());
            }
            if let Some(p) = project {
                clauses.push(format!("project = {p}"));
            }
            if let Some(sc) = status_category {
                clauses.push(format!("statusCategory = \"{sc}\""));
            }
            let effective_order = if !user_jql.order_by.is_empty() {
                user_jql.order_by
            } else {
                order_by
            };
            let final_jql = if clauses.is_empty() {
                format!("ORDER BY {effective_order}")
            } else {
                format!("{} ORDER BY {effective_order}", clauses.join(" AND "))
            };
            let field_vec: Vec<String> = fields.as_deref().map(parse_csv).unwrap_or_default();
            let result = execute_tool(
                &shared,
                "search",
                json!({
                    "jql": final_jql,
                    "maxResults": max_results,
                    "fields": field_vec,
                }),
                false,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_search", "jql": final_jql, "result": result }),
                "search",
            )
        }
        Commands::Show {
            issue_key,
            fields,
            expand,
        } => {
            let result = execute_tool(
                &shared,
                "get_issue",
                json!({ "issueKey": issue_key, "fields": fields, "expand": expand }),
                false,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_get_issue", "result": result }),
                "show",
            )
        }
        Commands::Release { release_board } => {
            let result = execute_tool(
                &shared,
                "release.get",
                json!({ "releaseBoard": release_board }),
                false,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_get_release_board", "result": result }),
                "release",
            )
        }
        Commands::Create {
            project_key,
            summary,
            issue_type,
            description,
            description_file,
            assignee,
            priority,
            label,
            fields,
            perform_action,
        } => {
            let desc = read_text_arg(description.as_deref(), description_file.as_deref(), false)?;
            let extra_fields = parse_optional_json(fields.as_deref())?;
            let result = execute_tool(
                &shared,
                "jira_create_issue",
                json!({
                    "projectKey": project_key,
                    "summary": summary,
                    "issueType": issue_type,
                    "description": desc,
                    "assignee": assignee,
                    "priority": priority,
                    "labels": if label.is_empty() { Value::Null } else { json!(label) },
                    "fields": extra_fields,
                    "performAction": perform_action,
                }),
                perform_action,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_create_issue", "result": result }),
                "create",
            )
        }
        Commands::Assign(a) => handle_assign(&shared, a, "assign").await,
        Commands::Ticket { cmd } => match cmd {
            TicketCmd::Assign(a) => handle_assign(&shared, a, "ticket-assign").await,
        },
        Commands::Move {
            issue_key,
            transition,
            comment,
            fields,
            update,
            perform_action,
        } => {
            let result = execute_tool(
                &shared,
                "transitions.apply-by-name",
                json!({
                    "issueKey": issue_key,
                    "transition": transition,
                    "comment": comment,
                    "fields": parse_optional_json(fields.as_deref())?,
                    "update": parse_optional_json(update.as_deref())?,
                    "performAction": perform_action,
                }),
                perform_action,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_transition_issue_by_name", "result": result }),
                "move",
            )
        }
        Commands::Label {
            issue_key,
            add,
            remove,
            set,
            perform_action,
        } => {
            let result = execute_tool(
                &shared,
                "issue.labels",
                json!({
                    "issueKey": issue_key,
                    "add": add.as_deref().map(parse_csv).unwrap_or_default(),
                    "remove": remove.as_deref().map(parse_csv).unwrap_or_default(),
                    "set": set.as_deref().map(parse_csv),
                    "performAction": perform_action,
                }),
                perform_action,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_update_labels", "result": result }),
                "label",
            )
        }
        Commands::Comment {
            issue_key,
            body,
            body_file,
            stdin,
            attach,
            inline_image,
            inline_image_mode,
            perform_action,
        } => {
            let body_text = read_text_arg(body.as_deref(), body_file.as_deref(), stdin)?
                .unwrap_or_default();
            if body_text.trim().is_empty() {
                return Err(AppError::generic(
                    "Comment body is required. Use --body, --body-file, or --stdin.",
                ));
            }
            let result = execute_tool(
                &shared,
                "comments.add-with-attachments",
                json!({
                    "issueKey": issue_key,
                    "body": body_text,
                    "attachments": attach,
                    "inlineImages": inline_image,
                    "inlineImageMode": inline_image_mode,
                    "performAction": perform_action,
                }),
                perform_action,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_comment_with_attachments", "result": result }),
                "comment",
            )
        }
        Commands::Worklog {
            issue_key,
            time_spent,
            comment,
            started,
            perform_action,
        } => {
            let result = execute_tool(
                &shared,
                "worklogs.add",
                json!({
                    "issueKey": issue_key,
                    "timeSpent": time_spent,
                    "comment": comment,
                    "started": started,
                    "performAction": perform_action,
                }),
                perform_action,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_add_worklog", "result": result }),
                "worklog",
            )
        }
        Commands::Link {
            inward_issue_key,
            outward_issue_key,
            link_type,
            comment,
            perform_action,
        } => {
            let result = execute_tool(
                &shared,
                "links.add",
                json!({
                    "inwardIssueKey": inward_issue_key,
                    "outwardIssueKey": outward_issue_key,
                    "linkType": link_type,
                    "comment": comment,
                    "performAction": perform_action,
                }),
                perform_action,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_link_issues", "result": result }),
                "link",
            )
        }
        Commands::RemoteLink {
            issue_key,
            url,
            title,
            relationship,
            global_id,
            summary,
            application_type,
            application_name,
            perform_action,
        } => {
            let result = execute_tool(
                &shared,
                "remotelinks.add",
                json!({
                    "issueKey": issue_key,
                    "url": url,
                    "title": title,
                    "relationship": relationship,
                    "globalId": global_id,
                    "summary": summary,
                    "applicationType": application_type,
                    "applicationName": application_name,
                    "performAction": perform_action,
                }),
                perform_action,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_upsert_remote_link", "result": result }),
                "remote-link",
            )
        }
        Commands::Watch {
            issue_key,
            username,
            remove,
            perform_action,
        } => {
            let tool = if remove {
                "watchers.remove"
            } else {
                "watchers.add"
            };
            let canonical = if remove {
                "jira_remove_watcher"
            } else {
                "jira_add_watcher"
            };
            let result = execute_tool(
                &shared,
                tool,
                json!({ "issueKey": issue_key, "username": username, "performAction": perform_action }),
                perform_action,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": canonical, "result": result }),
                "watch",
            )
        }
        Commands::Vote {
            issue_key,
            remove,
            perform_action,
        } => {
            let tool = if remove { "votes.remove" } else { "votes.add" };
            let canonical = if remove {
                "jira_remove_vote"
            } else {
                "jira_add_vote"
            };
            let result = execute_tool(
                &shared,
                tool,
                json!({ "issueKey": issue_key, "performAction": perform_action }),
                perform_action,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": canonical, "result": result }),
                "vote",
            )
        }
        Commands::Users {
            board,
            project,
            issue,
            query,
            max_results,
            issue_sample_size,
            refresh_cache,
        } => {
            let result = execute_tool(
                &shared,
                "users.board",
                json!({
                    "boardId": board,
                    "projectKey": project,
                    "issueKey": issue,
                    "query": query,
                    "maxResults": max_results,
                    "issueSampleSize": issue_sample_size,
                    "refreshCache": refresh_cache,
                }),
                false,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_get_board_users", "result": result }),
                "users",
            )
        }
        Commands::Attach {
            issue_key,
            files,
            perform_action,
        } => {
            let result = execute_tool(
                &shared,
                "attachments.add",
                json!({ "issueKey": issue_key, "attachments": files, "performAction": perform_action }),
                perform_action,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_add_attachment", "result": result }),
                "attach",
            )
        }
        Commands::Boards {
            project,
            board_type,
            name,
            max_results,
        } => {
            let result = execute_tool(
                &shared,
                "boards.list",
                json!({
                    "projectKeyOrId": project,
                    "type": board_type,
                    "name": name,
                    "maxResults": max_results,
                }),
                false,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_list_boards", "result": result }),
                "boards",
            )
        }
        Commands::Sprints {
            board_id,
            state,
            max_results,
        } => {
            let result = execute_tool(
                &shared,
                "sprints.list",
                json!({ "boardId": board_id, "state": state, "maxResults": max_results }),
                false,
            )
            .await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": "jira_get_sprints", "result": result }),
                "sprints",
            )
        }
        Commands::Invoke {
            tool,
            args,
            args_file,
            stdin,
            perform_action,
        } => {
            let parsed_args = read_json_arg(args.as_deref(), args_file.as_deref(), stdin, json!({}))?;
            let resolved = resolve_tool_name(&tool)?;
            let result = execute_tool(&shared, &resolved, parsed_args, perform_action).await?;
            emit_envelope(
                &shared,
                json!({ "ok": true, "tool": resolved, "result": result }),
                &resolved,
            )
        }
        Commands::Batch {
            ops,
            ops_file,
            stdin,
            perform_action,
            concurrency,
            sequential,
        } => {
            let parsed = read_json_arg(ops.as_deref(), ops_file.as_deref(), stdin, json!([]))?;
            let op_list = parsed
                .as_array()
                .ok_or_else(|| AppError::generic("batch ops must be a JSON array"))?
                .clone();

            let has_mutations = op_list.iter().any(|op| {
                op.get("tool")
                    .and_then(Value::as_str)
                    .and_then(|t| resolve_tool_name(t).ok())
                    .is_some_and(|t| is_mutating_tool(&t))
            });
            let eff_concurrency = if sequential || has_mutations {
                1
            } else {
                concurrency.clamp(1, 16)
            };

            let shared_arc = Arc::new(shared.clone());
            let mut indexed_results: Vec<(usize, Value)> = stream::iter(op_list.into_iter().enumerate())
                .map(|(index, op)| {
                    let sh = Arc::clone(&shared_arc);
                    async move {
                        let raw_tool = op
                            .get("tool")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let args = op.get("args").cloned().unwrap_or_else(|| json!({}));
                        let arg_perform = args.get("performAction").and_then(Value::as_bool) == Some(true);
                        match resolve_tool_name(&raw_tool) {
                            Ok(resolved) => match execute_tool(&sh, &resolved, args, perform_action && arg_perform).await {
                                Ok(result) => {
                                    let mut entry = json!({
                                        "index": index,
                                        "ok": true,
                                        "tool": resolved,
                                        "result": result,
                                    });
                                    if entry.pointer("/result/dryRun").and_then(Value::as_bool) == Some(true) {
                                        entry["dryRun"] = Value::Bool(true);
                                    }
                                    (index, entry)
                                }
                                Err(err) => {
                                    let mut entry = json!({
                                        "index": index,
                                        "ok": false,
                                        "tool": resolved,
                                        "error": err.error_name(),
                                        "message": err.to_string(),
                                    });
                                    if let Some(d) = err.details() {
                                        entry["details"] = d.clone();
                                    }
                                    (index, entry)
                                }
                            },
                            Err(err) => (
                                index,
                                json!({
                                    "index": index,
                                    "ok": false,
                                    "tool": raw_tool,
                                    "error": err.error_name(),
                                    "message": err.to_string(),
                                }),
                            ),
                        }
                    }
                })
                .buffer_unordered(eff_concurrency)
                .collect()
                .await;

            indexed_results.sort_by_key(|(idx, _)| *idx);
            let results: Vec<Value> = indexed_results.into_iter().map(|(_, v)| v).collect();
            let all_ok = results
                .iter()
                .all(|r| r.get("ok").and_then(Value::as_bool) == Some(true));
            emit_envelope(
                &shared,
                json!({ "ok": all_ok, "results": results }),
                "batch",
            )
        }
        Commands::Tmp { cmd } => {
            let store = shared.result_store();
            match cmd {
                TmpCmd::List => emit_envelope(
                    &shared,
                    json!({ "ok": true, "files": store.list()? }),
                    "tmp-list",
                ),
                TmpCmd::Cat { file } => {
                    let (_, content) = store.read(&file)?;
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(content.as_bytes())?;
                    Ok(())
                }
                TmpCmd::Gc { older_than_hours } => {
                    let mut gc = store.gc(older_than_hours)?;
                    if let Some(obj) = gc.as_object_mut() {
                        obj.insert("ok".into(), Value::Bool(true));
                    }
                    emit_envelope(&shared, gc, "tmp-gc")
                }
            }
        }
        Commands::Daemon { cmd } => handle_daemon(&shared, cmd).await,
        Commands::Events { cmd } => handle_events(&shared, cmd).await,
        Commands::Hooks { cmd } => handle_hooks(&shared, cmd).await,
        Commands::Workflow { cmd } => handle_workflow(&shared, cmd).await,
    }
}

async fn handle_profile(shared: &SharedOpts, cmd: ProfileCmd) -> AppResult<()> {
    let config_path = shared.config_path();
    match cmd {
        ProfileCmd::Add {
            id,
            base_url,
            username,
            password,
            api_version,
            name,
            description,
            keyword,
            supplementary_characters,
            timeout_ms,
            default,
        } => {
            let mut config = load_config(&config_path)?;
            let existing_preflight = config.profiles.get(&id).and_then(|p| p.preflight.clone());
            let built = build_profile(BuildProfileInput {
                id: id.clone(),
                name,
                description,
                keywords: keyword,
                base_url,
                username,
                password,
                api_version: Some(api_version),
                timeout_ms,
                supplementary_characters,
                preflight: existing_preflight,
            })?;
            let (secured, keychain) = secure_profile_for_storage(&config_path, &id, &built)?;
            let redacted = redact_profile(&secured, Some(&id));
            config.profiles.insert(id.clone(), secured);
            if default || config.default_profile.is_none() {
                config.default_profile = Some(id);
            }
            save_config(&config_path, &config)?;
            if shared.should_try_daemon() {
                let _ = unix_request_json(&shared.socket_path(), Method::POST, "/v1/reload", None, 1_000).await;
            }
            emit_envelope(
                shared,
                json!({ "ok": true, "profile": redacted, "keychain": keychain }),
                "profile-add",
            )
        }
        ProfileCmd::List => {
            let config = load_config(&config_path)?;
            let profiles: Vec<Value> = list_profiles(&config)
                .into_iter()
                .map(|(id, p)| {
                    let mut val = redact_profile(&p, Some(&id));
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert(
                            "isDefault".into(),
                            Value::Bool(config.default_profile.as_deref() == Some(id.as_str())),
                        );
                    }
                    val
                })
                .collect();
            emit_envelope(
                shared,
                json!({ "ok": true, "defaultProfile": config.default_profile, "profiles": profiles }),
                "profile-list",
            )
        }
        ProfileCmd::Show { id } => {
            let config = load_config(&config_path)?;
            let p = get_profile(&config, id.as_deref().or(shared.profile.as_deref()))?;
            let pid = p.id.clone();
            emit_envelope(
                shared,
                json!({ "ok": true, "profile": redact_profile(&p, pid.as_deref()) }),
                "profile-show",
            )
        }
        ProfileCmd::Use { id } => {
            let mut config = load_config(&config_path)?;
            get_profile(&config, Some(&id))?;
            config.default_profile = Some(id.clone());
            save_config(&config_path, &config)?;
            emit_envelope(
                shared,
                json!({ "ok": true, "defaultProfile": id }),
                "profile-use",
            )
        }
        ProfileCmd::Remove { id, keep_secret } => {
            let mut config = load_config(&config_path)?;
            get_profile(&config, Some(&id))?;
            let existing = config.profiles.get(&id).cloned();
            let keychain = if keep_secret {
                json!({ "removed": false, "reason": "kept" })
            } else {
                remove_profile_from_keychain(&config_path, &id, existing.as_ref())?
            };
            config.profiles.remove(&id);
            if config.default_profile.as_deref() == Some(id.as_str()) {
                config.default_profile = config.profiles.keys().next().cloned();
            }
            save_config(&config_path, &config)?;
            emit_envelope(
                shared,
                json!({ "ok": true, "removed": id, "keychain": keychain, "defaultProfile": config.default_profile }),
                "profile-remove",
            )
        }
        ProfileCmd::Test { id } => {
            let config = load_config(&config_path)?;
            let selected = hydrate_profile_from_keychain(
                &config_path,
                &get_profile(&config, id.as_deref().or(shared.profile.as_deref()))?,
            )?;
            let pid = selected.id.clone().unwrap_or_default();
            let base_url = selected.base_url.clone();
            let client = JiraClient::new(selected)?;
            let user = client.get_current_user().await?;
            emit_envelope(
                shared,
                json!({
                    "ok": true,
                    "profile": pid,
                    "baseUrl": base_url,
                    "user": {
                        "name": user.get("name").cloned().unwrap_or(Value::Null),
                        "displayName": user.get("displayName").cloned().unwrap_or(Value::Null),
                        "emailAddress": user.get("emailAddress").cloned().unwrap_or(Value::Null),
                    }
                }),
                "profile-test",
            )
        }
        ProfileCmd::Preflight {
            id,
            command,
            expect_exit,
            needs_user_exit,
            cooldown_ms,
            timeout_ms,
            clear,
        } => {
            let mut config = load_config(&config_path)?;
            get_profile(&config, Some(&id))?;
            let profile = config.profiles.get_mut(&id).unwrap();
            if clear {
                profile.preflight = None;
            } else {
                if command.is_empty() {
                    return Err(AppError::generic(
                        "Provide --cmd <executable> [args...] or --clear",
                    ));
                }
                profile.preflight = Some(PreflightConfig {
                    command,
                    expect_exit,
                    needs_user_exit,
                    cooldown_ms,
                    timeout_ms,
                });
            }
            let redacted = redact_profile(profile, Some(&id));
            save_config(&config_path, &config)?;
            if shared.should_try_daemon() {
                let _ = unix_request_json(&shared.socket_path(), Method::POST, "/v1/reload", None, 1_000).await;
            }
            emit_envelope(
                shared,
                json!({ "ok": true, "profile": redacted }),
                "profile-preflight",
            )
        }
    }
}

async fn handle_daemon(shared: &SharedOpts, cmd: DaemonCmd) -> AppResult<()> {
    let sock = shared.socket_path();
    let config_path = shared.config_path();
    let cache_dir = shared.cache_dir_path();

    match cmd {
        DaemonCmd::Start {
            foreground,
            http,
            http_token,
        } => {
            if foreground {
                return run_daemon(DaemonOptions {
                    config_path,
                    cache_dir,
                    socket_path: sock,
                    http_addr: http,
                    http_token,
                })
                .await;
            }
            // Check if already running
            if let Ok(health) = ping_socket(&sock).await {
                return emit_envelope(
                    shared,
                    json!({ "ok": true, "alreadyRunning": true, "health": health }),
                    "daemon-start",
                );
            }
            let exe = std::env::current_exe()?;
            std::fs::create_dir_all(&cache_dir)?;
            let log_file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(cache_dir.join("daemon.log"))?;
            let log_err = log_file.try_clone()?;

            let mut spawn = std::process::Command::new(exe);
            spawn
                .arg("--config")
                .arg(&config_path)
                .arg("--cache-dir")
                .arg(&cache_dir)
                .arg("--daemon-socket")
                .arg(&sock)
                .arg("daemon")
                .arg("start")
                .arg("--foreground");
            if let Some(ref h) = http {
                spawn.arg("--http").arg(h);
            }
            if let Some(ref tok) = http_token {
                spawn.arg("--http-token").arg(tok);
            }
            spawn
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::from(log_file))
                .stderr(std::process::Stdio::from(log_err));

            let child = spawn.spawn()?;
            // Wait up to 3s for Unix socket to come up
            for _ in 0..60 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                if let Ok(health) = ping_socket(&sock).await {
                    return emit_envelope(
                        shared,
                        json!({ "ok": true, "started": true, "pid": child.id(), "health": health }),
                        "daemon-start",
                    );
                }
            }
            Err(AppError::cli_code(
                format!(
                    "Daemon process {} did not become ready at {}",
                    child.id(),
                    sock.display()
                ),
                "DAEMON_START_TIMEOUT",
            ))
        }
        DaemonCmd::Stop => {
            let res = unix_request_json(&sock, Method::POST, "/v1/shutdown", None, 3_000).await?;
            emit_envelope(shared, res, "daemon-stop")
        }
        DaemonCmd::Status => {
            let res = unix_request_json(&sock, Method::GET, "/v1/status", None, 3_000).await?;
            emit_envelope(shared, res, "daemon-status")
        }
        DaemonCmd::Health | DaemonCmd::Ping => {
            let res = ping_socket(&sock).await?;
            emit_envelope(shared, res, "daemon-health")
        }
        DaemonCmd::Poke => {
            let res = unix_request_json(&sock, Method::POST, "/v1/poke", None, 3_000).await?;
            emit_envelope(shared, res, "daemon-poke")
        }
        DaemonCmd::Reload => {
            let res = unix_request_json(&sock, Method::POST, "/v1/reload", None, 3_000).await?;
            emit_envelope(shared, res, "daemon-reload")
        }
    }
}

async fn handle_events(shared: &SharedOpts, cmd: EventsCmd) -> AppResult<()> {
    let sock = shared.socket_path();
    let config_path = shared.config_path();

    match cmd {
        EventsCmd::Subscribe {
            id,
            projects,
            keys,
            jql,
            extra_fields,
            event_types,
            filter_json,
            interval_ms,
            sweep_ms,
            emit_initial,
            disabled,
        } => {
            let config = load_config(&config_path)?;
            let profile_id = get_profile(&config, shared.profile.as_deref())?
                .id
                .unwrap_or_else(|| "default".to_string());
            let mut filter: EventFilter = match filter_json {
                Some(ref raw) => serde_json::from_str(raw)?,
                None => EventFilter::default(),
            };
            if let Some(ref et) = event_types {
                filter.event_types = parse_csv(et);
            }
            let sub = Subscription {
                id,
                profile: profile_id,
                projects: projects.as_deref().map(parse_csv).unwrap_or_default(),
                keys: keys.as_deref().map(parse_csv).unwrap_or_default(),
                jql,
                extra_fields: extra_fields.as_deref().map(parse_csv).unwrap_or_default(),
                filter,
                interval_ms,
                sweep_interval_ms: sweep_ms,
                emit_initial,
                enabled: !disabled,
                created_at: String::new(),
                updated_at: String::new(),
            };
            let res = unix_request_json(
                &sock,
                Method::POST,
                "/v1/subscriptions",
                Some(serde_json::to_value(&sub)?),
                5_000,
            )
            .await?;
            emit_envelope(shared, res, "events-subscribe")
        }
        EventsCmd::Unsubscribe { id } => {
            let uri = format!("/v1/subscriptions/{}", crate::client::urlencoding(&id));
            let res = unix_request_json(&sock, Method::DELETE, &uri, None, 5_000).await?;
            emit_envelope(shared, res, "events-unsubscribe")
        }
        EventsCmd::Subscriptions => {
            let res = unix_request_json(&sock, Method::GET, "/v1/subscriptions", None, 5_000).await?;
            emit_envelope(shared, res, "events-subscriptions")
        }
        EventsCmd::Poll {
            after_seq,
            consumer,
            subscription,
            issue,
            since,
            event_types,
            limit,
            auto_ack,
        } => {
            let mut pairs: Vec<(String, String)> = Vec::new();
            if let Some(s) = after_seq {
                pairs.push(("afterSeq".into(), s.to_string()));
            }
            if let Some(c) = consumer {
                pairs.push(("consumer".into(), c));
            }
            if let Some(sub) = subscription {
                pairs.push(("subscription".into(), sub));
            }
            if let Some(ref p) = shared.profile {
                pairs.push(("profile".into(), p.clone()));
            }
            if let Some(ik) = issue {
                pairs.push(("issueKey".into(), ik));
            }
            if let Some(sn) = since {
                pairs.push(("since".into(), sn));
            }
            if let Some(et) = event_types {
                pairs.push(("eventTypes".into(), et));
            }
            pairs.push(("limit".into(), limit.to_string()));
            if auto_ack {
                pairs.push(("autoAck".into(), "true".into()));
            }
            let qs = build_query_string(&pairs);
            let res =
                unix_request_json(&sock, Method::GET, &format!("/v1/events?{qs}"), None, 10_000)
                    .await?;
            emit_envelope(shared, res, "events-poll")
        }
        EventsCmd::Ack { consumer, seq } => {
            let res = unix_request_json(
                &sock,
                Method::POST,
                "/v1/events/ack",
                Some(json!({ "consumer": consumer, "seq": seq })),
                5_000,
            )
            .await?;
            emit_envelope(shared, res, "events-ack")
        }
        EventsCmd::Stream {
            after_seq,
            consumer,
            subscription,
            issue,
            event_types,
            max_events,
            timeout_secs,
        } => {
            let mut pairs: Vec<(String, String)> = vec![("format".into(), "ndjson".into())];
            if let Some(s) = after_seq {
                pairs.push(("afterSeq".into(), s.to_string()));
            }
            if let Some(c) = consumer {
                pairs.push(("consumer".into(), c));
            }
            if let Some(sub) = subscription {
                pairs.push(("subscription".into(), sub));
            }
            if let Some(ref p) = shared.profile {
                pairs.push(("profile".into(), p.clone()));
            }
            if let Some(ik) = issue {
                pairs.push(("issueKey".into(), ik));
            }
            if let Some(et) = event_types {
                pairs.push(("eventTypes".into(), et));
            }
            let qs = build_query_string(&pairs);
            stream_ndjson_to_stdout(&sock, &qs, max_events, timeout_secs).await?;
            Ok(())
        }
        EventsCmd::Changed {
            projects,
            also,
            since,
            max_stale_ms,
        } => {
            let body = json!({
                "profile": shared.profile,
                "projects": projects.as_deref().map(parse_csv).unwrap_or_default(),
                "also": also.as_deref().map(parse_csv).unwrap_or_default(),
                "since": since,
                "maxStaleMs": max_stale_ms,
            });
            let res = unix_request_json(
                &sock,
                Method::POST,
                "/v1/events/changed",
                Some(body),
                5_000,
            )
            .await?;
            emit_envelope(shared, res, "events-changed")
        }
        EventsCmd::Snapshots { keys, max_stale_ms } => {
            let body = json!({
                "profile": shared.profile,
                "keys": keys,
                "maxStaleMs": max_stale_ms,
            });
            let res = unix_request_json(
                &sock,
                Method::POST,
                "/v1/events/snapshots",
                Some(body),
                5_000,
            )
            .await?;
            emit_envelope(shared, res, "events-snapshots")
        }
    }
}

async fn handle_hooks(shared: &SharedOpts, cmd: HooksCmd) -> AppResult<()> {
    let sock = shared.socket_path();
    match cmd {
        HooksCmd::Add {
            id,
            kind,
            subscription,
            command,
            cwd,
            url,
            method,
            headers,
            secret,
            static_body,
            path,
            filter_json,
            event_types,
            debounce_ms,
            max_batch,
            timeout_ms,
            max_retries,
            disabled,
        } => {
            let mut filter: EventFilter = match filter_json {
                Some(ref raw) => serde_json::from_str(raw)?,
                None => EventFilter::default(),
            };
            if let Some(ref et) = event_types {
                filter.event_types = parse_csv(et);
            }
            let config = match kind.as_str() {
                "exec" => {
                    if command.is_empty() {
                        return Err(AppError::generic("--command is required for kind=exec"));
                    }
                    let mut cfg = Map::new();
                    cfg.insert("command".into(), json!(command));
                    if let Some(c) = cwd {
                        cfg.insert("cwd".into(), Value::String(c));
                    }
                    Value::Object(cfg)
                }
                "http" => {
                    let Some(u) = url else {
                        return Err(AppError::generic("--url is required for kind=http"));
                    };
                    let mut hdrs = Map::new();
                    for h in headers {
                        if let Some((k, v)) = h.split_once(':') {
                            hdrs.insert(k.trim().to_string(), Value::String(v.trim().to_string()));
                        }
                    }
                    let mut cfg = Map::new();
                    cfg.insert("url".into(), Value::String(u));
                    cfg.insert("method".into(), Value::String(method));
                    if !hdrs.is_empty() {
                        cfg.insert("headers".into(), Value::Object(hdrs));
                    }
                    if let Some(s) = secret {
                        cfg.insert("secret".into(), Value::String(s));
                    }
                    if let Some(sb) = parse_optional_json(static_body.as_deref())? {
                        cfg.insert("staticBody".into(), sb);
                    }
                    Value::Object(cfg)
                }
                "jsonl" => {
                    let Some(p) = path else {
                        return Err(AppError::generic("--path is required for kind=jsonl"));
                    };
                    let abs = resolve_path(Path::new(&p)).to_string_lossy().to_string();
                    json!({ "path": abs })
                }
                other => {
                    return Err(AppError::generic(format!(
                        "Unsupported hook kind '{other}'. Use exec, http, or jsonl."
                    )));
                }
            };
            let sink = Sink {
                id,
                subscription_id: subscription,
                kind,
                config,
                filter,
                debounce_ms,
                max_batch,
                timeout_ms,
                max_retries,
                enabled: !disabled,
                consecutive_failures: 0,
                last_error: None,
                last_delivered_seq: 0,
                last_delivered_at: None,
                created_at: String::new(),
                updated_at: String::new(),
            };
            let res = unix_request_json(
                &sock,
                Method::POST,
                "/v1/hooks",
                Some(serde_json::to_value(&sink)?),
                5_000,
            )
            .await?;
            emit_envelope(shared, res, "hooks-add")
        }
        HooksCmd::List => {
            let res = unix_request_json(&sock, Method::GET, "/v1/hooks", None, 5_000).await?;
            emit_envelope(shared, res, "hooks-list")
        }
        HooksCmd::Remove { id } => {
            let uri = format!("/v1/hooks/{}", crate::client::urlencoding(&id));
            let res = unix_request_json(&sock, Method::DELETE, &uri, None, 5_000).await?;
            emit_envelope(shared, res, "hooks-remove")
        }
        HooksCmd::Test { id } => {
            let uri = format!("/v1/hooks/{}/test", crate::client::urlencoding(&id));
            let res = unix_request_json(&sock, Method::POST, &uri, None, 20_000).await?;
            emit_envelope(shared, res, "hooks-test")
        }
        HooksCmd::Replay {
            id,
            after_seq,
            limit,
        } => {
            let uri = format!("/v1/hooks/{}/replay", crate::client::urlencoding(&id));
            let res = unix_request_json(
                &sock,
                Method::POST,
                &uri,
                Some(json!({ "afterSeq": after_seq, "limit": limit })),
                30_000,
            )
            .await?;
            emit_envelope(shared, res, "hooks-replay")
        }
    }
}

async fn handle_workflow(shared: &SharedOpts, cmd: WorkflowCmd) -> AppResult<()> {
    let sock = shared.socket_path();
    match cmd {
        WorkflowCmd::Apply { file, stdin } => {
            let raw = read_json_arg(None, file.as_deref(), stdin, json!({}))?;
            let manifest: WorkflowManifest = serde_json::from_value(raw)
                .map_err(|e| AppError::generic(format!("Invalid workflow manifest: {e}")))?;
            let res = unix_request_json(
                &sock,
                Method::POST,
                "/v1/workflow/apply",
                Some(serde_json::to_value(&manifest)?),
                10_000,
            )
            .await?;
            emit_envelope(shared, res, "workflow-apply")
        }
        WorkflowCmd::Export => {
            let res =
                unix_request_json(&sock, Method::GET, "/v1/workflow/export", None, 5_000).await?;
            emit_envelope(shared, res, "workflow-export")
        }
    }
}

fn build_query_string(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                crate::client::urlencoding(k),
                crate::client::urlencoding(v)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}
