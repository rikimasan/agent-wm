import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as http from "node:http";
import * as os from "node:os";
import * as path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const REPO = path.resolve(path.dirname(__filename), "..");
const AGENT_HARNESS = path.join(REPO, "bin", "agent-harness");
const BLIND_CHECK = path.join(REPO, "bin", "blind-check");
const HARNESS_HOOK = path.join(REPO, "bin", "harness-hook");

function run(bin, args, opts = {}) {
	return spawnSync(bin, args, { encoding: "utf-8", timeout: 30000, ...opts });
}

function runAsync(bin, args, opts = {}) {
	return new Promise((resolve) => {
		const child = spawn(bin, args, { stdio: ["ignore", "pipe", "pipe"], ...opts });
		let stdout = "";
		let stderr = "";
		child.stdout.on("data", (d) => (stdout += d));
		child.stderr.on("data", (d) => (stderr += d));
		child.on("close", (status) => resolve({ status: status ?? 1, stdout, stderr }));
	});
}

describe("Native Rust agent-harness CLI", () => {
	it("documents primary commands and emits structured status/models/sessions/fleet JSON", () => {
		const help = run(AGENT_HARNESS, ["--help"]);
		assert.equal(help.status, 0, help.stderr);
		assert.match(help.stdout, /agent-harness/);
		assert.match(help.stdout, /profile/);

		const fakeHome = fs.mkdtempSync(path.join(os.tmpdir(), "ah-status-"));
		try {
			const env = { ...process.env, HOME: fakeHome, AGENT_HARNESS_LIVE_HOME: fakeHome, AGENT_HARNESS_HOME: path.join(fakeHome, ".agent-harness") };
			const status = run(AGENT_HARNESS, ["status", "--json"], { env });
			assert.equal(status.status, 0, status.stderr);
			const st = JSON.parse(status.stdout);
			assert.equal(st.runtime, "native-rust");
			assert.ok(Array.isArray(st.runtimes) && st.runtimes.length === 6);

			const models = run(AGENT_HARNESS, ["models", "--json"], { env });
			assert.equal(models.status, 0, models.stderr);
			assert.ok(Array.isArray(JSON.parse(models.stdout).runtimes));

			const fleet = run(AGENT_HARNESS, ["profile", "fleet", "--json"], { env });
			assert.equal(fleet.status, 0, fleet.stderr);
			const fl = JSON.parse(fleet.stdout);
			assert.equal(typeof fl.appSpansCount, "number");
		} finally {
			fs.rmSync(fakeHome, { recursive: true, force: true });
		}
	});

	it("profiles a session JSONL and exports matching JSON, Perfetto trace, and standalone HTML flamechart", () => {
		const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ah-prof-"));
		try {
			const sessionFile = path.join(tmp, "sample-codex.jsonl");
			const lines = [
				JSON.stringify({ _ts: 1700000000000, type: "thread.started", thread_id: "th-demo" }),
				JSON.stringify({ _ts: 1700000001000, type: "item.completed", item: { type: "command_execution", command: "cargo test", exit_code: 0 } }),
				JSON.stringify({ _ts: 1700000002000, type: "turn.completed", usage: { input_tokens: 1500, cached_input_tokens: 500, output_tokens: 200, reasoning_output_tokens: 40 } }),
			];
			fs.writeFileSync(sessionFile, lines.join("\n") + "\n", "utf-8");

			const traceOut = path.join(tmp, "trace.json");
			const htmlOut = path.join(tmp, "flame.html");
			const res = run(AGENT_HARNESS, ["profile", sessionFile, "--json", "--trace-out", traceOut, "--html", htmlOut]);
			assert.equal(res.status, 0, res.stderr);
			const prof = JSON.parse(res.stdout);
			// OpenAI inclusive counts normalized to canonical disjoint buckets: 1500-500=1000 fresh, 500 cached, 200-40=160 out, 40 rsn
			assert.equal(prof.totalTokens.input, 1000);
			assert.equal(prof.totalTokens.cached, 500);
			assert.equal(prof.totalTokens.output, 160);
			assert.equal(prof.totalTokens.reasoning, 40);
			assert.equal(prof.tokenBreakdown.total, 1700);
			assert.ok(fs.existsSync(traceOut));
			const trace = JSON.parse(fs.readFileSync(traceOut, "utf-8"));
			assert.ok(Array.isArray(trace.traceEvents) && trace.traceEvents.length > 0);
			const html = fs.readFileSync(htmlOut, "utf-8");
			assert.match(html, /<!doctype html>/i);
			assert.match(html, /profile-data/);
		} finally {
			fs.rmSync(tmp, { recursive: true, force: true });
		}
	});

	it("installs and uninstalls hooks/symlinks/workbench idempotently without touching user files", () => {
		const fakeHome = fs.mkdtempSync(path.join(os.tmpdir(), "ah-init-"));
		try {
			fs.mkdirSync(path.join(fakeHome, ".claude"), { recursive: true });
			fs.writeFileSync(path.join(fakeHome, ".claude", "CLAUDE.md"), "# User managed\n");
			fs.writeFileSync(
				path.join(fakeHome, ".claude", "settings.json"),
				JSON.stringify({ model: "custom", hooks: { SessionStart: [{ hooks: [{ type: "command", command: "echo user-hook" }] }] } }),
			);
			const env = {
				...process.env,
				HOME: fakeHome,
				AGENT_HARNESS_LIVE_HOME: fakeHome,
				WORKBENCH_DIR: path.join(fakeHome, ".workbench"),
			};

			const inst1 = run(AGENT_HARNESS, ["init", "--runtimes", "agy,claude,codex,pi"], { env });
			assert.equal(inst1.status, 0, inst1.stderr);
			assert.equal(fs.readFileSync(path.join(fakeHome, ".claude", "CLAUDE.md"), "utf-8"), "# User managed\n");
			assert.ok(fs.lstatSync(path.join(fakeHome, ".gemini", "config", "AGENTS.md")).isSymbolicLink());
			assert.ok(fs.existsSync(path.join(fakeHome, ".workbench", "bin", "data-probe")));

			const claudeCfg = JSON.parse(fs.readFileSync(path.join(fakeHome, ".claude", "settings.json"), "utf-8"));
			assert.equal(claudeCfg.model, "custom");
			assert.equal(claudeCfg.hooks.SessionStart.length, 2);
			assert.match(claudeCfg.hooks.SessionStart[1].hooks[0].command, /harness-hook.*session-start --format claude/);

			// Idempotent re-install produces zero duplicates
			const inst2 = run(AGENT_HARNESS, ["init", "--runtimes", "agy,claude,codex,pi"], { env });
			assert.equal(inst2.status, 0, inst2.stderr);
			const claudeCfg2 = JSON.parse(fs.readFileSync(path.join(fakeHome, ".claude", "settings.json"), "utf-8"));
			assert.equal(claudeCfg2.hooks.SessionStart.length, 2);

			// Uninstall preserves user hook and removes owned ones
			const uninst = run(AGENT_HARNESS, ["uninstall", "--runtimes", "agy,claude,codex,pi"], { env });
			assert.equal(uninst.status, 0, uninst.stderr);
			const claudeAfter = JSON.parse(fs.readFileSync(path.join(fakeHome, ".claude", "settings.json"), "utf-8"));
			assert.equal(claudeAfter.hooks.SessionStart.length, 1);
			assert.equal(claudeAfter.hooks.SessionStart[0].hooks[0].command, "echo user-hook");
			assert.equal(fs.existsSync(path.join(fakeHome, ".gemini", "config", "hooks.json")), false);
		} finally {
			fs.rmSync(fakeHome, { recursive: true, force: true });
		}
	});

	it("rejects malformed runtime JSON configs atomically before mutating ~/.workbench", () => {
		const fakeHome = fs.mkdtempSync(path.join(os.tmpdir(), "ah-badjson-"));
		try {
			fs.mkdirSync(path.join(fakeHome, ".claude"), { recursive: true });
			fs.writeFileSync(path.join(fakeHome, ".claude", "settings.json"), "{broken json");
			const env = { ...process.env, HOME: fakeHome, AGENT_HARNESS_LIVE_HOME: fakeHome, WORKBENCH_DIR: path.join(fakeHome, ".workbench") };
			const res = run(AGENT_HARNESS, ["init", "--runtimes", "claude"], { env });
			assert.notEqual(res.status, 0);
			assert.match(res.stderr, /Malformed JSON/);
			assert.equal(fs.existsSync(path.join(fakeHome, ".workbench")), false);
		} finally {
			fs.rmSync(fakeHome, { recursive: true, force: true });
		}
	});
});

describe("Native Rust harness-hook CLI", () => {
	it("runs session-start (agy/claude/codex), post-tool-use, and pre-invocation feedback loop cleanly", () => {
		const tmpWb = fs.mkdtempSync(path.join(os.tmpdir(), "ah-hook-"));
		try {
			fs.mkdirSync(path.join(tmpWb, "bin"), { recursive: true });
			fs.writeFileSync(path.join(tmpWb, "README.md"), "# Workbench\n");
			const env = { ...process.env, WORKBENCH_DIR: tmpWb };
			const convId = `hook-test-${Date.now()}`;

			const agy = run(HARNESS_HOOK, ["session-start"], { input: JSON.stringify({ cwd: REPO }), env });
			assert.equal(agy.status, 0, agy.stderr);
			const agyJson = JSON.parse(agy.stdout);
			assert.match(agyJson.injectSteps[0].systemMessage.systemMessage, /## Live Environment/);

			const claude = run(HARNESS_HOOK, ["session-start", "--format", "claude"], { input: JSON.stringify({ cwd: REPO }), env });
			assert.equal(claude.status, 0, claude.stderr);
			assert.equal(JSON.parse(claude.stdout).hookSpecificOutput.hookEventName, "SessionStart");

			const codex = run(HARNESS_HOOK, ["session-start", "--format", "codex"], { input: JSON.stringify({ cwd: REPO }), env });
			assert.equal(codex.status, 0, codex.stderr);
			assert.ok(!codex.stdout.trimStart().startsWith("{"));
			assert.match(codex.stdout, /## Live Environment/);

			const post = run(HARNESS_HOOK, ["post-tool-use"], {
				input: JSON.stringify({
					conversationId: convId,
					toolCall: { args: { BypassSandbox: true, CommandLine: "git add . && git commit -m ok" } },
				}),
				env,
			});
			assert.equal(post.status, 0, post.stderr);
			assert.deepEqual(JSON.parse(post.stdout), {});

			const pre = run(HARNESS_HOOK, ["pre-invocation"], { input: JSON.stringify({ conversationId: convId }), env });
			assert.equal(pre.status, 0, pre.stderr);
			assert.match(JSON.parse(pre.stdout).injectSteps[0].systemMessage.systemMessage, /Permission Escalation Feedback/);
		} finally {
			fs.rmSync(tmpWb, { recursive: true, force: true });
		}
	});
});

describe("Native Rust blind-check CLI", () => {
	it("enforces retired modes, validates surface/user args, and executes dry-run with cross-family selection", () => {
		const help = run(BLIND_CHECK, ["--help"]);
		assert.equal(help.status, 0, help.stderr);
		assert.match(help.stdout, /blind-check surface/);
		assert.match(help.stdout, /blind-check user/);

		for (const retired of ["ui", "repo", "artifact"]) {
			const r = run(BLIND_CHECK, [retired]);
			assert.equal(r.status, 2, `retired mode ${retired} must exit 2`);
		}

		// User dry-run with explicit runtime & model
		const dry = run(BLIND_CHECK, ["user", "--dir", REPO, "--runtime", "codex", "--model", "gpt-6.1-terra", "--dry-run"]);
		assert.equal(dry.status, 0, dry.stderr);
		const parsed = JSON.parse(dry.stdout);
		assert.equal(parsed.ok, true);
		assert.equal(parsed.dryRun, true);
		assert.equal(parsed.runtime, "codex");
		assert.equal(parsed.model, "gpt-6.1-terra");
		assert.equal(parsed.selectionReason, "explicit");

		// Surface dry-run validation
		const surfDry = run(BLIND_CHECK, ["surface", "--url", "http://127.0.0.1:4173", "--task", "Click submit", "--dry-run"]);
		assert.equal(surfDry.status, 0, surfDry.stderr);
		assert.equal(JSON.parse(surfDry.stdout).mode, "surface");

		const badSurf = run(BLIND_CHECK, ["surface", "--url", "http://127.0.0.1:4173", "--cmd", "top", "--task", "x"]);
		assert.equal(badSurf.status, 2);

		// Corrupt --tasks-file JSON exits 2 cleanly
		const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ah-bc-"));
		try {
			const badFile = path.join(tmp, "bad.json");
			fs.writeFileSync(badFile, "{not json");
			const badRes = run(BLIND_CHECK, ["user", "--dir", REPO, "--tasks-file", badFile, "--json"]);
			assert.equal(badRes.status, 2);
			assert.equal(JSON.parse(badRes.stdout).ok, false);
		} finally {
			fs.rmSync(tmp, { recursive: true, force: true });
		}
	});
});

describe("Native Rust agent-harness wm HTTP client", () => {
	it("queries status and sends actions to an HTTP agent-wm endpoint", async (t) => {
		const seen = [];
		const server = http.createServer((req, res) => {
			if (req.url === "/state.json") {
				res.writeHead(200, { "content-type": "application/json" });
				res.end(JSON.stringify({ width: 800, height: 600, frameSeq: 7, layout: "graph", windows: [] }));
				return;
			}
			if (req.url === "/frame.png") {
				res.writeHead(200, { "content-type": "image/png" });
				res.end(Buffer.from([0x89, 0x50, 0x4e, 0x47]));
				return;
			}
			if (req.url === "/act" && req.method === "POST") {
				let body = "";
				req.on("data", (c) => (body += c));
				req.on("end", () => {
					const parsed = JSON.parse(body);
					seen.push(parsed);
					res.writeHead(200, { "content-type": "application/json" });
					res.end(JSON.stringify({ ok: true, op: parsed.op, frameSeq: 8, windows: [] }));
				});
				return;
			}
			res.writeHead(404).end();
		});
		try {
			await new Promise((resolve, reject) => server.once("error", reject).listen(0, "127.0.0.1", resolve));
		} catch (e) {
			t.skip(`loopback listen blocked: ${e.message}`);
			return;
		}
		const port = server.address().port;
		const fakeHome = fs.mkdtempSync(path.join(os.tmpdir(), "ah-wm-"));
		try {
			const wmDir = path.join(fakeHome, "wm");
			fs.mkdirSync(wmDir, { recursive: true });
			fs.writeFileSync(
				path.join(wmDir, "mock.json"),
				JSON.stringify({
					name: "mock",
					backend: "native",
					port,
					url: `http://127.0.0.1:${port}`,
					size: "800x600",
					layout: "graph",
					createdAt: "2026-11-30T00:00:00Z",
				}),
			);
			const env = { ...process.env, AGENT_HARNESS_HOME: fakeHome };
			const st = await runAsync(AGENT_HARNESS, ["wm", "status", "--name", "mock", "--json"], { env });
			assert.equal(st.status, 0, st.stderr);
			const stJson = JSON.parse(st.stdout);
			if (!stJson.active) {
				const probe = await runAsync(AGENT_HARNESS, ["wm", "act", "--name", "mock", "status"], { env });
				if (/Operation not permitted|connect failed/i.test(probe.stderr)) {
					t.skip("loopback connect blocked by sandbox");
					return;
				}
			}
			assert.equal(stJson.active, true);
			assert.equal(stJson.state.frameSeq, 7);

			const shot = path.join(fakeHome, "shot.png");
			const act = await runAsync(AGENT_HARNESS, ["wm", "act", "--name", "mock", "--out", shot, "click", "120", "40"], { env });
			assert.equal(act.status, 0, act.stderr);
			assert.ok(seen.some((m) => m.op === "click" && m.x === 120 && m.y === 40));
			assert.ok(fs.existsSync(shot));
		} finally {
			server.close();
			fs.rmSync(fakeHome, { recursive: true, force: true });
		}
	});
});
