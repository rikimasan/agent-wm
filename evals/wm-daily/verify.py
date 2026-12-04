#!/usr/bin/env python3
"""Deterministic post-trial checks for evals/wm-daily against files in the agent-wm container.

Usage: verify.py <workflow-id>   (exit 0 = goal state reached)
"""
import json, os, re, subprocess, sys
from decimal import Decimal

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
AH = os.path.join(ROOT, "target", "release", "agent-harness")


def container():
    name = os.environ.get("AGENT_WM_NAME", "default")  # set by run.py
    out = subprocess.run([AH, "wm", "status", "--name", name, "--json"], capture_output=True, text=True, check=True).stdout
    return json.loads(out)["session"]["containerName"]


def sh(cmd):
    return subprocess.run(["docker", "exec", container(), "sh", "-lc", cmd], capture_output=True, text=True).stdout


def read(path):
    return sh(f'cat "$HOME/{path}" 2>/dev/null')


def fail(msg):
    print("FAIL:", msg); sys.exit(1)


def ok(msg):
    print("OK:", msg); sys.exit(0)


def main(wid):
    if wid == "offsite":
        t = read("Documents/offsite.txt").lower()
        if not t.strip():
            fail("~/Documents/offsite.txt missing or empty")
        date_ok = re.search(r"april\s*15|apr\.?\s*15|4/15|15\s*april|2027-04-15", t)
        place_ok = "cedar hollow" in t
        if date_ok and place_ok:
            ok("date and location saved")
        fail(f"date={'ok' if date_ok else 'missing'} location={'ok' if place_ok else 'missing'}: {t[:200]!r}")
    if wid == "tidy-downloads":
        ls = lambda d: sh(f'ls -1 "$HOME/{d}" 2>/dev/null').split()
        dl, pics, docs = ls("Downloads"), ls("Pictures"), ls("Documents")
        photos = {"IMG_3307.png", "IMG_3311.png"}
        pdfs = {"Spring-Offsite-Invite.pdf", "kettle-manual.pdf"}
        left = [f for f in dl if f.lower().endswith((".png", ".pdf"))]
        if left:
            fail(f"still in Downloads: {left}")
        if not photos <= set(pics):
            fail(f"photos not in Pictures: {sorted(photos - set(pics))}")
        if not pdfs <= set(docs):
            fail(f"PDFs not in Documents: {sorted(pdfs - set(docs))}")
        ok("photos in Pictures, PDFs in Documents")
    if wid == "shopping-list":
        t = read("shopping.txt").lower()
        items = ["beef", "onion", "garlic", "marinara", "noodle", "ricotta", "mozzarella", "parmesan", "egg"]
        have = [i for i in items if i in t]
        if len(have) >= 8:
            ok(f"{len(have)}/9 ingredients")
        fail(f"{len(have)}/9 ingredients, missing {[i for i in items if i not in have]}")
    if wid == "receipts-total":
        t = read("Documents/receipts.txt")
        lines = [l for l in t.splitlines() if l.strip()]
        purchases, tail = lines[1:7], lines[7:]
        amounts = [Decimal(m) for l in purchases for m in re.findall(r"\d+\.\d{2}\s*$", l)]
        if len(amounts) != 6 or sum(amounts, Decimal("0")) != Decimal("164.53"):
            fail(f"original purchase lines altered: {purchases}")
        if not tail:
            fail("no total line added")
        if re.search(r"164\.53\b", tail[-1]):
            ok("total 164.53 appended")
        fail(f"last line {tail[-1]!r} lacks 164.53")
    if wid == "wifi-photo":
        t = read("wifi.txt").strip()
        if t == "maple-42-kettle":
            ok("exact password")
        fail(f"wifi.txt = {t[:80]!r}")
    fail(f"unknown workflow {wid}")


if __name__ == "__main__":
    main(sys.argv[1])
