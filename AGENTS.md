# Working on jira-cli

jira-cli is a Rust command line tool and persistent runtime service for self-hosted Jira Server 7.x (REST API v2), installed as the `jira-cli` (and `jira-agent` alias) binary.

## Layout

- `Cargo.toml`, `src/lib.rs`, `src/main.rs`: crate definition, public library API, and binary entry point.
- `src/cli.rs`: clap CLI definitions and handlers for quick commands, `invoke`, parallel `batch`, `daemon`, `events`, `hooks`, and `workflow`.
- `src/tools.rs`: `tool_definitions`, alias resolution, dry-run double-gate, and every tool handler.
- `src/client.rs` & `src/release_board.rs`: async `reqwest` HTTP client (rustls native roots, keep-alive pooling) and release board hydration.
- `src/config.rs`, `src/keyring.rs`, `src/result_store.rs`, `src/cache_store.rs`, `src/wiki_text.rs`, `src/transition.rs`: profiles, OS keychain (schema v1 compatible with previous releases), temp-file offload, board-user cache, entity encoding, and unambiguous transition selection.
- `src/daemon/`: persistent runtime service (`mod.rs` Unix socket + optional loopback HTTP/SSE + single-flight coalescing, `store.rs` SQLite WAL journal, `poller.rs` adaptive watermark probe + hydration + preflight gate, `diff.rs` precision diffing & filters, `sinks.rs` debounced `exec`/`http`/`jsonl` hooks, `ipc.rs` Unix socket client & streaming).
- `tests/e2e_cli.rs` & `tests/e2e_daemon.rs`: real end-to-end tests against a local mock Jira Server 7.x HTTP server, the compiled binary, and live daemon processes.
- `skill/jira-cli/SKILL.md`: agent skill for daily commands and building custom event-driven workflows on top of `jira-cli`.

## Checks

- `cargo test` runs the real E2E test suite in `tests/`.
- `cargo build --release` builds the optimized native binary.
- `node scripts/docs-readme.mjs --check` verifies `docs/` and `README.md` match the docs.khangle.dev contract.

## Docs

`docs/` is the source of truth for this tool's documentation. docs.khangle.dev publishes the pages `docs/meta.json` lists, and llms.txt is built from the same pages for coding agents.

- Update the covering `docs/` page and `skill/jira-cli/SKILL.md` in the same commit as any CLI, flag, output, or runtime change.
- README sections between `<!-- docs:begin PAGE -->` and `<!-- docs:end -->` are generated; run `node scripts/docs-readme.mjs` after editing `docs/`.
- Use plain ASCII punctuation (no em dashes).
