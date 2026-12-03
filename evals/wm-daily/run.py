#!/usr/bin/env python3
"""Run evals/wm-daily workflows: fresh agent-wm per workflow, blind actor, deterministic verify.

Usage: run.py [--runtime codex] [--model gpt-6.1-terra] [--only id,id] [--port 8088]
Writes evals/results/wm-daily/<ts>-<runtime>.json and prints a compact table.
"""
import argparse, json, os, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
AH = os.path.join(ROOT, "target", "release", "agent-harness")
BC = os.path.join(ROOT, "bin", "blind-check")


def sh(args, **kw):
    return subprocess.run(args, capture_output=True, text=True, **kw)


def fresh_wm(port):
    """Fresh agent-wm on a neutral, empty workspace (never this repo: the actor could browse
    the evals/goals), then seed an ordinary home folder via fixtures.sh."""
    import tempfile
    sh([AH, "wm", "down", "--name", "default"])
    ws = tempfile.mkdtemp(prefix="home-")
    r = sh([AH, "open", ws, "--no-host-data", "--no-open", "--port", str(port)], timeout=300)
    if r.returncode != 0:
        raise SystemExit(f"agent-wm failed to start: {r.stderr[-500:]}")
    st = json.loads(sh([AH, "wm", "status", "--json"]).stdout)
    name = st["session"]["containerName"]
    with open(os.path.join(HERE, "fixtures.sh")) as f:
        r = subprocess.run(["docker", "exec", "-i", name, "sh", "-s"], stdin=f, capture_output=True, text=True, timeout=300)
    if r.returncode != 0:
        raise SystemExit(f"fixtures failed: {r.stderr[-500:]}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--runtime", default="codex")
    ap.add_argument("--model", default="")
    ap.add_argument("--only", default="")
    ap.add_argument("--port", type=int, default=8088)
    a = ap.parse_args()
    spec = json.load(open(os.path.join(HERE, "workflows.json")))
    only = set(filter(None, a.only.split(",")))
    rows = []
    for wf in spec["workflows"]:
        if only and wf["id"] not in only:
            continue
        fresh_wm(a.port)
        cmd = [BC, "surface", "--wm", f"http://127.0.0.1:{a.port}", "--task", wf["goal"], "--runtime", a.runtime,
               "--timeout", "600", "--verify-cmd", f"python3 {os.path.join(HERE, 'verify.py')} {wf['id']}", "--json"]
        if a.model:
            cmd += ["--model", a.model]
        r = sh(cmd, timeout=900)
        raw = r.stdout
        try:
            d = json.loads(raw[raw.index("{"):])
        except Exception:
            rows.append({"id": wf["id"], "error": (r.stderr or raw)[-400:]})
            continue
        tb = d.get("tokenBreakdown", {})
        ev = d.get("externalVerify") or d.get("verify") or {}
        rows.append({
            "id": wf["id"],
            "verified": ev.get("passed", ev.get("exitCode") == 0) if ev else None,
            "verifyOutput": (ev.get("output") or "")[-300:] if ev else "",
            "blockers": (d.get("report") or {}).get("blockers"),
            "actions": (d.get("surface") or {}).get("actionsCount"),
            "apiCalls": tb.get("apiCalls"),
            "baseline": tb.get("baselineContext"),
            "totalTokens": tb.get("total"),
            "elapsedMs": d.get("elapsedMs"),
            "timedOut": d.get("timedOut"),
            "model": d.get("model"),
            "trace": (d.get("trace") or {}).get("flamegraphPath"),
        })
        print(json.dumps(rows[-1]), flush=True)
    sh([AH, "wm", "down", "--name", "default"])  # the last workflow's agent-wm
    out_dir = os.path.join(ROOT, "evals", "results", "wm-daily")
    os.makedirs(out_dir, exist_ok=True)
    out = os.path.join(out_dir, f"{time.strftime('%Y%m%d-%H%M%S')}-{a.runtime}.json")
    json.dump({"runtime": a.runtime, "rows": rows}, open(out, "w"), indent=2)
    print(f"\n{'workflow':14} {'verified':8} {'acts':4} {'calls':5} {'tokens':>8} {'sec':>5}")
    for x in rows:
        if "error" in x:
            print(f"{x['id']:14} ERROR {x['error'][:80]}"); continue
        print(f"{x['id']:14} {str(x['verified']):8} {str(x['actions']):4} {str(x['apiCalls']):5} {str(x['totalTokens']):>8} {round((x['elapsedMs'] or 0)/1000):>5}")
    print("saved", out)


if __name__ == "__main__":
    main()
