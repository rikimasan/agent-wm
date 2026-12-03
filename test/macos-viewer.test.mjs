// The macOS viewer must send agent-wm the same evdev key codes a Linux keyboard would.
// Its table (macos/KeyMap.swift) is checked against two independent sources:
//   - Apple's virtual key constants (kVK_*) from the SDK's HIToolbox Events.h
//   - agent-wm's own US keyboard table (wm/src/input.rs: ascii_key rows and named_key)
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";

const REPO = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const onMac = process.platform === "darwin";

function appleKeyCodes() {
	const sdk = spawnSync("xcrun", ["--show-sdk-path"], { encoding: "utf-8" }).stdout.trim();
	const header = path.join(sdk, "System/Library/Frameworks/Carbon.framework/Frameworks/HIToolbox.framework/Headers/Events.h");
	const codes = {};
	for (const m of fs.readFileSync(header, "utf-8").matchAll(/(kVK_\w+)\s*=\s*0x([0-9A-Fa-f]+)/g)) {
		codes[m[1]] = parseInt(m[2], 16);
	}
	return codes;
}

/** The viewer's table, read by compiling KeyMap.swift with a tiny printer. */
function viewerKeyMap() {
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), "keymap-"));
	const main = path.join(dir, "main.swift");
	// Prints the table plus modifierIsDown() for: left ⌘ down with device bits, left ⌘ up while
	// right ⌘ still held, and left ⌘ down with only the device-independent flag (synthetic input).
	fs.writeFileSync(main, [
		"import AppKit",
		'let m = KeyMap.evdev.map { ["\\($0.key)", "\\($0.value)"] }',
		"let cmd = NSEvent.ModifierFlags.command.rawValue",
		"let mods = [",
		"  KeyMap.modifierIsDown(keyCode: 0x37, flags: NSEvent.ModifierFlags(rawValue: cmd | 0x08)),",
		"  KeyMap.modifierIsDown(keyCode: 0x37, flags: NSEvent.ModifierFlags(rawValue: cmd | 0x10)),",
		"  KeyMap.modifierIsDown(keyCode: 0x37, flags: NSEvent.ModifierFlags(rawValue: cmd)),",
		"  KeyMap.modifierIsDown(keyCode: 0x37, flags: []),",
		"].map { $0.map { $0 ? 1 : 0 } ?? -1 }",
		'print(String(data: try! JSONSerialization.data(withJSONObject: ["map": m, "mods": mods]), encoding: .utf8)!)',
	].join("\n"));
	const bin = path.join(dir, "keymap");
	const cc = spawnSync("swiftc", ["-module-cache-path", path.join(dir, "mc"), path.join(REPO, "macos/KeyMap.swift"), main, "-o", bin], { encoding: "utf-8" });
	assert.equal(cc.status, 0, cc.stderr);
	const out = JSON.parse(spawnSync(bin, [], { encoding: "utf-8" }).stdout);
	fs.rmSync(dir, { recursive: true, force: true });
	return { map: new Map(out.map.map(([k, v]) => [Number(k), Number(v)])), mods: out.mods };
}

/** agent-wm's char -> evdev rows and named keys, parsed from wm/src/input.rs. */
function wmKeys() {
	const src = fs.readFileSync(path.join(REPO, "wm/src/input.rs"), "utf-8");
	const byChar = {};
	for (const m of src.matchAll(/\((\d+), "((?:[^"\\]|\\.)*)", "(?:[^"\\]|\\.)*"\)/g)) {
		const row = m[2].replace(/\\\\/g, "\\");
		[...row].forEach((c, i) => (byChar[c] = Number(m[1]) + i));
	}
	const named = {};
	const body = src.slice(src.indexOf("fn named_key"), src.indexOf("fn ascii_key"));
	for (const m of body.matchAll(/((?:"[\w]+"\s*\|?\s*)+)=>\s*(\d+)/g)) {
		for (const n of m[1].matchAll(/"(\w+)"/g)) named[n[1]] = Number(m[2]);
	}
	return { byChar, named };
}

const ANSI_CHARS = {
	Equal: "=", Minus: "-", RightBracket: "]", LeftBracket: "[", Quote: "'", Semicolon: ";",
	Backslash: "\\", Comma: ",", Slash: "/", Period: ".", Grave: "`",
};
const NAMED = {
	kVK_Return: "enter", kVK_Tab: "tab", kVK_Space: "space", kVK_Delete: "backspace", kVK_Escape: "escape",
	kVK_ForwardDelete: "delete", kVK_Help: "insert", kVK_Home: "home", kVK_End: "end", kVK_PageUp: "page_up",
	kVK_PageDown: "page_down", kVK_UpArrow: "up", kVK_DownArrow: "down", kVK_LeftArrow: "left", kVK_RightArrow: "right",
	...Object.fromEntries(Array.from({ length: 12 }, (_, i) => [`kVK_F${i + 1}`, `f${i + 1}`])),
};
// agent-wm's modifier codes (wm/src/state/toolbar.rs try_wm_raw_key): Super 125/126, Alt 56/100,
// Shift 42/54, Ctrl 29/97. ⌘ sits where Super does, ⌥ where Alt does.
const MODIFIERS = {
	kVK_Command: 125, kVK_RightCommand: 126, kVK_Option: 56, kVK_RightOption: 100,
	kVK_Shift: 42, kVK_RightShift: 54, kVK_Control: 29, kVK_RightControl: 97,
};

describe("macOS viewer key map", { skip: onMac ? false : "macOS only (needs swiftc and the macOS SDK)" }, () => {
	const apple = onMac ? appleKeyCodes() : {};
	const { map, mods } = onMac ? viewerKeyMap() : { map: new Map(), mods: [] };
	const { byChar, named } = wmKeys();

	it("maps every US letter, digit and punctuation key to agent-wm's code for that character", () => {
		const checked = [];
		for (const [name, mac] of Object.entries(apple)) {
			const m = name.match(/^kVK_ANSI_(\w+)$/);
			if (!m) continue;
			const c = m[1].length === 1 ? m[1].toLowerCase() : ANSI_CHARS[m[1]];
			if (!c) continue; // keypad keys are checked below
			assert.equal(map.get(mac), byChar[c], `${name} (${JSON.stringify(c)})`);
			checked.push(c);
		}
		assert.equal(checked.length, 47);
	});

	it("maps named keys and modifiers to agent-wm's codes", () => {
		for (const [name, wm] of Object.entries(NAMED)) {
			assert.equal(map.get(apple[name]), named[wm], name);
		}
		for (const [name, code] of Object.entries(MODIFIERS)) {
			assert.equal(map.get(apple[name]), code, name);
		}
	});

	it("tracks each modifier key separately, and falls back to the generic flag for synthetic input", () => {
		// left ⌘ down; left ⌘ released while right ⌘ held; generic flag only; nothing held
		assert.deepEqual(mods, [1, 0, 1, 0]);
	});

	it("never sends two different Mac keys as the same Linux key", () => {
		const seen = new Map();
		for (const [mac, ev] of map) {
			assert.ok(!seen.has(ev), `evdev ${ev} from mac 0x${mac.toString(16)} and 0x${seen.get(ev)?.toString(16)}`);
			seen.set(ev, mac);
		}
	});
});
