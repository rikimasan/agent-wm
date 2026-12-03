/**
 * Context hygiene extension (Lever 3b): lossless offloading of bulky tool outputs.
 *
 * When bash/grep/find/ls output exceeds a size/line threshold, the complete raw output is
 * written losslessly to a temp log file and the in-context tool result is replaced with a
 * crisp head + tail preview plus the saved file path so the model can grep/read on demand
 * instead of dragging megabytes of build/apt/test logs across every future turn.
 *
 * Toggle off with PI_HYGIENE_DISABLE=1.
 */
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

const MAX_CHARS = Number(process.env.PI_HYGIENE_MAX_CHARS || 6000);
const MAX_LINES = Number(process.env.PI_HYGIENE_MAX_LINES || 120);
const HEAD_LINES = Number(process.env.PI_HYGIENE_HEAD_LINES || 35);
const TAIL_LINES = Number(process.env.PI_HYGIENE_TAIL_LINES || 45);
const OFFLOAD_TOOLS = new Set(["bash", "grep", "find", "ls"]);

export default function (pi: any) {
	let seq = 0;
	let offloadDir = "";

	const ensureDir = (ctx: any) => {
		if (offloadDir) return offloadDir;
		const sid = String(ctx?.sessionManager?.getSessionId?.() || process.pid).replace(/[^a-zA-Z0-9_-]/g, "");
		offloadDir = path.join(os.tmpdir(), "pi-offload", sid || String(process.pid));
		fs.mkdirSync(offloadDir, { recursive: true });
		return offloadDir;
	};

	pi.on("tool_result", (event: any, ctx: any) => {
		if (process.env.PI_HYGIENE_DISABLE === "1") return;
		if (!OFFLOAD_TOOLS.has(event?.toolName)) return;
		const content = event?.content;
		if (!Array.isArray(content) || content.length === 0) return;

		// Only offload pure-text results (leave images untouched)
		if (content.some((p: any) => p?.type !== "text")) return;
		const fullText = content.map((p: any) => String(p.text ?? "")).join("\n");
		const lines = fullText.split("\n");

		if (fullText.length <= MAX_CHARS && lines.length <= MAX_LINES) return;

		seq++;
		const dir = ensureDir(ctx);
		const logFile = path.join(dir, `${String(seq).padStart(3, "0")}-${event.toolName}.log`);
		try {
			fs.writeFileSync(logFile, fullText, "utf-8");
		} catch {
			return;
		}

		const kb = (Buffer.byteLength(fullText, "utf-8") / 1024).toFixed(1);
		let preview: string;
		if (lines.length > HEAD_LINES + TAIL_LINES + 5) {
			const head = lines.slice(0, HEAD_LINES).join("\n");
			const tail = lines.slice(-TAIL_LINES).join("\n");
			const omitted = lines.length - HEAD_LINES - TAIL_LINES;
			preview = `${head}\n\n... [${omitted} lines omitted; full output (${lines.length} lines, ${kb} KB) saved to ${logFile}] ...\n\n${tail}`;
		} else {
			// Few very long lines: cap head/tail by character count
			const head = fullText.slice(0, 2400);
			const tail = fullText.slice(-2400);
			preview = `${head}\n\n... [middle truncated; full output (${lines.length} lines, ${kb} KB) saved to ${logFile}] ...\n\n${tail}`;
		}

		return {
			content: [{ type: "text", text: preview }],
		};
	});
}
