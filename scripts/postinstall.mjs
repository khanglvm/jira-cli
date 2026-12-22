#!/usr/bin/env node
// Downloads the SHA-256 verified prebuilt Rust binary for this platform/arch from GitHub Releases,
// falling back to local `cargo build --release` when unavailable.
import { spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const pkg = JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8"));
const version = pkg.version;

const TARGETS = {
  "darwin-arm64": { ext: "tar.gz", bin: "jira-cli" },
  "darwin-x64": { ext: "tar.gz", bin: "jira-cli" },
  "linux-x64": { ext: "tar.gz", bin: "jira-cli" },
  "linux-arm64": { ext: "tar.gz", bin: "jira-cli" },
  "win32-x64": { ext: "zip", bin: "jira-cli.exe" },
};

function log(msg) {
  process.stderr.write(`[jira-cli postinstall] ${msg}\n`);
}

function sha256(buf) {
  return crypto.createHash("sha256").update(buf).digest("hex");
}

function binaryMatchesVersion(binPath) {
  try {
    fs.accessSync(binPath, fs.constants.X_OK);
    const out = spawnSync(binPath, ["--version"], { encoding: "utf8", timeout: 5000 });
    return out.status === 0 && out.stdout.trim() === version;
  } catch {
    return false;
  }
}

async function fetchBuffer(url) {
  const res = await fetch(url, {
    headers: { "User-Agent": `jira-cli-postinstall/${version}` },
    redirect: "follow",
    signal: AbortSignal.timeout(60_000),
  });
  if (!res.ok) throw new Error(`HTTP ${res.status} for ${url}`);
  return Buffer.from(await res.arrayBuffer());
}

function extractArchive(archivePath, destDir, ext) {
  if (ext === "tar.gz") {
    const res = spawnSync("tar", ["-xzf", archivePath, "-C", destDir], { stdio: "pipe", encoding: "utf8" });
    if (res.status !== 0) throw new Error(`tar extract failed: ${res.stderr || res.status}`);
    return;
  }
  // Windows zip: try bsdtar (ships on Windows 10/11), fallback to PowerShell Expand-Archive
  const tarRes = spawnSync("tar", ["-xf", archivePath, "-C", destDir], { stdio: "pipe", encoding: "utf8" });
  if (tarRes.status === 0) return;
  const psRes = spawnSync(
    "powershell",
    ["-NoProfile", "-Command", `Expand-Archive -Path '${archivePath.replace(/'/g, "''")}' -DestinationPath '${destDir.replace(/'/g, "''")}' -Force`],
    { stdio: "pipe", encoding: "utf8" },
  );
  if (psRes.status !== 0) throw new Error(`zip extract failed: ${psRes.stderr || psRes.status}`);
}

function tryCargoFallback(destBin, binName) {
  if (!fs.existsSync(path.join(root, "Cargo.toml"))) return false;
  const check = spawnSync("cargo", ["--version"], { stdio: "pipe" });
  if (check.status !== 0) return false;
  log("Prebuilt binary unavailable; building from source with cargo...");
  const build = spawnSync("cargo", ["build", "--release", "--locked"], { cwd: root, stdio: "inherit" });
  if (build.status !== 0) return false;
  const built = path.join(root, "target", "release", binName);
  if (!fs.existsSync(built)) return false;
  fs.mkdirSync(path.dirname(destBin), { recursive: true });
  fs.copyFileSync(built, destBin);
  if (process.platform !== "win32") fs.chmodSync(destBin, 0o755);
  return true;
}

async function main() {
  if (process.env.JIRA_CLI_SKIP_DOWNLOAD === "1") return;

  const key = `${process.platform}-${process.arch}`;
  const target = TARGETS[key];
  const binName = target ? target.bin : (process.platform === "win32" ? "jira-cli.exe" : "jira-cli");
  const destDir = path.join(root, "bin", "native");
  const destBin = path.join(destDir, binName);

  if (binaryMatchesVersion(destBin)) return;

  if (!target) {
    if (!tryCargoFallback(destBin, binName)) {
      log(`No prebuilt binary for ${key} and cargo is unavailable. Install Rust 1.85+ and run \`cargo install --path .\`.`);
    }
    return;
  }

  const baseUrl = (process.env.JIRA_CLI_DOWNLOAD_BASE_URL || `https://github.com/khanglvm/jira-cli/releases/download/v${version}`).replace(/\/+$/, "");
  const assetName = `jira-cli-v${version}-${key}.${target.ext}`;
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "jira-cli-install-"));

  try {
    const [sumsBuf, archiveBuf] = await Promise.all([
      fetchBuffer(`${baseUrl}/SHA256SUMS.txt`),
      fetchBuffer(`${baseUrl}/${assetName}`),
    ]);

    const sumsText = sumsBuf.toString("utf8");
    const expectedLine = sumsText
      .split(/\r?\n/)
      .map((l) => l.trim())
      .find((l) => l.endsWith(` ${assetName}`) || l.endsWith(`*${assetName}`));
    if (!expectedLine) {
      throw new Error(`Checksum entry for ${assetName} missing from SHA256SUMS.txt`);
    }
    const expectedHash = expectedLine.split(/\s+/)[0].toLowerCase();
    const actualHash = sha256(archiveBuf);
    if (actualHash !== expectedHash) {
      throw new Error(`SHA-256 mismatch for ${assetName}: expected ${expectedHash}, got ${actualHash}`);
    }

    const archivePath = path.join(tmpDir, assetName);
    const extractDir = path.join(tmpDir, "extract");
    fs.writeFileSync(archivePath, archiveBuf);
    fs.mkdirSync(extractDir, { recursive: true });
    extractArchive(archivePath, extractDir, target.ext);

    const extractedBin = path.join(extractDir, binName);
    if (!fs.existsSync(extractedBin)) {
      throw new Error(`Expected binary ${binName} inside ${assetName}`);
    }
    fs.mkdirSync(destDir, { recursive: true });
    const tmpDest = path.join(destDir, `.${binName}.${process.pid}.tmp`);
    fs.copyFileSync(extractedBin, tmpDest);
    if (process.platform !== "win32") fs.chmodSync(tmpDest, 0o755);
    fs.renameSync(tmpDest, destBin);
  } catch (err) {
    log(`Download failed (${err.message}).`);
    if (!tryCargoFallback(destBin, binName)) {
      log("You can retry install later or build from source with `cargo build --release`.");
    }
  } finally {
    try { fs.rmSync(tmpDir, { recursive: true, force: true }); } catch {}
  }
}

await main();
