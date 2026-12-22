---
name: jira-cli
description: >
  Use the local Rust `jira-cli` binary and runtime service for self-hosted Jira
  Server 7.x work items, release boards, and near-real-time event workflows.
  Activate when the user mentions Jira, tickets, issues, bugs, stories, epics,
  JQL, transitions, sprint overview, release boards, watching tickets for
  changes, or building custom Jira listeners, hooks, or event-driven workflows.
---

# Jira CLI

Use `jira-cli` directly for self-hosted Jira Server 7.x reads, writes, release boards, and event-driven workflows. It is a native Rust binary that runs in milliseconds and optionally connects to its persistent runtime daemon (`jira-cli daemon`) for warm TLS pooling, single-flight read deduplication, and near-real-time Jira v7 events.

## Bootstrap

Check setup only when needed:

```bash
jira-cli --version
jira-cli profile list
jira-cli profile test
jira-cli daemon health   # optional: check if runtime daemon is active
```

If no profile exists, add one with `jira-cli profile add <id> --base-url ... --username ... --password ... --default`. Add `--supplementary-characters entities` when the Jira Server database cannot store 4-byte UTF-8 emoji.

## Command policy

- Prefer quick commands for daily work: `mine`, `search`, `show`, `release`, `create`, `assign`, `move`, `label`, `comment`, `attach`, `worklog`, `link`, `remote-link`, `watch`, `vote`, `boards`, `sprints`.
- Use `jira-cli invoke <tool> --args '<json>'` when a low-level tool fits better, and `jira-cli batch --ops '<json-array>'` for parallel reads (reads run concurrently up to `--concurrency 6` while preserving index order).
- Use `jira_get` for uncommon read endpoints and `jira_request` for uncommon writes only when no named tool fits.
- Pass `--profile <id>` when multiple Jira profiles exist, and `--args-file` / `--body-file` for large inputs.
- Pass `--direct` to bypass the runtime daemon for a single command when debugging direct Jira behavior.
- Writes dry-run by default and return `"dryRun": true`. Pass `--perform-action` (plus `"performAction": true` inside `--args` for `invoke`/`batch`) only when the user requested the mutation.
- Comment, transition, worklog, and link comments on profiles with `supplementaryCharacters: "entities"` automatically encode characters above U+FFFF as numeric entities (`&#129302;`). Comment and worklog reads preserve stored text in `body`/`comment` and add `decodedBody`/`decodedComment` outside `{code}` and `{noformat}` blocks.

## Daily commands

```bash
jira-cli easy
jira-cli mine --max-results 20
jira-cli search --mine --open --max-results 20
jira-cli search --reported --order-by "priority DESC"
jira-cli show PROJ-123 --fields summary,status,comment,issuelinks
jira-cli release https://jira.example.com/projects/PROJ/versions/12345
jira-cli create PROJ "Fix login edge case" --issue-type Bug --description "Steps..." --perform-action
jira-cli assign PROJ-123 me --perform-action
jira-cli users --board 130 --query khang
jira-cli ticket assign PROJ-123 "Khang Le" --board 130 --resolve-only
jira-cli move PROJ-123 "Done" --comment "Fixed." --perform-action
jira-cli label PROJ-123 --add agent-reviewed --perform-action
jira-cli comment PROJ-123 --body "Done." --attach notes.txt --inline-image screenshot.png --perform-action
jira-cli worklog PROJ-123 30m --comment "Investigated logs" --perform-action
jira-cli link PROJ-123 PROJ-456 --type Blocks --perform-action
jira-cli remote-link PROJ-123 "https://ci.example/build/1" "CI build" --perform-action
jira-cli watch PROJ-123 --perform-action
jira-cli vote PROJ-123 --perform-action
jira-cli attach PROJ-123 screenshot.png notes.txt --perform-action
jira-cli boards --project PROJ
jira-cli sprints 42 --state active
```

## Advanced: build custom workflows and instant listeners on jira-cli

When a user or agent needs continuous Jira monitoring, fast multi-consumer fan-out, automated triggers, or custom workflows on Jira Server 7.x (without server-side admin webhooks and without modifying `jira-cli`), build on the runtime daemon:

### 1. Start the runtime service

```bash
jira-cli daemon start                                 # Unix socket (~/.cache/jira-cli/daemon.sock)
jira-cli daemon start --http 127.0.0.1:4789           # Optional loopback HTTP/SSE with bearer token
jira-cli daemon status                                # Stats, profile health, subscriptions, hooks
jira-cli daemon poke                                  # Force an immediate poll pass
```

### 2. Configure neutral connectivity preflight (for VPN/corporate Jira)

Attach a preflight check so the daemon pauses cleanly when VPN is down instead of timing out:

```bash
jira-cli profile preflight work \
  --cmd my-vpn status \
  --expect-exit 0 \
  --needs-user-exit 21 \
  --cooldown-ms 30000
```

### 3. Subscribe to projects, keys, or JQL scopes

Multiple consumers share one fast watermark probe per profile (`fields=updated`) and hydrate full comments and changelogs only for changed issues:

```bash
jira-cli events subscribe sprint-watch \
  --projects PROJ,OPS \
  --keys EXT-42 \
  --extra-fields customfield_10004 \
  --interval-ms 5000 \
  --sweep-ms 180000 \
  --filter-json '{"notActor":"bot.user","notBodyPrefix":"🤖"}'
```

Event types emitted with monotonic `seq` and idempotent `dedupeKey`:
`issue.discovered`, `issue.status_changed`, `issue.assignee_changed`, `issue.field_changed`, `comment.added`, `comment.updated`, `comment.deleted`, `issue.missing`, `daemon.health_changed`.

### 4. Choose the delivery mode that fits the workflow

- **Push to any script or local daemon (`exec` hook):**
  ```bash
  jira-cli hooks add on-qc-reply \
    --kind exec \
    --subscription sprint-watch \
    --event-types comment.added,issue.status_changed \
    --debounce-ms 500 \
    --command ./handle-jira-batch.sh
  ```
  The command receives `{"sinkId","subscriptionId","count","lastSeq","issueKeys","events":[...]}` on stdin and `JIRA_CLI_SINK_ID`, `JIRA_CLI_EVENT_COUNT`, `JIRA_CLI_LAST_SEQ`, `JIRA_CLI_ISSUE_KEYS` in env.
- **Push to an HTTP webhook or local service (`http` hook):**
  ```bash
  jira-cli hooks add trigger-service \
    --kind http \
    --subscription sprint-watch \
    --url http://127.0.0.1:8080/events \
    --header "Authorization: Bearer $TOKEN" \
    --secret "$HMAC_SECRET"
  ```
  Use `--static-body '{"source":"jira"}'` when the target endpoint expects a fixed trigger payload.
- **Append to a file for file-watcher tools (`jsonl` hook):**
  ```bash
  jira-cli hooks add log-stream --kind jsonl --subscription sprint-watch --path ./jira-events.jsonl
  ```
- **Live NDJSON or SSE stream (`events stream`):**
  ```bash
  jira-cli events stream --subscription sprint-watch --after-seq 0
  jira-cli events stream --subscription sprint-watch --max-events 1 --timeout-secs 60
  ```
  HTTP clients can stream SSE from `GET /v1/events/stream?subscription=sprint-watch&afterSeq=0` with `Authorization: Bearer <token>`.
- **Stateless fast local pull with durable cursor (`events poll` + `ack`):**
  ```bash
  jira-cli events poll --consumer triage-bot --subscription sprint-watch --auto-ack
  jira-cli events ack triage-bot 42
  ```
- **Instant warm reads for adapters and dashboards (`events changed` + `snapshots`):**
  ```bash
  jira-cli events changed --projects PROJ --since 2026-12-22T06:00:00Z
  jira-cli events snapshots PROJ-101 PROJ-102
  ```
  Check `"fresh": true` in the reply; fall back to direct `jira_get` when `fresh` is `false`.

### 5. Ship repeatable workflows as declarative manifests

Apply a complete multi-subscription + multi-hook setup in one idempotent command:

```bash
jira-cli workflow apply -f jira-workflow.json
jira-cli workflow export
jira-cli hooks test <hook-id>
jira-cli hooks replay <hook-id> --after-seq 0
```

## JQL guardrails

- `statusCategory` accepts only `"To Do"`, `"In Progress"`, and `"Done"`.
- `type` / `issuetype` is for issue types (`Bug`, `Task`, `Story`, `Epic`). Never use `type = "To Do"`.
- Quote values containing spaces. Trailing `ORDER BY` in JQL overrides `--order-by`.

## Output and large payloads

Every command prints JSON on stdout (exit 0) or a structured JSON error on stderr (exit 1). Payloads larger than `--inline-max-bytes` (default 12000) offload to a temp file; inspect them with `jira-cli tmp cat <file>` or pass `--result-mode inline`.
