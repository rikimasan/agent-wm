#!/usr/bin/env python3
"""Run a suite of desktop workflows: fresh agent-wm per workflow, blind actor, deterministic verify.

Usage: run.py [--suite DIR] [--runtime codex[,claude,agy]] [--model gpt-6.1-terra] [--only id,id]
              [--port 8088] [--name default]
Several runtimes run in parallel, each on its own desktop (workspace eval-<runtime>, port 8088+i).
A suite is a folder with workflows.json, fixtures.sh, verify.py and optionally assets/ (copied into
the desktop at /tmp/fixture-assets before fixtures.sh runs). The default suite is this folder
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


def fresh_wm(port, suite, name):
    """Fresh agent-wm on a neutral, empty workspace (never this repo: the actor could browse
    the evals/goals), then seed an ordinary home folder via fixtures.sh."""
    import tempfile
    sh([AH, "wm", "down", "--name", name])
    ws = tempfile.mkdtemp(prefix="home-")
    r = sh([AH, "open", ws, "--name", name, "--no-host-data", "--no-open", "--port", str(port)], timeout=300)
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


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--runtime", default="codex")
    ap.add_argument("--model", default="")
    ap.add_argument("--only", default="")
    ap.add_argument("--port", type=int, default=8088)
    ap.add_argument("--suite", default=HERE)
    ap.add_argument("--name", default="default")
    a = ap.parse_args()
    suite = os.path.abspath(a.suite)
    runtimes = [r for r in a.runtime.split(",") if r]
    if len(runtimes) > 1:
        return run_parallel(a, runtimes)
    spec = json.load(open(os.path.join(suite, "workflows.json")))
    only = set(filter(None, a.only.split(",")))
    rows = []
    for wf in spec["workflows"]:
        if only and wf["id"] not in only:
            continue
        fresh_wm(a.port, suite, a.name)
        cmd = [BC, "surface", "--wm", f"http://127.0.0.1:{a.port}", "--task", wf["goal"], "--runtime", a.runtime,
               "--timeout", "600", "--json"]
        if wf.get("verify", True):
            cmd += ["--verify-cmd", f"python3 {os.path.join(suite, 'verify.py')} {wf['id']}"]
        if a.model:
            cmd += ["--model", a.model]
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
            "trace": (d.get("trace") or {}).get("flamegraphPath"),
        })
        print(json.dumps(rows[-1]), flush=True)
    sh([AH, "wm", "down", "--name", a.name])  # the last workflow's agent-wm
    inside_repo = os.path.commonpath([suite, ROOT]) == ROOT
    out_dir = (os.path.join(ROOT, "evals", "results", os.path.basename(suite)) if inside_repo
               else os.path.join(suite, "results"))
    os.makedirs(out_dir, exist_ok=True)
    out = os.path.join(out_dir, f"{time.strftime('%Y%m%d-%H%M%S')}-{a.runtime}.json")
    json.dump({"runtime": a.runtime, "rows": rows}, open(out, "w"), indent=2)
    print(f"\n{'workflow':14} {'verified':8} {'acts':4} {'calls':5} {'tokens':>8} {'sec':>5}")
    for x in rows:
        if "error" in x:
            print(f"{x['id']:14} ERROR {x['error'][:80]}"); continue
        print(f"{x['id']:14} {str(x['verified']):8} {str(x['actions']):4} {str(x['apiCalls']):5} {str(x['totalTokens']):>8} {round((x['elapsedMs'] or 0)/1000):>5}")
    print("saved", out)


def run_parallel(a, runtimes):
    """One process per runtime, each on its own desktop and port; prints each one's table."""
    procs = []
    for i, rt in enumerate(runtimes):
        args = [sys.executable, os.path.abspath(__file__), "--suite", a.suite, "--runtime", rt,
                "--name", f"eval-{rt}", "--port", str(a.port + i)]
        if a.only:
            args += ["--only", a.only]
        if a.model:
            args += ["--model", a.model]
        procs.append((rt, subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)))
    failed = 0
    for rt, p in procs:
        out, _ = p.communicate()
        table = out[out.find("\nworkflow"):] if "\nworkflow" in out else out[-2000:]
        print(f"=== {rt}{table}")
        failed += p.returncode != 0
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
