# Install

Install the native Rust `jira-cli` binary from npm or build it from source, then save a profile with your Jira address and login. It works on macOS, Linux, and Windows against self-hosted Jira Server 7.x.

## Install via npm (prebuilt binary)

Requires Node.js 18+:

```sh
npm install -g @khanglvm/jira-cli
jira-cli --version
```

The package postinstall downloads the SHA-256 verified native Rust binary for your platform (`darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`, `win32-x64`) from GitHub Releases and falls back to `cargo build --release` when needed.

## Build from source (Rust)

Requires Rust 1.85+ (`cargo`):

```sh
cargo install --path .
jira-cli --version
```

You can also place the compiled binary in `~/.local/bin/jira-cli` (and symlink `jira-agent` to `jira-cli`).

## Connect to Jira

Put your Jira username and password in environment variables, then add a profile. Replace the example address with your Jira URL:

```sh
export JIRA_USERNAME=your-username
export JIRA_PASSWORD=your-password

jira-cli profile add work \
  --base-url https://jira.example.com \
  --username "$JIRA_USERNAME" \
  --password "$JIRA_PASSWORD" \
  --default
```

`profile add` saves the profile to `~/.config/jira-cli/config.json` (mode `0600`) and stores the password in your OS keychain by default. Keep credentials out of source files and chat messages.

Check that the login works:

```sh
jira-cli profile test
```

It prints the Jira user you signed in as. `jira-cli profile list` shows saved profiles with passwords hidden.

If the keychain is not available on a headless host, see [Profiles and storage](profiles.md) for fallback modes.

## Optional: start the runtime service

To enable warm connection pooling, single-flight read deduplication, and near-real-time event subscriptions:

```sh
jira-cli daemon start
jira-cli daemon status
```

See [Runtime service and live events](runtime.md) for subscriptions, hooks, and workflow manifests.

## Next steps

Run your first commands in the [Quickstart](quickstart.md).
