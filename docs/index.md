# jira-cli

jira-cli is a fast Rust command line tool and optional runtime service for self-hosted Jira Server. It lists your tickets, shows issues, searches with JQL, retrieves complete release boards, adds comments and screenshots, moves workflow states, and streams near-real-time Jira Server 7.x events.

It targets Jira Server 7.x and REST API v2. Every command prints JSON, so the same interface works for terminal use, scripts, local services, and AI coding agents. Changes are dry runs until you pass `--perform-action`, so you can inspect the proposed action before anything is sent.

This is an independent project, not an official Atlassian tool.

## What you can do

- List open issues with `mine`, or search by JQL and filters with `search`.
- Read one issue with `show`, or a complete project release with `release`.
- Create issues, assign people, move tickets, edit labels, log work, and link, watch, or vote.
- Comment with attached files or inline screenshots, including numeric entity encoding for 3-byte UTF-8 Jira databases.
- Run `jira-cli daemon start` for warm TLS connection pooling, single-flight read deduplication, and near-real-time Jira Server 7.x event streaming, push hooks (`exec`, `http`, `jsonl`), and declarative workflow manifests (`workflow apply`).

## Where to go next

| You want to | Read |
| --- | --- |
| Install the binary and connect to Jira | [Install](install.md) |
| Run your first commands | [Quickstart](quickstart.md) |
| Find and read tickets | [Find and read tickets](tickets.md) |
| Create, assign, move or label tickets | [Change tickets](changes.md) |
| Comment, attach files or post screenshots | [Comments and attachments](comments.md) |
| Get every issue in a project version | [Release boards](releases.md) |
| Run the daemon, stream live events, or build hook workflows | [Runtime service and live events](runtime.md) |
| Use more than one Jira account, preflight gates, or emoji settings | [Profiles and storage](profiles.md) |
| Look up a command or option | [Command reference](commands.md) |
| Call any Jira tool by name | [Tool reference](tools.md) |
| Set it up for a coding agent | [Use with coding agents](agents.md) |

The older `jira-agent` command is an alias for `jira-cli`.
