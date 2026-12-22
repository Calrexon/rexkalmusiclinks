// index.js — the only file you need to run RezaletLink.
//
// `node index.js` downloads the SHA-256-verified binary for this OS/arch from
// GitHub releases into ./bin, creates rezaletlink.toml if missing, and runs the
// binary with its own logs going straight to the console. No chmod, no build.
//
// Env: REZALETLINK_REPO (default Calrexon/rexkalmusiclinks),
//      REZALETLINK_AUTO_UPDATE=false, REZALETLINK_UPDATE_MINUTES=10,
//      GITHUB_TOKEN (private repos only), PORT/HOST (used for a generated config).
"use strict";
const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const http = require("http");
const https = require("https");
const { spawn } = require("child_process");

const REPO = process.env.REZALETLINK_REPO || "Calrexon/rexkalmusiclinks";
const API_BASE = (process.env.REZALETLINK_API_BASE || "https://api.github.com").replace(/\/+$/, "");
const AUTO_UPDATE = process.env.REZALETLINK_AUTO_UPDATE !== "false";
const minutes = Number(process.env.REZALETLINK_UPDATE_MINUTES || 10);
const CHECK_MS = Math.max(1000, (minutes > 0 ? minutes : 10) * 60 * 1000);
const TOKEN = process.env.GITHUB_TOKEN || process.env.GH_TOKEN || "";
const WIN = process.platform === "win32";

// Raw release assets published by .github/workflows/ci.yml. Keep in sync.
const PLATFORM_ASSETS = {
  "linux-x64": "rezaletlink-linux-x64",
  "linux-arm64": "rezaletlink-linux-arm64",
  "win32-x64": "rezaletlink-win32-x64.exe",
  "darwin-arm64": "rezaletlink-darwin-arm64",
};
const ASSET = PLATFORM_ASSETS[`${process.platform}-${process.arch}`] || null;

const ROOT = __dirname;
const BIN_DIR = path.join(ROOT, "bin");
const BIN = path.join(BIN_DIR, WIN ? "rezaletlink.exe" : "rezaletlink");
const BIN_NEW = BIN + ".new";
const BIN_OLD = BIN + ".old";
const VERSION_FILE = path.join(BIN_DIR, "version.txt");
const PREV_FILE = path.join(BIN_DIR, "version.prev.txt");
const BAD_FILE = path.join(BIN_DIR, "bad-version.txt");
const CONFIG = path.join(ROOT, "rezaletlink.toml");

const read = (f) => {
  try { return fs.readFileSync(f, "utf8").trim(); } catch { return ""; }
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// Only launcher errors go to stderr; stdout stays RezaletLink's own log.
const note = (msg) => console.error(`[rezaletlink launcher] ${msg}`);

function get(url, accept, redirectsLeft = 10) {
  return new Promise((resolve, reject) => {
    const lib = url.startsWith("http:") ? http : https;
    const headers = { "User-Agent": "rezaletlink-launcher", Accept: accept };
    let apiHost = "";
    try { apiHost = new URL(API_BASE).host; } catch { /* ignore */ }
    try {
      if (TOKEN && new URL(url).host === apiHost) headers.Authorization = `Bearer ${TOKEN}`;
    } catch { /* ignore */ }
    const req = lib.get(url, { headers }, (res) => {
      if (res.statusCode >= 300 && res.statusCode < 400 && res.headers.location && redirectsLeft > 0) {
        res.resume();
        resolve(get(new URL(res.headers.location, url).toString(), accept, redirectsLeft - 1));
        return;
      }
      const chunks = [];
      res.on("data", (c) => chunks.push(c));
      res.on("end", () => {
        if (res.statusCode < 200 || res.statusCode >= 300) {
          const err = new Error(`${res.statusCode} ${res.statusMessage} (${url})`);
          err.statusCode = res.statusCode;
          reject(err);
        } else {
          resolve(Buffer.concat(chunks));
        }
      });
      res.on("error", reject);
    });
    req.setTimeout(60000, () => req.destroy(new Error(`timeout fetching ${url}`)));
    req.on("error", reject);
  });
}

async function latestRelease() {
  const rel = JSON.parse((await get(`${API_BASE}/repos/${REPO}/releases/latest`, "application/vnd.github+json")).toString("utf8"));
  if (!rel.tag_name) throw new Error("latest release has no tag");
  return rel;
}

async function getAsset(release, name) {
  const asset = (release.assets || []).find((a) => a.name === name);
  if (!asset) throw new Error(`release ${release.tag_name} has no asset "${name}"`);
  // Token is only sent to the API host, never to the CDN.
  return get(TOKEN ? asset.url : asset.browser_download_url, "application/octet-stream");
}

async function download(release) {
  const [bin, sums] = await Promise.all([
    getAsset(release, ASSET),
    getAsset(release, "SHA256SUMS"),
  ]);
  if (!bin.length) throw new Error(`downloaded ${ASSET} is empty, refusing to install`);
  const line = sums.toString("utf8").split("\n").find((l) => {
    const name = (l.trim().split(/\s+/).pop() || "").replace(/^\*/, "");
    return name === ASSET;
  });
  if (!line) throw new Error(`no checksum listed for ${ASSET}`);
  const expected = line.trim().split(/\s+/)[0].toLowerCase();
  const actual = crypto.createHash("sha256").update(bin).digest("hex");
  if (expected !== actual) throw new Error("checksum mismatch, refusing to install");
  fs.mkdirSync(BIN_DIR, { recursive: true });
  fs.writeFileSync(BIN_NEW, bin);
  makeExecutable(BIN_NEW);
}

function makeExecutable(file) {
  if (!WIN) { try { fs.chmodSync(file, 0o755); } catch { /* best effort */ } }
}

function replaceFile(src, dst) {
  try { fs.unlinkSync(dst); } catch { /* dst may not exist */ }
  fs.renameSync(src, dst);
}

function swapIn(tag) {
  fs.mkdirSync(BIN_DIR, { recursive: true });
  fs.writeFileSync(PREV_FILE, read(VERSION_FILE));
  if (fs.existsSync(BIN)) replaceFile(BIN, BIN_OLD);
  replaceFile(BIN_NEW, BIN);
  makeExecutable(BIN);
  fs.writeFileSync(VERSION_FILE, tag);
}

function rollback() {
  const bad = read(VERSION_FILE);
  note(`${bad} crashed right after updating; rolling back and marking it bad.`);
  fs.writeFileSync(BAD_FILE, bad);
  if (fs.existsSync(BIN_OLD)) replaceFile(BIN_OLD, BIN);
  fs.writeFileSync(VERSION_FILE, read(PREV_FILE));
}

function ensureConfig() {
  if (fs.existsSync(CONFIG)) return;
  const host = process.env.HOST || "0.0.0.0";
  const port = process.env.PORT || "2333";
  const password = crypto.randomBytes(18).toString("base64url");
  fs.writeFileSync(CONFIG, [
    "# RezaletLink config — generated by index.js. See https://rezaletlink.com/docs/configuration/",
    `listen = "${host}:${port}"`,
    `password = "${password}"`,
    "spotify_web = true",
    "",
  ].join("\n"));
  note(`created ${CONFIG} (password printed by RezaletLink at startup)`);
}

let child = null;
let startedAt = 0;
let stopping = false;
let updating = false;
let freshlyUpdated = false;
let restartDelay = 1000;

function start() {
  if (!fs.existsSync(BIN)) {
    note(`No binary at ${BIN}, exiting so the host restarts the launcher.`);
    process.exit(1);
  }
  makeExecutable(BIN);
  ensureConfig();
  let done = false;
  const onDone = (code, sig) => {
    if (done) return;
    done = true;
    child = null;
    if (stopping || updating) return;
    const lived = Date.now() - startedAt;
    note(`RezaletLink exited (${code ?? sig}) after ${Math.round(lived / 1000)}s.`);
    if (freshlyUpdated && lived < 20000 && fs.existsSync(BIN_OLD)) rollback();
    freshlyUpdated = false;
    restartDelay = lived > 60000 ? 1000 : Math.min(restartDelay * 2, 30000);
    note(`restarting in ${restartDelay / 1000}s...`);
    setTimeout(() => { if (!stopping && !child) start(); }, restartDelay);
  };
  child = spawn(BIN, process.argv.slice(2), { cwd: ROOT, stdio: "inherit" });
  startedAt = Date.now();
  child.on("error", (e) => { note(`failed to start: ${e.message}`); onDone(null, e.message); });
  child.on("exit", (code, sig) => onDone(code, sig));
}

function stopChild() {
  return new Promise((resolve) => {
    if (!child) return resolve();
    const c = child;
    let settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve();
    };
    const timer = setTimeout(() => { try { c.kill("SIGKILL"); } catch { /* already gone */ } }, 10000);
    c.once("exit", finish);
    c.once("close", finish);
    try { c.kill("SIGTERM"); } catch { finish(); }
  });
}

let busy = false;
let updateFatal = false;
async function checkForUpdate(initial) {
  if (busy) return;
  busy = true;
  try {
    if (!ASSET) {
      throw new Error(`no binary published for ${process.platform}-${process.arch} ` +
        `(supported: ${Object.values(PLATFORM_ASSETS).join(", ")})`);
    }
    const rel = await latestRelease();
    const tag = rel.tag_name;
    if (tag === read(VERSION_FILE)) return;
    if (tag === read(BAD_FILE)) return;
    await download(rel);
    if (!initial) {
      updating = true;
      await stopChild();
    }
    swapIn(tag);
    freshlyUpdated = true;
    if (!initial) {
      updating = false;
      start();
    }
  } catch (e) {
    if (e.statusCode === 404) updateFatal = true;
    note(`update failed: ${e.message}`);
    try { fs.unlinkSync(BIN_NEW); } catch { /* nothing downloaded */ }
    if (updating) {
      updating = false;
      if (!child && !stopping) start();
    }
  } finally {
    busy = false;
  }
}

for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"]) {
  process.on(sig, async () => {
    if (stopping) return;
    stopping = true;
    await stopChild();
    process.exit(0);
  });
}

(async () => {
  if (!ASSET) {
    note(`unsupported platform ${process.platform}-${process.arch}; ` +
      `no binary published (supported: ${Object.values(PLATFORM_ASSETS).join(", ")})`);
    process.exit(1);
  }
  if (AUTO_UPDATE) {
    for (let attempt = 1; ; attempt++) {
      await checkForUpdate(true);
      if (fs.existsSync(BIN)) break;
      if (updateFatal || attempt >= 5) {
        note("nothing installed and download keeps failing, exiting.");
        process.exit(1);
      }
      note(`retrying download in 5s (attempt ${attempt + 1}/5)...`);
      await sleep(5000);
    }
  }
  start();
  if (AUTO_UPDATE) setInterval(() => checkForUpdate(false), CHECK_MS);
})();
