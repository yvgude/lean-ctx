#!/usr/bin/env node
"use strict";

const { execFileSync, execSync } = require("child_process");
const fs = require("fs");
const path = require("path");
const https = require("https");
const { createGunzip } = require("zlib");
const crypto = require("crypto");

const REPO = "yvgude/lean-ctx";
// The engine release this package installs: its own version, never the
// newest release on GitHub (a pinned `lean-ctx-bin@X` must install engine X).
const VERSION = require("./package.json").version;
const RELEASE_TAG = `v${VERSION}`;
const RELEASE_PAGE = `https://github.com/${REPO}/releases/tag/${RELEASE_TAG}`;
const BIN_DIR = path.join(__dirname, "bin");
const IS_WIN = process.platform === "win32";
const BINARY_NAME = IS_WIN ? "lean-ctx.exe" : "lean-ctx";
const BINARY_PATH = path.join(BIN_DIR, BINARY_NAME);
const DOWNLOAD_TIMEOUT_MS = 60000;
const API_TIMEOUT_MS = 15000;

// ---------------------------------------------------------------------------
// Platform helpers
// ---------------------------------------------------------------------------

function getGlibcVersion() {
  try {
    const out = execSync("ldd --version 2>&1 || true", { encoding: "utf8" });
    const match = out.match(/(\d+)\.(\d+)\s*$/m);
    if (match) return { major: parseInt(match[1]), minor: parseInt(match[2]) };
  } catch {}
  return null;
}

function getTarget() {
  const platform = process.platform;
  const arch = process.arch;

  if (platform === "linux") {
    let libc = "musl";
    const glibc = getGlibcVersion();
    if (glibc && (glibc.major > 2 || (glibc.major === 2 && glibc.minor >= 35))) {
      libc = "gnu";
    }
    const archMap = { x64: "x86_64", arm64: "aarch64" };
    const rustArch = archMap[arch];
    if (!rustArch) {
      console.error(`Unsupported architecture: ${arch}`);
      process.exit(1);
    }
    return `${rustArch}-unknown-linux-${libc}`;
  }

  const key = `${platform}-${arch}`;
  const targets = {
    "darwin-x64": "x86_64-apple-darwin",
    "darwin-arm64": "aarch64-apple-darwin",
    "win32-x64": "x86_64-pc-windows-msvc",
  };

  const target = targets[key];
  if (!target) {
    console.error(`Unsupported platform: ${key}`);
    console.error("Build from source instead: cargo install lean-ctx");
    process.exit(1);
  }
  return target;
}

// ---------------------------------------------------------------------------
// HTTP with timeout (Node.js native)
// ---------------------------------------------------------------------------

function httpsGet(url, timeoutMs = API_TIMEOUT_MS) {
  return new Promise((resolve, reject) => {
    const get = (u, redirects = 0) => {
      if (redirects > 5) {
        reject(new Error(`Too many redirects for ${url}`));
        return;
      }
      const req = https.get(u, { headers: { "User-Agent": "lean-ctx-bin-npm" } }, (res) => {
        if (res.statusCode >= 300 && res.statusCode < 400 && res.headers.location) {
          get(res.headers.location, redirects + 1);
          return;
        }
        if (res.statusCode !== 200) {
          reject(new Error(`HTTP ${res.statusCode} for ${u}`));
          return;
        }
        resolve(res);
      });
      req.on("error", reject);
      req.setTimeout(timeoutMs, () => {
        req.destroy();
        reject(new Error(
          `Request timed out after ${timeoutMs / 1000}s for ${u}\n` +
          `  This usually means a firewall, proxy, or antivirus is blocking the connection.`
        ));
      });
    };
    get(url);
  });
}

function httpsGetJson(url) {
  return new Promise((resolve, reject) => {
    httpsGet(url, API_TIMEOUT_MS).then((res) => {
      let data = "";
      res.on("data", (c) => (data += c));
      res.on("end", () => {
        try { resolve(JSON.parse(data)); }
        catch (e) { reject(e); }
      });
    }).catch(reject);
  });
}

async function downloadToFileNode(url, dest) {
  const res = await httpsGet(url, DOWNLOAD_TIMEOUT_MS);
  const total = parseInt(res.headers["content-length"] || "0", 10);
  let received = 0;
  let lastPct = -1;

  return new Promise((resolve, reject) => {
    const ws = fs.createWriteStream(dest);
    res.on("data", (chunk) => {
      received += chunk.length;
      if (total > 0) {
        const pct = Math.floor((received / total) * 100);
        if (pct >= lastPct + 10) {
          lastPct = pct;
          process.stdout.write(`\r  ${pct}% (${(received / 1024 / 1024).toFixed(1)} MB)`);
        }
      }
    });
    res.pipe(ws);
    ws.on("finish", () => {
      if (total > 0) process.stdout.write(`\r  100% (${(received / 1024 / 1024).toFixed(1)} MB)\n`);
      resolve();
    });
    ws.on("error", reject);
  });
}

// ---------------------------------------------------------------------------
// Windows PowerShell fallback — uses the OS TLS stack which handles
// enterprise proxies, custom root CAs, and Defender exceptions that
// Node.js's bundled OpenSSL does not.
// ---------------------------------------------------------------------------

// The script text is constant; the URL and path reach PowerShell as
// environment variables, never spliced into the command, and no shell runs.
function powershell(script, values, options) {
  return execFileSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", script], {
    ...options,
    env: { ...process.env, ...values },
    windowsHide: true,
  });
}

function powershellGetJson(url) {
  const out = powershell(
    "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor [Net.SecurityProtocolType]::Tls13; " +
      "(Invoke-RestMethod -Uri $env:LEANCTX_URL -Headers @{'User-Agent'='lean-ctx-bin-npm'} -TimeoutSec 15) | ConvertTo-Json -Depth 10 -Compress",
    { LEANCTX_URL: url },
    { encoding: "utf8", timeout: 20000 },
  );
  return JSON.parse(out);
}

function powershellDownload(url, dest) {
  powershell(
    "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor [Net.SecurityProtocolType]::Tls13; " +
      "$ProgressPreference = 'SilentlyContinue'; " +
      "Invoke-WebRequest -Uri $env:LEANCTX_URL -OutFile $env:LEANCTX_DEST -Headers @{'User-Agent'='lean-ctx-bin-npm'} -TimeoutSec 120",
    { LEANCTX_URL: url, LEANCTX_DEST: dest },
    { stdio: "inherit", timeout: 180000 },
  );
}

function powershellDownloadDirect(releaseUrl, assetName, dest) {
  const url = `${releaseUrl}/download/${assetName}`;
  console.log(`lean-ctx: downloading via PowerShell from ${url}...`);
  powershellDownload(url, dest);
  if (!fs.existsSync(dest) || fs.statSync(dest).size < 1000) {
    throw new Error(`PowerShell download produced empty or missing file: ${dest}`);
  }
  console.log(`lean-ctx: downloaded ${(fs.statSync(dest).size / 1024 / 1024).toFixed(1)} MB`);
}

// ---------------------------------------------------------------------------
// curl fallback — available on macOS and most Linux, also on Windows 10+
// ---------------------------------------------------------------------------

function curlAvailable() {
  try {
    execFileSync("curl", ["--version"], { stdio: "ignore", timeout: 3000 });
    return true;
  } catch { return false; }
}

// Paths and URLs go to curl/tar/the binary as argv, never through a shell:
// a `$` or `%` in the install path must reach the program unexpanded.
function curlDownload(url, dest) {
  console.log(`lean-ctx: downloading via curl...`);
  execFileSync("curl", ["-fSL", "--connect-timeout", "15", "--max-time", "120", "-o", dest, url], {
    stdio: "inherit",
    timeout: 180000,
  });
}

// ---------------------------------------------------------------------------
// Unified download with automatic fallback chain:
// Node.js HTTPS → PowerShell (Windows) / curl (Unix) → error with manual URL
// ---------------------------------------------------------------------------

async function downloadToFile(url, dest, label = "binary") {
  console.log(`lean-ctx: downloading ${label}...`);

  // Attempt 1: Node.js native HTTPS
  try {
    await downloadToFileNode(url, dest);
    return;
  } catch (nodeErr) {
    console.error(`\nlean-ctx: Node.js download failed: ${nodeErr.message}`);
  }

  // Attempt 2: platform-native fallback
  if (IS_WIN) {
    console.log("lean-ctx: retrying with PowerShell (uses Windows TLS stack)...");
    try {
      powershellDownload(url, dest);
      if (fs.existsSync(dest) && fs.statSync(dest).size > 1000) {
        console.log(`lean-ctx: downloaded ${(fs.statSync(dest).size / 1024 / 1024).toFixed(1)} MB via PowerShell`);
        return;
      }
    } catch (psErr) {
      console.error(`lean-ctx: PowerShell download failed: ${psErr.message}`);
    }
  } else if (curlAvailable()) {
    console.log("lean-ctx: retrying with curl...");
    try {
      curlDownload(url, dest);
      if (fs.existsSync(dest) && fs.statSync(dest).size > 1000) return;
    } catch (curlErr) {
      console.error(`lean-ctx: curl download failed: ${curlErr.message}`);
    }
  }

  throw new Error(
    `All download methods failed.\n` +
    `  Download manually: ${RELEASE_PAGE}`
  );
}

// ---------------------------------------------------------------------------
// Archive extraction
// ---------------------------------------------------------------------------

function extractTarGz(archive, destDir, binaryName) {
  const gunzip = createGunzip();
  const input = fs.createReadStream(archive);

  return new Promise((resolve, reject) => {
    const chunks = [];
    input.pipe(gunzip)
      .on("data", (c) => chunks.push(c))
      .on("end", () => {
        const buf = Buffer.concat(chunks);
        let offset = 0;
        while (offset < buf.length) {
          const header = buf.subarray(offset, offset + 512);
          if (header.every((b) => b === 0)) break;

          const name = header.subarray(0, 100).toString("utf8").replace(/\0/g, "");
          const sizeStr = header.subarray(124, 136).toString("utf8").replace(/\0/g, "").trim();
          const size = parseInt(sizeStr, 8) || 0;
          offset += 512;

          const baseName = path.basename(name);
          if (baseName === binaryName && size > 0) {
            const out = path.join(destDir, binaryName);
            fs.writeFileSync(out, buf.subarray(offset, offset + size));
            if (!IS_WIN) fs.chmodSync(out, 0o755);
            resolve(out);
            return;
          }
          offset += Math.ceil(size / 512) * 512;
        }
        reject(new Error(`${binaryName} not found in archive`));
      })
      .on("error", reject);
  });
}

// ---------------------------------------------------------------------------
// Post-install lifecycle
// ---------------------------------------------------------------------------

function runOnboard(binaryPath) {
  if (process.env.CI || process.env.LEAN_CTX_NO_ONBOARD === "1") return;
  try {
    console.log("");
    console.log("Running onboard (connecting your AI tools)...");
    execFileSync(binaryPath, ["onboard"], { stdio: "ignore", timeout: 30000 });
  } catch {
    // Non-fatal: onboard may fail in restricted envs
  }
}

function printSuccess() {
  console.log("");
  console.log("\x1b[1m\u250c\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2510\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m  \x1b[32m\x1b[1m\u2713 lean-ctx installed successfully\x1b[0m                  \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m                                                     \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m  Quick start:                                       \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m    \x1b[1mlean-ctx wrap cursor\x1b[0m  (one-command setup)        \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m    \x1b[1mlean-ctx wrap claude\x1b[0m  (Claude Code)              \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m    \x1b[1mlean-ctx wrap codex\x1b[0m   (Codex CLI)                \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m                                                     \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m  Full control: \x1b[2mlean-ctx setup\x1b[0m                        \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m  \x1b[2mDocs: https://leanctx.com/docs\x1b[0m                     \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m                                                     \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m  Telemetry: pseudonymous usage counts, default on.  \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2502\x1b[0m  \x1b[2mSee/turn off: lean-ctx telemetry show | off\x1b[0m        \x1b[1m\u2502\x1b[0m");
  console.log("\x1b[1m\u2514\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2518\x1b[0m");
}

// ---------------------------------------------------------------------------
// GitHub release discovery with fallback
// ---------------------------------------------------------------------------

async function fetchRelease() {
  const apiUrl = `https://api.github.com/repos/${REPO}/releases/tags/${RELEASE_TAG}`;

  // Attempt 1: Node.js
  try {
    return await httpsGetJson(apiUrl);
  } catch (nodeErr) {
    console.error(`lean-ctx: GitHub API via Node.js failed: ${nodeErr.message}`);
  }

  // Attempt 2: PowerShell (Windows) — uses OS certificate store
  if (IS_WIN) {
    console.log("lean-ctx: retrying GitHub API via PowerShell...");
    try {
      return powershellGetJson(apiUrl);
    } catch (psErr) {
      console.error(`lean-ctx: PowerShell API call failed: ${psErr.message}`);
    }
  }

  // Attempt 3: curl
  if (curlAvailable()) {
    console.log("lean-ctx: retrying GitHub API via curl...");
    try {
      const out = execFileSync(
        "curl",
        ["-fsSL", "--connect-timeout", "10", "--max-time", "15", "-H", "User-Agent: lean-ctx-bin-npm", apiUrl],
        { encoding: "utf8", timeout: 20000 }
      );
      return JSON.parse(out);
    } catch (curlErr) {
      console.error(`lean-ctx: curl API call failed: ${curlErr.message}`);
    }
  }

  throw new Error(
    `Cannot reach GitHub API. All methods failed (Node.js, ${IS_WIN ? "PowerShell" : "curl"}).\n` +
    `  Download manually: ${RELEASE_PAGE}`
  );
}

// ---------------------------------------------------------------------------
// LeanCTX Cockpit — the free web UI shipped beside the engine. Its bundle is
// checked against COCKPIT_SHA256SUMS (fail closed) and then verified offline by
// `lean-ctx cockpit install --from`. Every failure is a single warning: the
// engine install has already succeeded and stays successful.
// ---------------------------------------------------------------------------

function httpsGetText(url) {
  return httpsGet(url).then((res) => new Promise((resolve, reject) => {
    let data = "";
    res.on("data", (c) => (data += c));
    res.on("end", () => resolve(data));
    res.on("error", reject);
  }));
}

function sha256File(file) {
  return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

// In Git Bash a plain `tar` is GNU tar, which reads no zip and takes the drive
// letter of `C:\…` for a remote host. Windows ships its own bsdtar (#2366).
function tarCommand(isWin = IS_WIN, env = process.env, exists = fs.existsSync) {
  if (!isWin) return "tar";
  const own = path.win32.join(env.SystemRoot || env.windir || "C:\\Windows", "System32", "tar.exe");
  return exists(own) ? own : "tar";
}

function extractWithTar(args, options = {}) {
  try {
    execFileSync(tarCommand(), args, { ...options, stdio: ["ignore", "ignore", "pipe"], windowsHide: true });
  } catch (err) {
    const reason = String((err.stderr && err.stderr.toString()) || err.message).trim().split("\n")[0];
    throw new Error(`could not unpack the archive: ${reason}`);
  }
}

async function installCockpit(engine, release, target, io = {}) {
  const env = io.env || process.env;
  const log = io.log || console.log;
  const download = io.download || ((url, dest) => downloadToFile(url, dest, "Cockpit"));
  const fetchText = io.fetchText || httpsGetText;
  if (env.LEAN_CTX_NO_COCKPIT === "1") {
    log("lean-ctx: Cockpit skipped (LEAN_CTX_NO_COCKPIT=1)");
    return "skipped";
  }
  const assetName = `lean-ctx-cockpit-${target}.tar.gz`;
  const assets = (release && release.assets) || [];
  const asset = assets.find((a) => a.name === assetName);
  const sums = assets.find((a) => a.name === "COCKPIT_SHA256SUMS");
  if (!asset || !sums) {
    log(`lean-ctx: Cockpit not installed (release ${release && release.tag_name} has no Cockpit for ${target})`);
    return "unavailable";
  }
  const tmpDir = fs.mkdtempSync(path.join(require("os").tmpdir(), "lean-ctx-cockpit-"));
  try {
    const archive = path.join(tmpDir, assetName);
    await download(asset.browser_download_url, archive);
    // Exactly one well-formed entry, as for the engine archive.
    const expected = expectedSha256(await fetchText(sums.browser_download_url), assetName);
    if (!expected || sha256File(archive) !== expected) {
      log("lean-ctx: Cockpit not installed (checksum missing or mismatched — refusing an unverified Cockpit)");
      return "unverified";
    }
    const extractDir = path.join(tmpDir, "extract");
    fs.mkdirSync(extractDir);
    extractWithTar(["-xzf", archive, "-C", extractDir], { timeout: 60000 });
    const bundle = path.join(extractDir, "lean-ctx-cockpit");
    if (!fs.existsSync(path.join(bundle, "manifest.json"))) {
      throw new Error("the bundle could not be unpacked");
    }
    try {
      execFileSync(engine, ["cockpit", "install", "--from", bundle], {
        stdio: ["ignore", "ignore", "pipe"], timeout: 120000, windowsHide: true,
      });
    } catch (err) {
      const reason = String((err.stderr && err.stderr.toString()) || err.message).trim().split("\n")[0];
      throw new Error(reason || "verification failed");
    }
    log("lean-ctx: Cockpit installed and verified ✓ (open it with: lean-ctx cockpit)");
    return "installed";
  } catch (err) {
    log(`lean-ctx: Cockpit not installed (${err.message}); the engine works without it`);
    return "failed";
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

// ---------------------------------------------------------------------------
// Checksum verification — fails closed (GHSA-rxv5-4c3x-g4q6 D): a release
// without SHA256SUMS, a failed checksum fetch, a missing/duplicate entry or a
// digest mismatch aborts before anything is extracted.
// ---------------------------------------------------------------------------

function expectedSha256(sumsText, assetName) {
  const matches = [];
  for (const line of sumsText.split(/\r?\n/)) {
    const fields = line.trim().split(/\s+/);
    if (fields.length !== 2) continue;
    if (fields[1].replace(/^\*/, "") === assetName) matches.push(fields[0].toLowerCase());
  }
  if (matches.length !== 1 || !/^[0-9a-f]{64}$/.test(matches[0])) return null;
  return matches[0];
}

// Same fallback chain as the binary download so a proxy that only Node's TLS
// stack trips over does not turn into a hard checksum failure.
async function fetchText(url) {
  try {
    const res = await httpsGet(url);
    return await new Promise((resolve, reject) => {
      let data = "";
      res.setEncoding("utf8");
      res.on("data", (c) => (data += c));
      res.on("end", () => resolve(data));
      res.on("error", reject);
    });
  } catch (nodeErr) {
    const canFallback = IS_WIN || curlAvailable();
    if (!canFallback) throw nodeErr;
    const tmp = fs.mkdtempSync(path.join(require("os").tmpdir(), "lean-ctx-sums-"));
    try {
      const dest = path.join(tmp, "SHA256SUMS");
      if (IS_WIN) powershellDownload(url, dest);
      else curlDownload(url, dest);
      return fs.readFileSync(dest, "utf8");
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  }
}

async function verifyArchiveChecksum(release, assetName, archivePath, fetch = fetchText) {
  const sumsAsset = (release.assets || []).find((a) => a.name === "SHA256SUMS");
  if (!sumsAsset) {
    throw new Error(`release ${release.tag_name} has no SHA256SUMS asset; refusing to install an unverified binary.`);
  }
  let sumsText;
  try {
    sumsText = await fetch(sumsAsset.browser_download_url);
  } catch (err) {
    throw new Error(`could not download SHA256SUMS (${err.message}); refusing to install an unverified binary.`);
  }
  const expectedHash = expectedSha256(sumsText, assetName);
  if (!expectedHash) {
    throw new Error(`SHA256SUMS has no unique entry for ${assetName}; refusing to install.`);
  }
  const fileHash = crypto.createHash("sha256").update(fs.readFileSync(archivePath)).digest("hex");
  if (fileHash !== expectedHash) {
    throw new Error(`SHA256 mismatch for ${assetName}: expected ${expectedHash}, got ${fileHash}. Binary may be compromised.`);
  }
  console.log("lean-ctx: SHA256 verified ✓");
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

async function main() {
  if (fs.existsSync(BINARY_PATH)) {
    console.log("lean-ctx binary already exists, skipping download");
    runOnboard(BINARY_PATH);
    printSuccess();
    return;
  }

  const target = getTarget();
  console.log(`lean-ctx: installing for ${target}...`);

  console.log("lean-ctx: fetching release info from GitHub...");
  const release = await fetchRelease();
  const tag = release.tag_name;
  if (tag !== RELEASE_TAG) {
    throw new Error(`GitHub answered with release ${tag}, not ${RELEASE_TAG}; refusing to install another version.`);
  }
  console.log(`lean-ctx: release ${tag}`);

  const ext = IS_WIN ? ".zip" : ".tar.gz";
  const assetName = `lean-ctx-${target}${ext}`;
  const asset = (release.assets || []).find((a) => a.name === assetName);
  if (!asset) {
    console.error(`No binary for ${target}. Install from source: cargo install lean-ctx`);
    process.exit(1);
  }

  const tmpDir = fs.mkdtempSync(path.join(require("os").tmpdir(), "lean-ctx-"));
  const archivePath = path.join(tmpDir, assetName);

  try {
    await downloadToFile(asset.browser_download_url, archivePath);

    await verifyArchiveChecksum(release, assetName, archivePath);

    console.log("lean-ctx: extracting...");

    fs.mkdirSync(BIN_DIR, { recursive: true });

    if (IS_WIN) {
      // Stop this binary's own daemon (defense-in-depth; preinstall should have
      // done this already, but npm doesn't guarantee hook ordering on every
      // version and the user may run postinstall manually). Never a machine-wide
      // taskkill: a binary another process still holds is moved aside below.
      try { execFileSync(BINARY_PATH, ["daemon", "stop"], { stdio: "ignore", timeout: 10000, windowsHide: true }); } catch {}

      // Clean up orphans from previous failed installs
      try {
        for (const f of fs.readdirSync(BIN_DIR)) {
          if (f.endsWith(".old") || f.endsWith(".old.exe") || f.endsWith(".tmp")) {
            try { fs.unlinkSync(path.join(BIN_DIR, f)); } catch {}
          }
        }
      } catch {}

      const oldBin = BINARY_PATH + ".old";
      try { fs.unlinkSync(oldBin); } catch {}
      try { fs.renameSync(BINARY_PATH, oldBin); } catch {}
      try {
        extractWithTar(["-xf", archivePath, "-C", BIN_DIR]);
      } catch (err) {
        // Keep the previous binary usable instead of leaving none.
        try { if (!fs.existsSync(BINARY_PATH)) fs.renameSync(oldBin, BINARY_PATH); } catch {}
        throw err;
      }
      try { fs.unlinkSync(oldBin); } catch {}
    } else {
      await extractTarGz(archivePath, BIN_DIR, "lean-ctx");
    }

    console.log(`lean-ctx: installed to ${BINARY_PATH}`);
    await installCockpit(BINARY_PATH, release, target);
    runOnboard(BINARY_PATH);
    printSuccess();
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

if (require.main !== module) {
  // Loaded by tests: expose the pieces, run nothing.
  module.exports = { installCockpit, expectedSha256, tarCommand };
} else main().catch((err) => {
  console.error(`\nlean-ctx: installation failed: ${err.message}`);
  console.error("");
  console.error("Manual install options:");
  console.error(`  1. Download from ${RELEASE_PAGE}`);
  if (IS_WIN) {
    console.error("  2. PowerShell one-liner:");
    console.error("     irm https://leanctx.com/install.ps1 | iex");
  } else {
    console.error("  2. curl -fsSL https://leanctx.com/install.sh | sh");
  }
  console.error("  3. cargo install lean-ctx");
  console.error("  4. brew install yvgude/tap/lean-ctx  (macOS/Linux)");
  process.exit(1);
});
