//! Generic Linux `/proc` process-tree observer owned by `agent-wm`.
//!
//! Because `agent-wm` owns the window manager and spawns every workspace window,
//! every terminal command, compiler, build tool, test runner, server, browser,
//! and subagent runs as a descendant in `/proc`. Sampling `/proc` on a 40ms
//! background thread automatically captures full parent->child execution spans
//! (exact kernel start time, wall duration, CPU time, peak RSS, and cmdline)
//! with zero opt-in wrappers and zero language-specific logic.

use std::{
    collections::HashMap,
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Duration,
};

use harness_core::{now_ms, spans::AppSpan};

#[derive(Clone, Debug)]
struct ProcSample {
    pid: u32,
    ppid: u32,
    start_ticks: u64,
    comm: String,
    cmdline: String,
    cpu_ms: u64,
    rss_kb: u64,
}

#[derive(Clone, Debug)]
struct TrackedProc {
    pid: u32,
    ppid: u32,
    parent_key: Option<(u32, u64)>,
    start_ticks: u64,
    start_ms: u64,
    comm: String,
    cmdline: String,
    max_cpu_ms: u64,
    max_rss_kb: u64,
    window_label: String,
}

pub(crate) struct ProcTracer {
    pub(crate) rx: mpsc::Receiver<AppSpan>,
    pub(crate) active_snapshot: Arc<Mutex<Vec<AppSpan>>>,
    window_roots: Arc<Mutex<HashMap<u32, String>>>,
    stop: Arc<AtomicBool>,
}

impl ProcTracer {
    pub(crate) fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let active_snapshot = Arc::new(Mutex::new(Vec::new()));
        let window_roots: Arc<Mutex<HashMap<u32, String>>> = Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let snap_ref = active_snapshot.clone();
        let roots_ref = window_roots.clone();
        let stop_ref = stop.clone();

        thread::Builder::new()
            .name("agent-wm-proctrace".into())
            .spawn(move || {
                run_loop(tx, snap_ref, roots_ref, stop_ref);
            })
            .ok();

        Self {
            rx,
            active_snapshot,
            window_roots,
            stop,
        }
    }

    /// Update the `(root_pid -> window_label)` mapping whenever windows open/close/relabel.
    pub(crate) fn sync_window_roots(&self, roots: HashMap<u32, String>) {
        if let Ok(mut guard) = self.window_roots.lock() {
            *guard = roots;
        }
    }

    pub(crate) fn active_spans(&self) -> Vec<AppSpan> {
        self.active_snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl Drop for ProcTracer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn clk_tck() -> u64 {
    let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if v > 0 { v as u64 } else { 100 }
}

fn page_kb() -> u64 {
    let v = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if v > 0 { (v as u64) / 1024 } else { 4 }
}

fn boot_epoch_ms() -> u64 {
    // Prefer `/proc/uptime` (10ms precision) over `/proc/stat btime` (1s integer quantization).
    if let Ok(up) = fs::read_to_string("/proc/uptime") {
        if let Some(first) = up.split_whitespace().next() {
            if let Ok(sec) = first.parse::<f64>() {
                return now_ms().saturating_sub((sec * 1000.0).round() as u64);
            }
        }
    }
    if let Ok(stat) = fs::read_to_string("/proc/stat") {
        for line in stat.lines() {
            if let Some(rest) = line.strip_prefix("btime ") {
                if let Ok(sec) = rest.trim().parse::<u64>() {
                    return sec * 1000;
                }
            }
        }
    }
    0
}

fn read_proc_sample(pid: u32, ticks_per_sec: u64, pg_kb: u64) -> Option<ProcSample> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let lparen = stat.find('(')?;
    let rparen = stat.rfind(')')?;
    if rparen <= lparen {
        return None;
    }
    let comm = stat[lparen + 1..rparen].to_string();
    let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
    // After ') ': field 0=state, 1=ppid, 11=utime, 12=stime, 19=starttime, 21=rss
    if fields.len() < 22 {
        return None;
    }
    let ppid: u32 = fields[1].parse().ok()?;
    let utime: u64 = fields[11].parse().unwrap_or(0);
    let stime: u64 = fields[12].parse().unwrap_or(0);
    let start_ticks: u64 = fields[19].parse().unwrap_or(0);
    let rss_pages: u64 = fields[21].parse().unwrap_or(0);
    let cpu_ms = (utime.saturating_add(stime)).saturating_mul(1000) / ticks_per_sec.max(1);
    let rss_kb = rss_pages.saturating_mul(pg_kb);

    let cmdline_raw = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let cmdline = if cmdline_raw.is_empty() {
        comm.clone()
    } else {
        cmdline_raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s))
            .collect::<Vec<_>>()
            .join(" ")
    };

    Some(ProcSample {
        pid,
        ppid,
        start_ticks,
        comm,
        cmdline,
        cpu_ms,
        rss_kb,
    })
}

fn is_idle_host_wrapper(comm: &str, cmdline: &str) -> bool {
    if matches!(comm, "foot" | "agent-wm" | "harness-hook") {
        return true;
    }
    // Interactive login/terminal shells without `-c` are long-lived window containers,
    // whereas `sh -c ...` / `bash -lc ...` are real command executions we DO want to capture.
    if matches!(comm, "bash" | "sh" | "zsh" | "fish" | "dash") {
        let has_cmd_flag = cmdline.split_whitespace().any(|tok| {
            tok == "-c" || tok == "-lc" || tok == "-ec" || tok.starts_with('-') && tok.ends_with('c')
        });
        let arg_count = cmdline.split_whitespace().count();
        if !has_cmd_flag && arg_count <= 2 {
            return true;
        }
    }
    false
}

fn resolve_window_label(
    pid: u32,
    by_pid: &HashMap<u32, ProcSample>,
    roots: &HashMap<u32, String>,
) -> String {
    let mut cur = pid;
    for _ in 0..24 {
        if let Some(lbl) = roots.get(&cur) {
            return lbl.clone();
        }
        let Some(p) = by_pid.get(&cur) else {
            break;
        };
        if p.ppid == 0 || p.ppid == cur {
            break;
        }
        cur = p.ppid;
    }
    "workspace".into()
}

fn proc_to_span(p: &TrackedProc, end_ms: u64, active: bool) -> AppSpan {
    let dur_ms = end_ms.saturating_sub(p.start_ms);
    let rss_mb = p.max_rss_kb as f64 / 1024.0;
    let detail = if rss_mb >= 1.0 || p.max_cpu_ms > 0 {
        format!(
            "{} (cpu {}ms, rss {:.0}MB{})",
            p.cmdline.chars().take(150).collect::<String>(),
            p.max_cpu_ms,
            rss_mb,
            if active { ", running" } else { "" }
        )
    } else {
        p.cmdline.chars().take(180).collect()
    };
    AppSpan {
        id: format!("proc-{}-{}", p.pid, p.start_ticks),
        parent_id: p.parent_key.map(|(ppid, pt)| format!("proc-{ppid}-{pt}")),
        source: format!("win:{}", p.window_label),
        kind: "proc".into(),
        category: format!("proc:{}", p.comm),
        name: p.comm.clone(),
        detail,
        start_ms: p.start_ms,
        end_ms: end_ms.max(p.start_ms + 1),
        dur_ms,
        ok: true,
        pid: Some(p.pid),
        tokens: None,
    }
}

fn run_loop(
    tx: mpsc::Sender<AppSpan>,
    active_snapshot: Arc<Mutex<Vec<AppSpan>>>,
    window_roots: Arc<Mutex<HashMap<u32, String>>>,
    stop: Arc<AtomicBool>,
) {
    let my_pid = std::process::id();
    let ticks_per_sec = clk_tck();
    let pg_kb = page_kb();
    let boot_ms = boot_epoch_ms();
    let mut tracked: HashMap<(u32, u64), TrackedProc> = HashMap::new();

    while !stop.load(Ordering::Relaxed) {
        let mut by_pid: HashMap<u32, ProcSample> = HashMap::new();
        if let Ok(rd) = fs::read_dir("/proc") {
            for ent in rd.flatten() {
                let name = ent.file_name();
                let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if pid == my_pid {
                    continue;
                }
                if let Some(sample) = read_proc_sample(pid, ticks_per_sec, pg_kb) {
                    by_pid.insert(pid, sample);
                }
            }
        }

        let roots = window_roots
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let now = now_ms();

        // Update / insert live processes
        let mut seen_keys = std::collections::HashSet::with_capacity(by_pid.len());
        for sample in by_pid.values() {
            if is_idle_host_wrapper(&sample.comm, &sample.cmdline) {
                continue;
            }
            let key = (sample.pid, sample.start_ticks);
            seen_keys.insert(key);
            if let Some(existing) = tracked.get_mut(&key) {
                existing.max_cpu_ms = existing.max_cpu_ms.max(sample.cpu_ms);
                existing.max_rss_kb = existing.max_rss_kb.max(sample.rss_kb);
                // Cmdline can update right after fork->exec!
                if existing.comm != sample.comm || existing.cmdline.len() < sample.cmdline.len() {
                    existing.comm = sample.comm.clone();
                    existing.cmdline = sample.cmdline.clone();
                }
            } else {
                let parent_key = by_pid
                    .get(&sample.ppid)
                    .filter(|p| !is_idle_host_wrapper(&p.comm, &p.cmdline))
                    .map(|p| (p.pid, p.start_ticks));
                let start_ms = if boot_ms > 0 {
                    boot_ms.saturating_add(sample.start_ticks.saturating_mul(1000) / ticks_per_sec.max(1))
                } else {
                    now
                };
                let window_label = resolve_window_label(sample.pid, &by_pid, &roots);
                tracked.insert(
                    key,
                    TrackedProc {
                        pid: sample.pid,
                        ppid: sample.ppid,
                        parent_key,
                        start_ticks: sample.start_ticks,
                        start_ms: start_ms.min(now),
                        comm: sample.comm.clone(),
                        cmdline: sample.cmdline.clone(),
                        max_cpu_ms: sample.cpu_ms,
                        max_rss_kb: sample.rss_kb,
                        window_label,
                    },
                );
            }
        }

        // Emit completed spans for exited processes
        let exited: Vec<(u32, u64)> = tracked
            .keys()
            .copied()
            .filter(|k| !seen_keys.contains(k))
            .collect();
        for key in exited {
            if let Some(p) = tracked.remove(&key) {
                let dur = now.saturating_sub(p.start_ms);
                if dur >= 15 || p.max_cpu_ms >= 5 {
                    let _ = tx.send(proc_to_span(&p, now, false));
                }
            }
        }

        // Publish currently-running spans so live builds/tests appear immediately on the flamechart
        let live: Vec<AppSpan> = tracked
            .values()
            .filter(|p| now.saturating_sub(p.start_ms) >= 50 || p.max_cpu_ms >= 10)
            .map(|p| proc_to_span(p, now, true))
            .collect();
        if let Ok(mut guard) = active_snapshot.lock() {
            *guard = live;
        }

        thread::sleep(Duration::from_millis(40));
    }
}
