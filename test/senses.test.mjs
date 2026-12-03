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
const DATA_PROBE = path.join(REPO, "bin", "data-probe");

function runBin(binPath, args) {
	if (fs.readFileSync(binPath, "utf-8").startsWith("#!/usr/bin/env node")) {
		return spawnSync(process.execPath, [binPath, ...args], { encoding: "utf-8", timeout: 30000 });
	}
	return spawnSync(binPath, args, { encoding: "utf-8", timeout: 30000 });
}

function runBinAsync(binPath, args) {
	return new Promise((resolve) => {
		const child = spawn(process.execPath, [binPath, ...args], { stdio: ["ignore", "pipe", "pipe"] });
		let stdout = "";
		let stderr = "";
		const timer = setTimeout(() => {
			child.kill("SIGKILL");
		}, 30000);
		child.stdout.on("data", (d) => (stdout += d));
		child.stderr.on("data", (d) => (stderr += d));
		child.on("close", (status) => {
			clearTimeout(timer);
			resolve({ status: status ?? 1, stdout, stderr });
		});
	});
}

describe("data-probe shipped sense", () => {
	it("prints help on --help and exits 2 on invalid args", () => {
		const help = runBin(DATA_PROBE, ["--help"]);
		assert.equal(help.status, 0);
		assert.match(help.stdout, /data-probe/);

		const missing = runBin(DATA_PROBE, []);
		assert.equal(missing.status, 2);

		const badFmt = runBin(DATA_PROBE, ["--format", "xml", "README.md"]);
		assert.equal(badFmt.status, 2);
	});

	it("profiles messy CSV with UTF-8 BOM, quoted commas, mixed currency formats, late null, and ragged row", () => {
		const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "data-probe-csv-"));
		try {
			const csvPath = path.join(tmp, "messy.csv");
			const lines = ["id,desc,amount,unit"];
			for (let i = 1; i <= 26; i++) {
				const amount =
					i === 1 ? '"$1,234.56"' : i === 2 ? '"(45.00)"' : i === 3 ? "-12.50" : i === 4 ? "EUR 99.00" : String(i * 10);
				const unit = i === 25 ? "" : "USD";
				if (i === 12) {
					// Ragged row with only 3 columns
					lines.push(`${i},"Item, with comma",${amount}`);
				} else {
					lines.push(`${i},"Item ${i}, ""quoted""",${amount},${unit}`);
				}
			}
			const bom = Buffer.from([0xef, 0xbb, 0xbf]);
			fs.writeFileSync(csvPath, Buffer.concat([bom, Buffer.from(lines.join("\r\n"), "utf-8")]));

			const res = runBin(DATA_PROBE, [csvPath, "--json"]);
			assert.equal(res.status, 0, res.stderr);
			const parsed = JSON.parse(res.stdout);
			assert.equal(parsed.ok, true);
			const file = parsed.files[0];
			assert.equal(file.format, "csv");
			assert.equal(file.rowCount, 26);

			// Ragged row detected at physical line 13 (header is line 1, data row 12 is line 13)
			assert.equal(file.raggedRows.count, 1);
			assert.equal(file.raggedRows.expectedCols, 4);
			assert.equal(file.raggedRows.sampleRows[0].row, 13);
			assert.equal(file.raggedRows.sampleRows[0].cols, 3);

			// Column stats
			const amountCol = file.columns.find((c) => c.name === "amount");
			assert.ok(amountCol);
			assert.equal(amountCol.hasNegative, true);
			assert.equal(amountCol.hasPositive, true);
			assert.equal(amountCol.minNum, -45);
			assert.equal(amountCol.maxNum, 1234.56);
			assert.ok(amountCol.types.currency_str >= 3);
			assert.ok(amountCol.types.number >= 20);

			const unitCol = file.columns.find((c) => c.name === "unit");
			assert.ok(unitCol);
			assert.equal(unitCol.nullOrEmpty, 2); // ragged row 12 + empty row 25

			// Verify all key anomalies surfaced
			const joined = file.anomalies.join("\n");
			assert.match(joined, /UTF-8 BOM/i);
			assert.match(joined, /Ragged rows/i);
			assert.match(joined, /Mixed value types in "amount"/i);
			assert.match(joined, /Mixed numeric\/currency formats in "amount"/i);
			assert.match(joined, /Late-appearing null\/empty in "unit"/i);

			// Human summary also works cleanly
			const human = runBin(DATA_PROBE, [csvPath]);
			assert.equal(human.status, 0);
			assert.match(human.stdout, /Anomalies/);
			assert.match(human.stdout, /amount:/);
		} finally {
			fs.rmSync(tmp, { recursive: true, force: true });
		}
	});

	it("profiles NDJSON with late schema drift, late null, and malformed line", () => {
		const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "data-probe-ndjson-"));
		try {
			const ndPath = path.join(tmp, "events.ndjson");
			const lines = [];
			for (let i = 1; i <= 20; i++) {
				if (i === 10) {
					lines.push("{broken json line");
					continue;
				}
				const rec = { id: i, kind: "click", region: i === 18 ? null : "us-west" };
				if (i >= 15) rec.override = true;
				lines.push(JSON.stringify(rec));
			}
			fs.writeFileSync(ndPath, lines.join("\n") + "\n", "utf-8");

			const res = runBin(DATA_PROBE, [ndPath, "--json"]);
			assert.equal(res.status, 0, res.stderr);
			const file = JSON.parse(res.stdout).files[0];
			assert.equal(file.format, "ndjson");
			assert.equal(file.rowCount, 19);
			assert.equal(file.malformedLines.count, 1);
			assert.deepEqual(file.malformedLines.sampleLines, [10]);

			const overrideCol = file.columns.find((c) => c.name === "override");
			assert.ok(overrideCol);
			assert.equal(overrideCol.firstPresentRow, 15);
			assert.equal(overrideCol.present, 6);

			const regionCol = file.columns.find((c) => c.name === "region");
			assert.ok(regionCol);
			assert.equal(regionCol.firstNullRow, 18);

			const joined = file.anomalies.join("\n");
			assert.match(joined, /Malformed JSON lines: 1 \(lines: 10\)/);
			assert.match(joined, /Schema drift: key "override" first appears at row 15/);
			assert.match(joined, /Late-appearing null\/empty in "region" first at row 18/);
		} finally {
			fs.rmSync(tmp, { recursive: true, force: true });
		}
	});

	it("profiles JSON arrays of objects and nested JSON objects with record arrays", () => {
		const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "data-probe-json-"));
		try {
			const arrPath = path.join(tmp, "items.json");
			fs.writeFileSync(
				arrPath,
				JSON.stringify([
					{ id: 1, price: 10.5, date: "2026-01-01" },
					{ id: 2, price: "$20.00", date: "01/02/2026" },
				]),
				"utf-8",
			);
			const objPath = path.join(tmp, "bundle.json");
			fs.writeFileSync(
				objPath,
				JSON.stringify({
					version: 2,
					records: [
						{ name: "alpha", score: 90 },
						{ name: "beta", score: 80, flag: true },
					],
				}),
				"utf-8",
			);

			const res = runBin(DATA_PROBE, [arrPath, objPath, "--json"]);
			assert.equal(res.status, 0, res.stderr);
			const parsed = JSON.parse(res.stdout);
			assert.equal(parsed.ok, true);
			assert.equal(parsed.files.length, 2);

			const fArr = parsed.files[0];
			assert.equal(fArr.format, "json");
			assert.equal(fArr.jsonType, "array<object>");
			assert.equal(fArr.rowCount, 2);
			assert.match(fArr.anomalies.join("\n"), /Mixed value types in "price"/);
			assert.match(fArr.anomalies.join("\n"), /Mixed value types in "date"/);

			const fObj = parsed.files[1];
			assert.equal(fObj.jsonType, "object");
			assert.deepEqual(fObj.topLevelKeys, ["version", "records"]);
			assert.equal(fObj.tables.length, 1);
			assert.equal(fObj.tables[0].name, "records");
			assert.equal(fObj.tables[0].rowCount, 2);
			assert.match(fObj.anomalies.join("\n"), /\[records\] Schema drift: key "flag"/);
		} finally {
			fs.rmSync(tmp, { recursive: true, force: true });
		}
	});

	it("profiles SQLite database files when node:sqlite is available", async (t) => {
		let DatabaseSync;
		try {
			({ DatabaseSync } = await import("node:sqlite"));
		} catch {
			t.skip("node:sqlite unavailable in this Node build");
			return;
		}
		const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "data-probe-sqlite-"));
		try {
			const dbPath = path.join(tmp, "sample.sqlite");
			const db = new DatabaseSync(dbPath);
			db.exec("CREATE TABLE orders (id INTEGER PRIMARY KEY, amount TEXT, note TEXT)");
			const ins = db.prepare("INSERT INTO orders (id, amount, note) VALUES (?, ?, ?)");
			for (let i = 1; i <= 10; i++) {
				ins.run(i, i === 5 ? "$50.00" : String(i * 5), i === 9 ? null : `ok-${i}`);
			}
			db.close();

			const res = runBin(DATA_PROBE, [dbPath, "--json"]);
			assert.equal(res.status, 0, res.stderr);
			const file = JSON.parse(res.stdout).files[0];
			assert.equal(file.format, "sqlite");
			assert.equal(file.ok, true);
			assert.equal(file.tables.length, 1);
			assert.equal(file.tables[0].name, "orders");
			assert.equal(file.tables[0].rowCount, 10);
			assert.match(file.anomalies.join("\n"), /\[orders\] Mixed value types in "amount"/);
			assert.match(file.anomalies.join("\n"), /\[orders\] Late-appearing null\/empty in "note" first at row 9/);
		} finally {
			fs.rmSync(tmp, { recursive: true, force: true });
		}
	});
});
