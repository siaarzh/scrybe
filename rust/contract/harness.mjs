// Runs either build of scrybe from the outside: a throwaway git repo, a throwaway data dir, a fake
// embedding endpoint, the tiny client talking to a real server, and the command line.
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import https from "node:https";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";

const fromEnv = (name) => {
  const raw = process.env[name];
  if (!raw) throw new Error(`${name} must be set: see rust/contract/README.md`);
  return JSON.parse(raw);
};

export const BUILD = process.env.SCRYBE_CONTRACT_BUILD ?? "rust";
export const SERVER = fromEnv("SCRYBE_CONTRACT_SERVER");
export const CLI = fromEnv("SCRYBE_CONTRACT_CLI");
export const RELAY = fromEnv("SCRYBE_CONTRACT_RELAY");
export const DIM = 8;

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function until(cond, ms = 30_000, what = "condition") {
  const end = Date.now() + ms;
  for (;;) {
    const v = await cond();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await sleep(100);
  }
}

export function vectorFor(text) {
  const d = createHash("sha256").update(text).digest();
  const v = Array.from(d.subarray(0, DIM), (b) => b / 255);
  const n = Math.hypot(...v) || 1;
  return v.map((x) => x / n);
}

/**
 * An OpenAI-compatible endpoint whose vectors depend only on the text, answering after `delayMs`. `refuse(n)` may
 * turn the nth request away with `{ code, headers }`; `tls` is the key and certificate to serve HTTPS with. While
 * `gate.hold` is a promise, requests wait for it, and `gate.waiting` counts them.
 */
export async function fakeEmbedder({ delayMs = 0, refuse, edit = (data) => data, tls } = {}) {
  const log = [];
  const gate = { hold: null, waiting: 0 };
  const answer = (req, res) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", async () => {
      if (delayMs) await sleep(delayMs);
      if (gate.hold) {
        gate.waiting++;
        await gate.hold;
        gate.waiting--;
      }
      const body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
      const input = Array.isArray(body.input) ? body.input : [body.input];
      log.push({ at: Date.now(), auth: req.headers.authorization, agent: req.headers["user-agent"], organization: req.headers["openai-organization"], project: req.headers["openai-project"], n: input.length, encoding: body.encoding_format });
      const refusal = refuse?.(log.length);
      if (refusal) {
        res.writeHead(refusal.code, { "Content-Type": "application/json", ...refusal.headers });
        res.end(JSON.stringify({ error: { message: "try again later" } }));
        return;
      }
      const data = edit(input.map((t, index) => {
        const vec = vectorFor(t);
        const embedding = body.encoding_format === "base64" ? Buffer.from(new Float32Array(vec).buffer).toString("base64") : vec;
        return { object: "embedding", index, embedding };
      }));
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ object: "list", model: body.model, data, usage: { prompt_tokens: 1, total_tokens: 1 } }));
    });
  };
  const server = tls ? https.createServer(tls, answer) : http.createServer(answer);
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { url: `${tls ? "https" : "http"}://127.0.0.1:${server.address().port}/v1`, log, gate, close: () => server.close() };
}

/** A score that depends only on the query and the document. */
export function rerankScoreFor(query, doc) {
  return createHash("sha256").update(`${query}\n${doc}`).digest()[0] / 255;
}

/** A Voyage-style rerank endpoint. Replies best first, as real ones do, so the caller must use `index`. */
export async function fakeReranker({ status = 200 } = {}) {
  const log = [];
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => {
      const body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
      log.push({ auth: req.headers.authorization, agent: req.headers["user-agent"], contentType: req.headers["content-type"], url: req.url, body });
      if (status !== 200) {
        res.writeHead(status, { "Content-Type": "text/plain" });
        res.end("reranker is down");
        return;
      }
      const data = body.documents.map((d, index) => ({ index, relevance_score: rerankScoreFor(body.query, d) }));
      data.sort((a, b) => b.relevance_score - a.relevance_score);
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ object: "list", data, model: body.model }));
    });
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { url: `http://127.0.0.1:${server.address().port}/v1/rerank`, log, close: () => server.close() };
}

export const LOCAL_MODEL = "Xenova/multilingual-e5-small";

/**
 * Serves a stand-in for the local model's four files at `<host>/<model>/resolve/main/<file>`. The weights
 * are 3 MB of noise sent in slow pieces, so a download can be watched; `dropFirst` cuts the first weights
 * request off halfway.
 */
export async function fakeModelHost({ dropFirst = false, pieceDelayMs = 40 } = {}) {
  const weights = Buffer.alloc(3_000_000);
  for (let i = 0; i < weights.length; i++) weights[i] = (i * 2654435761) >>> 24;
  const files = { "onnx/model_quantized.onnx": weights, "tokenizer.json": Buffer.from("{}"), "tokenizer_config.json": Buffer.from("{}"), "config.json": Buffer.from('{"model_type":"bert"}') };
  const log = [];
  const agents = [];
  let dropped = false;
  const server = http.createServer(async (req, res) => {
    const prefix = `/${LOCAL_MODEL}/resolve/main/`;
    const file = req.url.startsWith(prefix) ? req.url.slice(prefix.length) : null;
    log.push(file ?? req.url);
    agents.push(req.headers["user-agent"]);
    const body = file && files[file];
    if (!body) { res.writeHead(404); res.end(); return; }
    res.writeHead(200, { "Content-Type": "application/octet-stream", "Content-Length": body.length });
    const drop = dropFirst && !dropped && file.endsWith(".onnx");
    if (drop) dropped = true;
    const piece = 100_000;
    for (let at = 0; at < body.length; at += piece) {
      if (drop && at >= body.length / 2) { res.destroy(); return; }
      res.write(body.subarray(at, at + piece));
      if (body.length > piece) await sleep(pieceDelayMs);
    }
    res.end();
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { url: `http://127.0.0.1:${server.address().port}`, files, log, agents, close: () => server.close() };
}

/** Points a world at the local model, as the first-run starter config does. */
export function useLocalModel(world) {
  const preset = { provider: "local", model: LOCAL_MODEL, prompt_template: { query: "query: ", passage: "passage: " }, max_input_tokens: 512 };
  const config = { schema_version: 1, embedding_presets: { "local-default-code": preset, "local-default-text": preset }, assignments: { code_preset: "local-default-code", text_preset: "local-default-text" } };
  writeFileSync(join(world.data, "config.json"), JSON.stringify(config, null, 2));
  // Marked as up to date, or a server would index every source as it starts.
  const path = join(world.data, "projects.json");
  const projects = JSON.parse(readFileSync(path, "utf8"));
  for (const source of projects.flatMap((p) => p.sources)) source.embedding_schema_version ??= 2;
  writeFileSync(path, JSON.stringify(projects, null, 2));
}

export const GITLAB_TOKEN = "contract-gitlab-token";
export const GITLAB_PROJECT = "demo/tracker";

/** A minimal GitLab issues API: list, one issue and its notes, 100 per page, `updated_after`, bearer auth. Answers wait for `state.hold`. */
export async function fakeGitlab({ token = GITLAB_TOKEN } = {}) {
  const state = { issues: [], notes: {}, log: [], hold: null };
  const server = http.createServer(async (req, res) => {
    state.log.push({ url: req.url, auth: req.headers.authorization, agent: req.headers["user-agent"], contentType: req.headers["content-type"] });
    await state.hold;
    const send = (code, body) => {
      res.writeHead(code, { "Content-Type": "application/json" });
      res.end(JSON.stringify(body));
    };
    if (req.headers.authorization !== `Bearer ${token}`) return send(401, { message: "401 Unauthorized" });
    const url = new URL(req.url, "http://localhost");
    const project = url.pathname.match(/^\/api\/v4\/projects\/([^/]+)$/);
    if (project) return decodeURIComponent(project[1]) === GITLAB_PROJECT ? send(200, { id: 1, path_with_namespace: GITLAB_PROJECT }) : send(404, { message: "404 Project Not Found" });
    const m = url.pathname.match(/^\/api\/v4\/projects\/([^/]+)\/issues(?:\/(\d+)(\/notes)?)?$/);
    if (!m || decodeURIComponent(m[1]) !== GITLAB_PROJECT) return send(404, { message: "404 Not Found" });
    const page = (all) => {
      const per = Number(url.searchParams.get("per_page") ?? 20);
      const n = Number(url.searchParams.get("page") ?? 1);
      return all.slice((n - 1) * per, n * per);
    };
    if (m[2] === undefined) {
      const since = url.searchParams.get("updated_after");
      return send(200, page(state.issues.filter((i) => since === null || Date.parse(i.updated_at) >= Date.parse(since))));
    }
    const issue = state.issues.find((i) => i.iid === Number(m[2]));
    if (!issue) return send(404, { message: "404 Not found" });
    return send(200, m[3] ? page(state.notes[issue.iid] ?? []) : issue);
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { url: `http://127.0.0.1:${server.address().port}`, state, close: () => server.close() };
}

export const GITHUB_TOKEN = "contract-github-token";
export const GITHUB_PROJECT = "acme/widgets";

/** A minimal GitHub issues API: list (pull requests included), one issue and its comments, 100 per page, `since`, bearer auth. `intercept(url)` may answer instead. */
export async function fakeGithub({ token = GITHUB_TOKEN } = {}) {
  const state = { issues: [], comments: {}, log: [], intercept: null };
  const server = http.createServer((req, res) => {
    state.log.push({ url: req.url, auth: req.headers.authorization, agent: req.headers["user-agent"], accept:req.headers.accept, version: req.headers["x-github-api-version"] });
    const send = (code, body, headers = {}) => {
      res.writeHead(code, { "Content-Type": "application/json", ...headers });
      res.end(JSON.stringify(body));
    };
    const forced = state.intercept?.(req.url);
    if (forced) return send(forced.code, forced.body ?? { message: "pushed back" }, forced.headers);
    if (req.headers.authorization !== `Bearer ${token}`) return send(401, { message: "Bad credentials" });
    const url = new URL(req.url, "http://localhost");
    if (url.pathname === "/user") return send(200, { login: "alice" });
    const m = url.pathname.match(/^\/repos\/([^/]+\/[^/]+)\/issues(?:\/(\d+)(\/comments)?)?$/);
    if (!m || m[1] !== GITHUB_PROJECT) return send(404, { message: "Not Found" });
    const page = (all) => {
      const per = Number(url.searchParams.get("per_page") ?? 30);
      const n = Number(url.searchParams.get("page") ?? 1);
      return all.slice((n - 1) * per, n * per);
    };
    if (m[2] === undefined) {
      const since = url.searchParams.get("since");
      return send(200, page(state.issues.filter((i) => since === null || Date.parse(i.updated_at) >= Date.parse(since))));
    }
    const issue = state.issues.find((i) => i.number === Number(m[2]));
    if (!issue) return send(404, { message: "Not Found" });
    return send(200, m[3] ? page(state.comments[issue.number] ?? []) : issue);
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { url: `http://127.0.0.1:${server.address().port}`, state, close: () => server.close() };
}

export const FORGEJO_TOKEN = "contract-forgejo-token";
export const FORGEJO_PROJECT = "acme/widgets";

/** A minimal Forgejo / Gitea API under /api/v1: the repository, the issue list (pull requests included), one issue, its comments unpaginated, `limit`/`page` capped at 50, `since`, `token` auth. `intercept(url)` may answer instead. */
export async function fakeForgejo({ token = FORGEJO_TOKEN } = {}) {
  const state = { issues: [], comments: {}, log: [], intercept: null };
  const server = http.createServer((req, res) => {
    state.log.push({ url: req.url, auth: req.headers.authorization, accept: req.headers.accept });
    const send = (code, body, headers = {}) => {
      res.writeHead(code, { "Content-Type": "application/json", ...headers });
      res.end(JSON.stringify(body));
    };
    const forced = state.intercept?.(req.url);
    if (forced) return send(forced.code, forced.body ?? { message: "pushed back" }, forced.headers);
    if (req.headers.authorization !== `token ${token}`) return send(401, { message: "token is required" });
    const url = new URL(req.url, "http://localhost");
    const m = url.pathname.match(/^\/api\/v1\/repos\/([^/]+\/[^/]+)(\/issues(?:\/(\d+)(\/comments)?)?)?$/);
    if (!m || m[1] !== FORGEJO_PROJECT) return send(404, { message: "Not Found" });
    if (m[2] === undefined) return send(200, { full_name: FORGEJO_PROJECT });
    if (m[3] === undefined) {
      const since = url.searchParams.get("since");
      const limit = Math.min(Number(url.searchParams.get("limit") ?? 30), 50);
      const n = Number(url.searchParams.get("page") ?? 1);
      const all = state.issues.filter((i) => since === null || Date.parse(i.updated_at) >= Date.parse(since));
      return send(200, all.slice((n - 1) * limit, n * limit));
    }
    const issue = state.issues.find((i) => i.number === Number(m[3]));
    if (!issue) return send(404, { message: "Not Found" });
    return send(200, m[4] ? (state.comments[issue.number] ?? []) : issue);
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { url: `http://127.0.0.1:${server.address().port}`, state, close: () => server.close() };
}

export const FILES = {
  "src/widget.ts": "export function frobnicateWidget(size: number): number {\n  // widens the widget by a fixed margin\n  return size + 12;\n}\n\nexport class WidgetStore {\n  count = 0;\n  addWidget(): number {\n    this.count += 1;\n    return this.count;\n  }\n}\n",
  "src/gadget.py": "def calibrate_gadget(level):\n    \"\"\"Sets the gadget to a level.\"\"\"\n    return level * 3\n\n\nclass GadgetRack:\n    def mount(self, gadget):\n        return gadget\n",
  "docs/skipped.txt": "not a language scrybe indexes\n",
  "notes/ignored.ts": "export function shouldNeverBeFound() { return 1; }\n",
  ".gitignore": "notes/\n",
};

function git(cwd, ...args) {
  const identity = ["-c", "user.name=contract", "-c", "user.email=contract@example.invalid", "-c", "core.hooksPath=/dev/null", "-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"];
  return execFileSync("git", [...identity, ...args], { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim();
}

export function makeRepo(root) {
  mkdirSync(root, { recursive: true });
  git(root, "init", "-q");
  for (const [rel, text] of Object.entries(FILES)) {
    mkdirSync(join(root, rel, ".."), { recursive: true });
    writeFileSync(join(root, rel), text);
  }
  git(root, "add", "-f", "src", "docs", ".gitignore");
  git(root, "commit", "-q", "-m", "first");
  git(root, "branch", "side");
  git(root, "checkout", "-q", "side");
  writeFileSync(join(root, "src/side_only.ts"), "export function onlyOnTheSideBranch() { return 42; }\n");
  git(root, "add", "src/side_only.ts");
  git(root, "commit", "-q", "-m", "side");
  git(root, "checkout", "-q", "-");
  return { main: git(root, "rev-parse", "--abbrev-ref", "HEAD"), git: (...a) => git(root, ...a) };
}

/** Everything one test group needs. `stop()` leaves nothing running. */
export async function makeWorld({ embedder, serverEnv = {}, pinned, withOrigin = false, extraSources = [] } = {}) {
  const dir = mkdtempSync(join(tmpdir(), "scrybe-contract-"));
  const fake = embedder ?? (await fakeEmbedder());
  const repo = join(dir, "repo");
  const data = join(dir, "data");
  mkdirSync(data);
  const repoInfo = makeRepo(repo);
  // A second clone stands in for the remote, so a fetch has something real to find.
  const origin = join(dir, "origin");
  if (withOrigin) {
    execFileSync("git", ["clone", "-q", "--no-hardlinks", repo, origin], { stdio: "ignore" });
    repoInfo.git("remote", "add", "origin", origin);
    git(origin, "checkout", "-q", "side");
    repoInfo.git("fetch", "-q", "origin");
  }
  const presets = { fake: { provider: "custom", model: "fake-model", dim: DIM, base_url: fake.url, credentials: "${CONTRACT_EMBED_KEY}" } };
  writeFileSync(join(data, "config.json"), JSON.stringify({ schema_version: 1, embedding_presets: presets, assignments: { code_preset: "fake", text_preset: "fake" } }, null, 2));
  const source = { source_id: "primary", source_config: { type: "code", root_path: repo, languages: [] }, ...(pinned ? { pinned_branches: pinned } : {}) };
  writeFileSync(join(data, "projects.json"), JSON.stringify([{ id: "demo", description: "A demo", sources: [source, ...extraSources] }], null, 2));
  const env = {
    ...process.env,
    SCRYBE_DATA_DIR: data,
    CONTRACT_EMBED_KEY: "contract-key",
    SCRYBE_DAEMON_CGROUP_MAX_MB: "0",
    SCRYBE_DAEMON_NO_FETCH: "1",
    SCRYBE_DAEMON_NO_TICKET_FETCH: "1",
    SCRYBE_AUTO_GC: "false",
    SCRYBE_DAEMON_KEEP_ALIVE: "1",
    // A busy machine must not hold the jobs up.
    SCRYBE_HOST_BRAKE: "0",
    ...serverEnv,
  };
  for (const k of ["SCRYBE_DAEMON_MCP_HTTP", "SCRYBE_DAEMON_PORT", "SCRYBE_NO_AUTO_DAEMON"]) delete env[k];

  const cliEnv = { ...env, SCRYBE_NO_AUTO_DAEMON: "1" };
  // Asynchronous, because the fake embedder lives in this process and has to keep answering.
  const CLI_TIMEOUT_MS = Number(process.env.SCRYBE_CONTRACT_CLI_TIMEOUT_MS) || 90_000;
  const run = (input, args, runEnv = cliEnv, cwd = dir) => new Promise((resolve, reject) => {
    const p = spawn(CLI[0], [...CLI.slice(1), ...args], { env: runEnv, cwd, windowsHide: true, stdio: [input === undefined ? "ignore" : "pipe", "pipe", "pipe"] });
    let stdout = "", stderr = "", done = false;
    p.stdout.on("data", (d) => { stdout += d; });
    p.stderr.on("data", (d) => { stderr += d; });
    if (input !== undefined) p.stdin.end(input);
    const finish = (status) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      resolve({ status, stdout, stderr });
    };
    // A hung command fails its test with what it printed, instead of holding up the whole run.
    const timer = setTimeout(() => {
      if (done) return;
      done = true;
      // A hung command may ignore a polite stop, and would spin on after the run.
      p.kill("SIGKILL");
      reject(new Error(`scrybe ${args.join(" ")} did not finish in ${CLI_TIMEOUT_MS / 1000} s\nstdout: ${stdout}\nstderr: ${stderr}`));
    }, CLI_TIMEOUT_MS);
    p.on("close", finish);
    // A server the command started must not keep its output pipes open: callers that read them would hang.
    p.on("exit", () => setTimeout(() => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      reject(new Error(`scrybe ${args.join(" ")} exited but its output pipes stayed open (a child inherited them)\nstdout: ${stdout}\nstderr: ${stderr}`));
    }, 5000));
  });
  const cli = (...args) => run(undefined, args);
  /** Like `cli`, run from `cwd`. */
  const cliAt = (cwd, ...args) => run(undefined, args, cliEnv, cwd);
  /** Like `cli`, with extra environment variables. */
  const cliWith = (extra, ...args) => run(undefined, args, { ...cliEnv, ...extra });
  /** Like `cli`, with `input` on standard input. */
  const cliInput = (input, ...args) => run(input, args);
  /** Like `cli`, but free to use a running server, as the command line is outside the harness. */
  const cliLive = (...args) => run(undefined, args, env);
  /** Runs with only these variables plus what any process needs, so nothing of the host's leaks into what is checked. */
  const cliBare = (vars, ...args) => {
    const bare = {};
    for (const k of ["PATH", "HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "SYSTEMROOT", "SystemRoot", "TEMP", "TMP", "TMPDIR", "SCRYBE_DATA_DIR", "CONTRACT_EMBED_KEY", "SCRYBE_DAEMON_CGROUP_MAX_MB", "SCRYBE_DAEMON_NO_FETCH", "SCRYBE_DAEMON_NO_TICKET_FETCH", "SCRYBE_AUTO_GC", "SCRYBE_DAEMON_KEEP_ALIVE"]) {
      if (env[k] !== undefined) bare[k] = env[k];
    }
    return run(undefined, args, { ...bare, ...vars });
  };
  const clients = [];
  const world = {
    dir, data, repo, origin, env, fake, cli, cliAt, cliWith, cliInput, cliLive, cliBare, main: repoInfo.main, git: repoInfo.git, originGit: (...a) => git(origin, ...a),
    pidfile() {
      try { return JSON.parse(readFileSync(join(data, "daemon.pid"), "utf8")); } catch { return null; }
    },
    async health() {
      const pf = world.pidfile();
      if (!pf) return null;
      try {
        const r = await fetch(`http://127.0.0.1:${pf.port}/health`, { signal: AbortSignal.timeout(2000) });
        return r.ok ? await r.json() : null;
      } catch { return null; }
    },
    /** Whether nothing runs or waits in the server's queue, jobs it started itself included. */
    async idleQueue() {
      const r = await fetch(`http://127.0.0.1:${world.pidfile().port}/status`, { signal: AbortSignal.timeout(5000) });
      const { queue } = await r.json();
      return queue.active + queue.pending === 0;
    },
    /** Records in the server log with this event name. */
    logged(event) {
      let text = "";
      try { text = readFileSync(join(data, "daemon-log.jsonl"), "utf8"); } catch { /* no log yet */ }
      return text.split("\n").filter(Boolean).map((l) => JSON.parse(l)).filter((r) => r.event === event);
    },
    async index(...extra) {
      const r = await cli("index", "-P", "demo", "-S", "primary", ...extra);
      if (r.status !== 0) throw new Error(`index failed (${r.status}): ${r.stderr}${r.stdout}`);
      return r;
    },
    client(opts) {
      const c = new Client(env, opts);
      clients.push(c);
      return c;
    },
    /** Quits every client, kills the server and clears its pidfile, so nothing can answer or restart it. */
    async killServer() {
      for (const c of clients) c.close();
      clients.length = 0;
      await sleep(200);
      const pf = world.pidfile();
      if (pf) { try { process.kill(pf.pid, "SIGKILL"); } catch { /* gone */ } }
      await sleep(300);
      rmSync(join(data, "daemon.pid"), { force: true });
    },
    async stop() {
      for (const c of clients) c.close();
      await sleep(100);
      const pf = world.pidfile();
      if (pf) { try { process.kill(pf.pid, "SIGKILL"); } catch { /* gone */ } }
      if (!embedder) fake.close();
      await sleep(300);
      try { rmSync(dir, { recursive: true, force: true, maxRetries: 5 }); } catch { /* Windows can hold a closing file */ }
    },
  };
  return world;
}

/** The tiny client over stdio, starting the server named by this run, or another `command` that serves stdio. */
export class Client {
  constructor(env, { start = SERVER, command = [...RELAY, "--start", ...start], extraEnv = {}, keepErrors = false } = {}) {
    this.p = spawn(command[0], command.slice(1), { env: { ...env, ...extraEnv }, stdio: ["pipe", "pipe", keepErrors ? "pipe" : "ignore"], windowsHide: true });
    this.errors = "";
    this.p.stderr?.on("data", (d) => { this.errors += d; });
    this.pending = new Map();
    this.notes = [];
    this.next = 0;
    createInterface({ input: this.p.stdout }).on("line", (line) => {
      const m = JSON.parse(line);
      if (m.id !== undefined && this.pending.has(m.id)) {
        this.pending.get(m.id)(m);
        this.pending.delete(m.id);
      } else if (m.id === undefined) {
        this.notes.push(m.method);
      }
    });
  }
  rpc(method, params = {}, ms = 120_000) {
    const id = ++this.next;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`no answer to ${method}`)), ms);
      this.pending.set(id, (m) => { clearTimeout(timer); resolve(m); });
      this.p.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    });
  }
  raw(line) { this.p.stdin.write(line + "\n"); }
  async hello(protocolVersion = "2025-06-18") {
    const m = await this.rpc("initialize", { protocolVersion, capabilities: {}, clientInfo: { name: "contract", version: "1" } });
    this.raw(JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }));
    return m;
  }
  async toolNames() {
    const m = await this.rpc("tools/list");
    return m.result.tools.map((t) => t.name);
  }
  /** Returns { value, isError, text }. value is the parsed JSON, if it parses. */
  async call(name, args = {}) {
    const m = await this.rpc("tools/call", { name, arguments: args });
    if (m.error) return { rpcError: m.error };
    const text = m.result.content[0].text;
    let value;
    try { value = JSON.parse(text); } catch { /* plain text */ }
    return { value, text, isError: m.result.isError === true };
  }
  close() {
    try { this.p.stdin.end(); } catch { /* gone */ }
    setTimeout(() => { try { this.p.kill(); } catch { /* gone */ } }, 3000).unref();
  }
}
