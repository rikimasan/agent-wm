import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const REPO = path.resolve(path.dirname(__filename), "..");

describe("Packaging & repository hygiene invariants", () => {
	it("ships ONLY clean product surface with zero leaked prototypes and zero personal paths", () => {
		assert.equal(fs.existsSync(path.join(REPO, "README.md")), true, "root README.md must exist");

		// Scan product source directories for hardcoded personal paths
		const personalRe = /\/Users\/[a-zA-Z0-9._-]+\/|\/home\/(?!agent\b)[a-zA-Z0-9._-]+\/|C:\\Users\\[^\\]+\\/g;
		const hits = [];
		// Only what git tracks is published; ignored local state (e.g. sandbox/.agy-auth) is not.
		const dirs = ["bin", "crates", "wm", "macos", "extensions", "sandbox", "test"];
		const tracked = spawnSync("git", ["-C", REPO, "ls-files", "-z", "--", ...dirs], { encoding: "utf-8" });
		assert.equal(tracked.status, 0, tracked.stderr);
		{
			for (const file of tracked.stdout.split("\0").filter(Boolean).map((f) => path.join(REPO, f))) {
				const text = fs.readFileSync(file, "utf-8");
				const lines = text.split("\n");
				for (let i = 0; i < lines.length; i++) {
					const m = lines[i].match(personalRe);
					if (m) {
						hits.push({ file: path.relative(REPO, file), line: i + 1, match: m[0] });
					}
				}
			}
		}
		assert.deepEqual(hits, [], `found personal path leaks: ${JSON.stringify(hits)}`);

		// Verify npm pack --dry-run ships zero legacy/eval files
		const pack = spawnSync("npm", ["pack", "--dry-run", "--json"], { cwd: REPO, encoding: "utf-8" });
		assert.equal(pack.status, 0, pack.stderr);
		const packJson = JSON.parse(pack.stdout);
		const files = (packJson[0]?.files || []).map((f) => f.path);
		assert.ok(files.length > 0, "npm pack --dry-run must list shipped files");
		const forbidden = /(^evals\/|mtplx|extensions\/kb|extensions\/mesh|exp-worker|pi-tree|pw-python|ask-mcp|install-live|link-pi|APPEND_SYSTEM|DESIGN\.md)/i;
		const leaked = files.filter((f) => forbidden.test(f));
		assert.deepEqual(leaked, [], `leaked legacy/eval files in npm pack: ${leaked.join(", ")}`);

		// Every declared package.json bin target exists, has a valid shebang, and is git-tracked
		const pkg = JSON.parse(fs.readFileSync(path.join(REPO, "package.json"), "utf-8"));
		for (const [name, relPath] of Object.entries(pkg.bin || {})) {
			const full = path.join(REPO, relPath);
			assert.ok(fs.existsSync(full), `missing bin target for ${name}: ${relPath}`);
			assert.ok(fs.readFileSync(full, "utf-8").startsWith("#!/usr/bin/env "), `${relPath} missing env shebang`);
			const ignored = spawnSync("git", ["-C", REPO, "check-ignore", "-q", relPath]);
			assert.notEqual(ignored.status, 0, `${relPath} is ignored by .gitignore!`);
		}
	});
});
