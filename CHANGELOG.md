# Changelog

## Unreleased

## 0.3.0

- Rewrite `jira-cli` in Rust (`Cargo.toml`, `src/`) for sub-10ms startup, native TLS connection pooling (`rustls` with OS native root certificates), parallel `batch` read execution (`--concurrency`, `--sequential`), and full parity with all 0.2.x commands, flags, tool contracts, JSON output shapes, config files, and OS keychain entries.
- Add the persistent runtime service (`jira-cli daemon start|stop|status|health|ping|poke|reload`) over a private Unix domain socket (`0600`) with optional bearer-authenticated loopback HTTP/SSE (`--http`), transparent CLI acceleration with single-flight read coalescing, write-through issue refresh on mutations, and silent fallback to direct HTTP when the daemon is not running (`--direct` bypass).
- Add near-real-time Jira Server 7.x event infrastructure (`jira-cli events subscribe|unsubscribe|subscriptions|poll|ack|stream|changed|snapshots`) backed by a durable SQLite WAL journal with monotonic `seq` cursors, deterministic `dedupeKey`s, two-tier watermark probing, missing-key HTTP 400 stripping, comment/changelog pagination, and periodic sweeps for silent comment deletions.
- Add open consumer extensibility (`jira-cli hooks add|list|remove|test|replay` for `exec`, `http` with HMAC-SHA256 signing, and `jsonl` sinks; `jira-cli workflow apply|export` declarative manifests; and `jira-cli profile preflight` neutral connectivity/VPN gates).
- Upgrade `skill/jira-cli/SKILL.md` and `docs/runtime.md` so coding agents and consumers can build custom event-driven Jira workflows on top of `jira-cli` without modifying it.
- Replace unit mocks with focused real E2E tests (`tests/e2e_cli.rs`, `tests/e2e_daemon.rs`) exercising the compiled binary, live daemon, Unix socket, HTTP SSE, and a local mock Jira Server 7.x.

## 0.2.4

- Ship the current README and agent skill, so the npm page matches GitHub and
  docs.khangle.dev, which now publishes the guides.

## 0.2.3

- Add the profile setting `supplementaryCharacters`. With `"entities"`, jira-cli
  sends characters above U+FFFF (most emoji, such as 🤖) as decimal HTML
  entities (`&#129302;`) in comment bodies, transition and edit
  `update.comment` operations, worklog comments and issue-link comments. Jira
  Server databases that store only 3-byte UTF-8 answer HTTP 500 to these writes
  and save nothing. The page still shows the emoji, except inside `{code}` or
  `{noformat}`, where a real emoji written there shows as entity text. Profiles
  without the setting send text unchanged. Set it with
  `profile add --supplementary-characters entities`.
- Comment reads (`jira_get_comments`, the `comment` field of `show`/`search`)
  and worklog reads keep the stored text in `body` or `comment`. When that text
  holds entities above U+FFFF outside `{code}` and `{noformat}` blocks, the read
  adds `decodedBody` or `decodedComment` with the text as the page shows it.

## 0.2.2

- `show --fields` and `jira_get_issue`/`jira_search` `fields` now return the
  requested fields, including `comment` and `issuelinks`. Before, the output was
  always the fixed summary shape, so fields outside the request showed as null.
- `search` default fields now include project, created, updated and reporter,
  which previously came back null.
- `search` accepts a trailing `ORDER BY` in the JQL instead of failing with HTTP
  400; it takes precedence over `--order-by`.
- Dry-run results are flagged with top-level `dryRun: true`, and the message
  says when `performAction:true` was passed without `--perform-action`.
  `ok` stays true because the call itself succeeded.
- Document the fields `show` returns.

## 0.2.1

- Omit issue descriptions from aggregate release-board results so credentials
  or private payloads embedded in Jira descriptions are not copied into bulk
  agent output or shipment state.

## 0.2.0

- Add `jira-cli release <url-or-version-id>` and the read-only
  `jira_get_release_board` tool for complete Jira project-version retrieval.
- Paginate direct release membership, hydrate Jira subtasks with bounded
  concurrency, and report partial child failures without losing usable data.
- Validate release URLs against the configured Jira host and canonical project.

## 0.1.5

- Refuse ambiguous transition names or destination statuses. Callers receive the
  matching transition ids and can retry with the intended id.

## 0.1.4

- Add opt-in inline comment images through `comment --inline-image` and
  `jira_comment_with_attachments.inlineImages`, using Jira wiki thumbnails by
  default with an explicit full-size mode.
- Preserve attachment-only comments while guaranteeing that inline images are
  uploaded before their generated markup is posted.

## 0.1.3

- Add quick agent commands for common Jira flows: `easy`, `mine`, `show`, `comment`, and `attach`.
- Add attachment upload support plus combined `jira_comment_with_attachments` / `comments.add-with-attachments` for one-call comment-with-files workflows.
- Add broader Jira Server 7.x and Jira Agile low-level tools for metadata, users, assignment, labels, comments, transitions, attachments, votes, watchers, worklogs, issue links, remote links, boards, sprints, and generic REST escape hatches.
- Add cached board/project assignable-user lookup (`jira-cli users`, `jira_get_board_users`) with a 30-day default TTL and inline display-name/email assignment resolution via `assign --board` / `ticket assign --board`.

## 0.1.2

- Remove the local credential import command; it was only used for pre-release testing and is not a product feature.

## 0.1.1

- Add public package metadata for the GitHub repository and npm registry.

## 0.1.0

- Initial direct Jira CLI port from `@khanglvm/jira-mcp`.
- Add multi-profile workspace/account storage with OS keychain support.
- Add dry-run mutation gating for create, update, delete, comment, and transition tools.
- Add `invoke`, `batch`, `tools`, and temp result helpers for agent workflows.
