# Runtime service and live events

The `jira-cli` runtime daemon keeps persistent Jira connections warm, deduplicates concurrent reads across callers, and turns Jira Server 7.x into a near-real-time event stream without server admin webhooks. Consumers and coding agents can build custom workflows on top of it using subscriptions, live streams, push hooks, or declarative manifests.

## Start the daemon

Run `daemon start` once to launch the background service on a private Unix domain socket (`~/.cache/jira-cli/daemon.sock`, mode `0600`):

```sh
jira-cli daemon start
jira-cli daemon status
```

Use `--foreground` when running under `launchd` or `systemd`. Add `--http 127.0.0.1:4789` to expose the same control plane and Server-Sent Events (SSE) over loopback HTTP with an auto-generated bearer token saved in `~/.cache/jira-cli/daemon.token` (mode `0600`).

Once the daemon is running, normal CLI commands (`show`, `search`, `release`, `invoke`, `comment`) use it automatically to reuse keep-alive TLS connections and coalesce identical concurrent reads. Pass `--direct` to bypass the daemon for one call. If the daemon is stopped, CLI commands fall back to direct HTTP without failing.

## Subscribe to Jira changes

Subscriptions tell the daemon which projects, explicit keys, or JQL scopes to track. Overlapping subscriptions share one lightweight watermark probe per profile (`fields=updated`) and hydrate full fields, comments, and changelogs only for issues that actually moved.

```sh
jira-cli events subscribe team-watch \
  --projects PROJ,OPS \
  --keys EXT-42 \
  --extra-fields customfield_10004 \
  --interval-ms 5000 \
  --sweep-ms 180000
```

Event types stored in the durable SQLite WAL journal (`~/.cache/jira-cli/daemon.sqlite`) carry a strictly increasing `seq` and a deterministic `dedupeKey`:

- `issue.discovered`: a new issue appeared after baseline hydration (or on baseline with `--emit-initial`)
- `issue.status_changed`: workflow status changed (changelog or snapshot diff)
- `issue.assignee_changed`: assignee changed, with display names and account ids
- `issue.field_changed`: other field changed (Fix Version, Sprint, labels, summary, description, Attachment, Link)
- `comment.added`, `comment.updated`, `comment.deleted`: comment changes, including `decodedBody` for entity-encoded emoji and silent comment deletions caught on sweep
- `issue.missing`: a watched key returned 404 or moved to another key after single-issue verification
- `daemon.health_changed`: profile health transitioned to or from `needs-user`, `offline`, `auth-error`, `rate-limited`, or `degraded`

Filter events at the subscription or hook level with `--event-types <csv>` or `--filter-json`:

```json
{
  "eventTypes": ["comment.added", "issue.status_changed"],
  "notActor": "alice",
  "notBodyPrefix": "🤖",
  "mention": "[~alice]"
}
```

Supported filter fields: `eventTypes`, `projects`, `keys`, `fields`, `actor`, `notActor`, `notBodyPrefix`, `toStatus`, `fromStatus`, and `mention`.

## Consume events: stream, push, or pull

Pick the delivery mode that fits your consumer.

### 1. Live NDJSON or SSE stream

Stream events as soon as the daemon detects them, replaying missed events from `--after-seq` or a named `--consumer` cursor first:

```sh
jira-cli events stream --subscription team-watch --after-seq 0
```

HTTP clients can connect to `GET /v1/events/stream?subscription=team-watch&afterSeq=0` with `Authorization: Bearer <token>` to receive `text/event-stream` SSE frames (`id`, `event`, `data`).

### 2. Push hooks (`exec`, `http`, `jsonl`)

Attach one or more hooks to push debounced event batches directly into scripts, local daemons, webhooks, or files:

```sh
# Run a script with the JSON event batch on stdin
jira-cli hooks add notify-script \
  --kind exec \
  --subscription team-watch \
  --event-types comment.added,issue.status_changed \
  --debounce-ms 500 \
  --command ./on-jira-event.sh

# POST a signed webhook (adds X-Jira-Cli-Signature: sha256=...)
jira-cli hooks add local-bridge \
  --kind http \
  --subscription team-watch \
  --url http://127.0.0.1:8080/jira-events \
  --secret "$HOOK_SECRET"

# Append NDJSON lines for file watchers
jira-cli hooks add audit-log \
  --kind jsonl \
  --subscription team-watch \
  --path ./jira-events.jsonl
```

Verify and recover hooks with `jira-cli hooks list`, `jira-cli hooks test <id>`, and `jira-cli hooks replay <id> --after-seq <n>`. Each hook runs in isolation with retries, so a failing hook records `consecutiveFailures` and `lastError` without blocking other hooks.

### 3. Fast local pull and warm snapshots

Stateless scripts and adapters can read the daemon's local SQLite state in milliseconds:

```sh
# Pull new events for a named consumer and advance its cursor
jira-cli events poll --consumer my-bot --subscription team-watch --auto-ack

# Ask which issues changed since an ISO timestamp (includes `fresh: true|false`)
jira-cli events changed --projects PROJ --since 2026-12-22T06:00:00Z

# Read warm hydrated raw Jira snapshots (fields + comments + changelog)
jira-cli events snapshots PROJ-101 PROJ-102
```

When `changed` or `snapshots` reports `fresh: false`, consumers can fall back to direct Jira reads.

## Declarative workflow manifests

Define subscriptions and hooks together in a JSON file and apply them idempotently without modifying `jira-cli`:

```json
{
  "version": 1,
  "subscriptions": [
    {
      "id": "team-watch",
      "profile": "work",
      "projects": ["PROJ"],
      "intervalMs": 5000
    }
  ],
  "hooks": [
    {
      "id": "notify",
      "subscriptionId": "team-watch",
      "kind": "exec",
      "config": { "command": ["./on-jira-event.sh"] },
      "debounceMs": 500
    }
  ]
}
```

```sh
jira-cli workflow apply -f workflow.json
jira-cli workflow export
```

## Connectivity preflight gates (VPN or proxy)

For corporate Jira servers behind a VPN, attach a neutral preflight command to a profile. The daemon runs it before polling (cached for `--cooldown-ms`) and pauses cleanly without network timeouts when the VPN is down:

```sh
jira-cli profile preflight work \
  --cmd my-vpn-cli status \
  --expect-exit 0 \
  --needs-user-exit 21 \
  --cooldown-ms 30000
```

Clear it later with `jira-cli profile preflight work --clear`.

## IPC and HTTP endpoints

Both the Unix domain socket and the optional loopback HTTP server expose the same JSON API:

| Method | Path | Purpose |
| --- | --- | --- |
| `GET` | `/v1/health` | Daemon liveness, PID, and per-profile health |
| `GET` | `/v1/status` | Full stats, profiles, subscriptions, and hooks |
| `POST` | `/v1/invoke` | Run any Jira tool through the warm client pool and single-flight coalescer |
| `GET`, `POST` | `/v1/subscriptions` | List or upsert subscriptions |
| `DELETE` | `/v1/subscriptions/{id}` | Remove a subscription |
| `GET`, `POST` | `/v1/hooks` | List or upsert hooks |
| `DELETE` | `/v1/hooks/{id}` | Remove a hook |
| `POST` | `/v1/hooks/{id}/test` | Send a synthetic test event to one hook |
| `POST` | `/v1/hooks/{id}/replay` | Replay stored events to one hook |
| `GET` | `/v1/events` | Poll stored events with cursor and filter parameters |
| `GET` | `/v1/events/stream` | Live SSE (`format=sse`) or NDJSON (`format=ndjson`) event stream |
| `POST` | `/v1/events/changed` | Query warm changed issue keys since an ISO timestamp |
| `POST` | `/v1/events/snapshots` | Read warm hydrated issue snapshots |
| `POST` | `/v1/events/ack` | Advance a named consumer cursor |
| `POST` | `/v1/workflow/apply` | Idempotently apply a workflow manifest |
| `GET` | `/v1/workflow/export` | Export current subscriptions and hooks |
| `POST` | `/v1/poke` | Trigger an immediate poll pass |
| `POST` | `/v1/reload` | Reload profile config and credentials |
| `POST` | `/v1/shutdown` | Stop the daemon cleanly |
