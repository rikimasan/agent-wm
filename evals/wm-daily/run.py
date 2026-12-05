#!/usr/bin/env python3
"""Run a suite of desktop workflows: fresh agent-wm per workflow, blind actor, deterministic verify.

Usage: run.py [--suite DIR] [--runtime codex[,claude,agy]] [--model gpt-6.1-terra] [--only id,id]
              [--port 8088] [--name default] [--repeat N] [--no-zoom] [--effort low|medium|high|xhigh]
              [--act-via mcp|shell] [--rows resize|shrink[:FRACTION][,live]]
--repeat runs each workflow N times and reports medians and spread; --no-zoom hides wm-act zoom
from the actor, for comparing runs with and without it. --effort sets the actor's reasoning effort
(blind-check's default when omitted); --act-via picks how the actor reaches the desktop (tools
whose results show the screen, or the wm-act command), by default whichever its runtime supports.
--rows is experimental: what rows do when several are shown and their windows have too little
height (resize the windows, or draw the row smaller; "live" lets a smaller row take input).
Several runtimes run in parallel, each on its own desktop (workspace eval-<runtime>, port 8088+i).
A suite is a folder with workflows.json, fixtures.sh, verify.py and optionally assets/ (copied into
the desktop at /tmp/fixture-assets before fixtures.sh runs). workflows.json may list "desktop"
steps that open the windows every task starts from. The default suite is this folder
(evals/wm-daily); private suites (held-out tasks) live outside the public repo. A workflow with
"verify": false (e.g. live web) is judged from its trace only. Results go to
evals/results/<suite>/ for this suite, or <suite>/results/ for one outside the repo.
"""
import argparse, json, os, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
AH = os.path.join(ROOT, "target", "release", "agent-harness")
BC = os.path.join(ROOT, "bin", "blind-check")


def sh(args, **kw):
    return subprocess.run(args, capture_output=True, text=True, **kw)


def fresh_wm(port, suite, name, rows=""):
    """Fresh agent-wm on a neutral, empty workspace (never this repo: the actor could browse
    the evals/goals), then seed an ordinary home folder via fixtures.sh."""
    import tempfile
    sh([AH, "wm", "down", "--name", name])
    ws = tempfile.mkdtemp(prefix="home-")
    # Experimental: how crowded rows behave (the compositor's AGENT_WM_ROWS), for comparing options.
    env = {**os.environ, "AGENT_WM_ROWS": rows} if rows else None
    r = sh([AH, "open", ws, "--name", name, "--no-host-data", "--no-open", "--port", str(port)], timeout=300, env=env)
    if r.returncode != 0:
        raise SystemExit(f"agent-wm failed to start: {r.stderr[-500:]}")
    st = json.loads(sh([AH, "wm", "status", "--name", name, "--json"]).stdout)
    name = st["session"]["containerName"]
    assets = os.path.join(suite, "assets")
    if os.path.isdir(assets):
        r = sh(["docker", "cp", assets + "/.", f"{name}:/tmp/fixture-assets"])
        if r.returncode != 0:
            raise SystemExit(f"copying assets failed: {r.stderr[-500:]}")
    with open(os.path.join(suite, "fixtures.sh")) as f:
        r = subprocess.run(["docker", "exec", "-i", name, "sh", "-s"], stdin=f, capture_output=True, text=True, timeout=300)
    if r.returncode != 0:
        raise SystemExit(f"fixtures failed: {r.stderr[-500:]}")


def window_count(name):
    return len(json.loads(sh([AH, "wm", "act", "--name", name, "windows"]).stdout)["windows"])


def set_up_desktop(name, steps):
    """Opens the windows a suite's tasks start from: ["spawn", command] waits for the new window,
    ["key", combo] and ["type", text] go to whatever has focus (super+n adds a row, super+minus
    shows one more row)."""
    for kind, arg in steps:
        if kind == "spawn":
            before = window_count(name)
            sh([AH, "wm", "spawn", "--name", name, "--cmd", arg])
            deadline = time.time() + 30
            while window_count(name) <= before:
                if time.time() > deadline:
                    raise SystemExit(f"desktop setup: no window appeared for {arg!r}")
                time.sleep(0.2)
        elif kind in ("key", "type"):
            r = sh([AH, "wm", "act", "--name", name, kind, arg])
            if r.returncode != 0:
                raise SystemExit(f"desktop setup: {kind} {arg!r} failed: {r.stderr[-300:]}")
        else:
            raise SystemExit(f"desktop setup: unknown step {kind!r}")
    # Windows redraw for a while after being opened and resized; the task starts from the
    # finished picture, so wait until two screenshots in a row are the same.
    import tempfile
    shot = os.path.join(tempfile.mkdtemp(prefix="setup-"), "screen.png")
    last = None
    for _ in range(40):
        sh([AH, "wm", "act", "--name", name, "--out", shot, "look"])
        now = open(shot, "rb").read()
        if now == last:
            return
        last = now
        time.sleep(0.3)
    raise SystemExit("desktop setup: the screen never stopped changing")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--runtime", default="codex")
    ap.add_argument("--model", default="")
    ap.add_argument("--only", default="")
    ap.add_argument("--port", type=int, default=8088)
    ap.add_argument("--suite", default=HERE)
    ap.add_argument("--name", default="default")
    ap.add_argument("--repeat", type=int, default=1)
    ap.add_argument("--no-zoom", action="store_true")
    ap.add_argument("--effort", default="")
    ap.add_argument("--act-via", default="")
    ap.add_argument("--rows", default="")
    a = ap.parse_args()
    suite = os.path.abspath(a.suite)
    runtimes = [r for r in a.runtime.split(",") if r]
    if len(runtimes) > 1:
        return run_parallel(a, runtimes)
    spec = json.load(open(os.path.join(suite, "workflows.json")))
    only = set(filter(None, a.only.split(",")))
    rows = []
    for wf, rep_i in [(wf, i) for wf in spec["workflows"] for i in range(a.repeat)]:
        if only and wf["id"] not in only:
            continue
        fresh_wm(a.port, suite, a.name, a.rows)
        set_up_desktop(a.name, spec.get("desktop", []))
        cmd = [BC, "surface", "--wm", f"http://127.0.0.1:{a.port}", "--task", wf["goal"], "--runtime", a.runtime,
               "--timeout", "600", "--json"]
        if wf.get("verify", True):
            cmd += ["--verify-cmd", f"python3 {os.path.join(suite, 'verify.py')} {wf['id']}"]
        if a.model:
            cmd += ["--model", a.model]
        if a.no_zoom:
            cmd += ["--no-zoom"]
        if a.effort:
            cmd += ["--effort", a.effort]
        if a.act_via:
            cmd += ["--act-via", a.act_via]
        # The suite's verify.py finds this run's desktop by name.
        r = sh(cmd, timeout=900, env={**os.environ, "AGENT_WM_NAME": a.name})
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
            "effort": d.get("effort"),
            "actVia": d.get("actVia"),
            "rows": a.rows or None,
            "trace": (d.get("trace") or {}).get("flamegraphPath"),
            "zooms": sum(1 for x in ((d.get("surface") or {}).get("actionLog") or []) if x.get("op") == "zoom"),
            "sizeMismatches": (d.get("surface") or {}).get("sizeMismatches") or [],
            "rep": rep_i + 1,
        })
        print(json.dumps(rows[-1]), flush=True)
    sh([AH, "wm", "down", "--name", a.name])  # the last workflow's agent-wm
    inside_repo = os.path.commonpath([suite, ROOT]) == ROOT
    out_dir = (os.path.join(ROOT, "evals", "results", os.path.basename(suite)) if inside_repo
               else os.path.join(suite, "results"))
    os.makedirs(out_dir, exist_ok=True)
    arm = "-".join(filter(None, ["nozoom" if a.no_zoom else "zoom", a.effort, a.act_via, a.rows.replace(":", "").replace(",", "-")]))
    out = os.path.join(out_dir, f"{time.strftime('%Y%m%d-%H%M%S')}-{a.runtime}-{arm}.json")
    json.dump({"runtime": a.runtime, "arm": arm, "repeat": a.repeat, "rows": rows}, open(out, "w"), indent=2)
    print_summary(rows)
    print("saved", out)


def print_summary(rows):
    """Per workflow: passes, median time and tokens (with min-max when repeated), zooms used."""
    import statistics
    print(f"\n{'workflow':17} {'pass':>5} {'sec (min-max)':>15} {'tokens (min-max)':>22} {'zooms':>6}")
    by_id = {}
    for x in rows:
        by_id.setdefault(x["id"], []).append(x)
    for wid, xs in by_id.items():
        ok = [x for x in xs if "error" not in x]
        if not ok:
            print(f"{wid:17} ERROR {xs[0]['error'][:80]}"); continue
        secs = [round((x["elapsedMs"] or 0) / 1000) for x in ok]
        toks = [round((x["totalTokens"] or 0) / 1000) for x in ok]
        checked = [x for x in ok if x["verified"] is not None]
        passed = f"{sum(1 for x in checked if x['verified'])}/{len(checked)}" if checked else "-"
        sec = f"{statistics.median(secs):.0f} ({min(secs)}-{max(secs)})"
        tok = f"{statistics.median(toks):.0f}k ({min(toks)}-{max(toks)}k)"
        print(f"{wid:17} {passed:>5} {sec:>15} {tok:>22} {sum(x['zooms'] for x in ok):>6}")
        for detail in sorted({m["detail"] for x in ok for m in x.get("sizeMismatches", []) if m["hidesContent"]}):
            print(f"{'':17} window cut off: {detail}")


def run_parallel(a, runtimes):
    """One process per runtime, each on its own desktop and port; prints each one's table."""
    procs = []
    for i, rt in enumerate(runtimes):
        args = [sys.executable, os.path.abspath(__file__), "--suite", a.suite, "--runtime", rt,
                "--name", f"eval-{rt}" + ("-nozoom" if a.no_zoom else ""), "--port", str(a.port + i),
                "--repeat", str(a.repeat)]
        if a.no_zoom:
            args += ["--no-zoom"]
        if a.effort:
            args += ["--effort", a.effort]
        if a.act_via:
            args += ["--act-via", a.act_via]
        if a.rows:
            args += ["--rows", a.rows]
        if a.only:
            args += ["--only", a.only]
        if a.model:
            args += ["--model", a.model]
        procs.append((rt, subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)))
    failed = 0
    for rt, p in procs:
        out, _ = p.communicate()
        table = out[out.rfind("\nworkflow"):] if "\nworkflow" in out else out[-2000:]
        print(f"=== {rt}{table}")
        failed += p.returncode != 0
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
