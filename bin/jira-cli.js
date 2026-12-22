#!/usr/bin/env node
// Thin fallback launcher for npm-installed environments: delegates to the compiled Rust binary.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const binName = process.platform === "win32" ? "jira-cli.exe" : "jira-cli";
const candidates = [
  process.env.JIRA_CLI_NATIVE_BIN,
  path.join(root, "bin", "native", binName),
  path.join(root, "target", "release", binName),
  path.join(root, "bin", binName),
  path.join(process.env.HOME || "", ".local", "bin", binName),
  path.join(process.env.HOME || "", ".cargo", "bin", binName),
].filter(Boolean);

const nativeBin = candidates.find((p) => {
  try {
    fs.accessSync(p, fs.constants.X_OK);
    return fs.statSync(p).isFile() && path.resolve(p) !== path.resolve(fileURLToPath(import.meta.url));
  } catch {
    return false;
  }
});

if (!nativeBin) {
  process.stderr.write(
    `${JSON.stringify({ ok: false, error: "CliError", message: "Rust jira-cli binary not found. Build it with `cargo build --release` or `cargo install --path .`." }, null, 2)}\n`,
  );
  process.exit(1);
}

const result = spawnSync(nativeBin, process.argv.slice(2), { stdio: "inherit" });
process.exit(result.status ?? (result.signal ? 1 : 0));
