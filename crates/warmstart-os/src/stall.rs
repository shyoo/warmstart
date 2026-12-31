//! Native process-tree CPU sampler for stall detection.
//!
//! Mirrors `src/daemon/stall.ts` with zero PowerShell spawning:
//! - **Windows:** `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)` + `Process32FirstW`/
//!   `Process32NextW` + `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `GetProcessTimes` +
//!   `QueryFullProcessImageNameW`.
//! - **Linux:** `/proc/<pid>/stat` (utime + stime) and `/proc/<pid>/cmdline`.
//! - **Never kills any process or modifies task state.**

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(any(windows, target_os = "linux"))]
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Minimum gap between two samples before their difference is meaningful.
pub const MIN_SAMPLE_GAP_MS: i64 = 60_000;

/// Minimum CPU milliseconds a tree must accumulate between samples to count as working.
pub const MIN_PROGRESS_CPU_MS: u64 = 1_000;

/// Idle CPU burn rate per minute of gap (`0.3` CPU-s/min from `src/daemon/stall.ts`).
pub const IDLE_CPU_MS_PER_MINUTE: f64 = 300.0;

/// Wait window between the first reported stall and the confirming sample.
pub const STALL_CONFIRM_AFTER_MS: i64 = 12 * 60 * 1_000;

/// One sampled process row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessSample {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub command: Option<String>,
    /// Cumulative kernel + user CPU time in milliseconds.
    pub cpu_ms: u64,
}

impl ProcessSample {
    pub fn cpu_seconds(&self) -> f64 {
        self.cpu_ms as f64 / 1_000.0
    }
}

/// Snapshot of a root process and its living descendants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeSample {
    pub at_ms: i64,
    pub root_pid: u32,
    pub total_cpu_ms: u64,
    pub processes: Vec<ProcessSample>,
    /// Living descendant PIDs excluding `root_pid`.
    pub child_pids: BTreeSet<u32>,
}

impl TreeSample {
    pub fn from_processes(at_ms: i64, root_pid: u32, processes: Vec<ProcessSample>) -> Self {
        let total_cpu_ms = processes.iter().map(|p| p.cpu_ms).sum();
        let child_pids = processes
            .iter()
            .filter(|p| p.pid != root_pid)
            .map(|p| p.pid)
            .collect();
        Self {
            at_ms,
            root_pid,
            total_cpu_ms,
            processes,
            child_pids,
        }
    }

    pub fn total_cpu_seconds(&self) -> f64 {
        self.total_cpu_ms as f64 / 1_000.0
    }

    pub fn pids(&self) -> BTreeSet<u32> {
        self.processes.iter().map(|p| p.pid).collect()
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Return every process descended from `root_pid`, including `root_pid` itself.
/// Guarded against parent cycles caused by PID reuse.
pub fn descendants_of(all: &[ProcessSample], root_pid: u32) -> Vec<ProcessSample> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut by_pid: HashMap<u32, &ProcessSample> = HashMap::new();
    for row in all {
        by_pid.insert(row.pid, row);
        children.entry(row.ppid).or_default().push(row.pid);
    }

    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if let Some(proc_row) = by_pid.get(&pid) {
            found.push((*proc_row).clone());
        }
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().copied());
        }
    }
    found
}

/// Lower bound on CPU milliseconds burned by `current` since `previous`, computed per-PID.
///
/// Mirrors `treeCpuGain` in `src/daemon/stall.ts` — never subtracts raw tree totals.
pub fn tree_cpu_gain(previous: &TreeSample, current: &TreeSample) -> u64 {
    let prev_by_pid: BTreeMap<u32, u64> = previous
        .processes
        .iter()
        .map(|p| (p.pid, p.cpu_ms))
        .collect();
    let mut gained = 0u64;
    for proc_row in &current.processes {
        match prev_by_pid.get(&proc_row.pid) {
            None => gained = gained.saturating_add(proc_row.cpu_ms),
            Some(&prev_cpu) if proc_row.cpu_ms < prev_cpu => {
                gained = gained.saturating_add(proc_row.cpu_ms);
            }
            Some(&prev_cpu) => {
                gained = gained.saturating_add(proc_row.cpu_ms - prev_cpu);
            }
        }
    }
    gained
}

/// Whether any process entered or left the tree between `previous` and `current`.
pub fn tree_process_turnover(previous: &TreeSample, current: &TreeSample) -> bool {
    if previous.processes.len() != current.processes.len() {
        return true;
    }
    let prev_pids: HashSet<u32> = previous.processes.iter().map(|p| p.pid).collect();
    current.processes.iter().any(|p| !prev_pids.contains(&p.pid))
}

/// Mirrors `looksStuck` in `src/daemon/stall.ts`.
pub fn looks_stuck(
    previous: Option<&TreeSample>,
    current: &TreeSample,
    min_gap_ms: Option<i64>,
    min_cpu_ms: Option<u64>,
) -> bool {
    let Some(prev) = previous else {
        return false;
    };
    let gap = current.at_ms.saturating_sub(prev.at_ms);
    if current.processes.is_empty() {
        return false;
    }
    if gap < min_gap_ms.unwrap_or(MIN_SAMPLE_GAP_MS) {
        return false;
    }
    if current.total_cpu_ms < prev.total_cpu_ms {
        return false;
    }
    if tree_process_turnover(prev, current) {
        return false;
    }
    let threshold_ms = min_cpu_ms.unwrap_or_else(|| {
        let scaled = (IDLE_CPU_MS_PER_MINUTE * (gap as f64)) / 60_000.0;
        (scaled.max(MIN_PROGRESS_CPU_MS as f64)) as u64
    });
    tree_cpu_gain(prev, current) < threshold_ms
}

/// Mirrors `stallConfirmed` in `src/daemon/stall.ts`.
pub fn stall_confirmed(
    reported: &TreeSample,
    current: &TreeSample,
    min_gap_ms: Option<i64>,
    min_cpu_ms: Option<u64>,
) -> bool {
    looks_stuck(
        Some(reported),
        current,
        Some(min_gap_ms.unwrap_or(STALL_CONFIRM_AFTER_MS)),
        min_cpu_ms,
    )
}

/// Take a native snapshot of `root_pid` and all its living descendants.
///
/// Returns `None` if the OS process table cannot be read.
pub fn sample_process_tree(root_pid: u32) -> Option<TreeSample> {
    if root_pid == 0 {
        return None;
    }

    #[cfg(windows)]
    {
        sample_windows_tree(root_pid)
    }

    #[cfg(target_os = "linux")]
    {
        sample_linux_tree(root_pid)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = root_pid;
        None
    }
}

#[cfg(windows)]
fn sample_windows_tree(root_pid: u32) -> Option<TreeSample> {
    use crate::win32::{
        filetime_to_100ns, query_process_image_name, query_process_times,
        snapshot_process_entries, HandleGuard, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let entries = snapshot_process_entries().ok()?;
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut name_by_pid: HashMap<u32, String> = HashMap::new();
    let mut ppid_by_pid: HashMap<u32, u32> = HashMap::new();
    for (pid, ppid, name) in entries {
        ppid_by_pid.insert(pid, ppid);
        name_by_pid.insert(pid, name);
        children.entry(ppid).or_default().push(pid);
    }

    // Collect only `root_pid` and its descendants before opening process handles.
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if name_by_pid.contains_key(&pid) {
            selected.push(pid);
        }
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().copied());
        }
    }

    let mut rows = Vec::with_capacity(selected.len());
    for pid in selected {
        let ppid = ppid_by_pid.get(&pid).copied().unwrap_or(0);
        let fallback_name = name_by_pid.get(&pid).cloned().unwrap_or_default();
        let mut cpu_ms = 0u64;
        let mut image_path = None;

        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if let Some(handle) = HandleGuard::from_raw(raw) {
            if let Some((_, kernel, user)) = query_process_times(handle.as_raw()) {
                let total_100ns = filetime_to_100ns(kernel).saturating_add(filetime_to_100ns(user));
                cpu_ms = total_100ns / 10_000;
            }
            image_path = query_process_image_name(handle.as_raw());
        }

        let name = if !fallback_name.is_empty() {
            fallback_name
        } else {
            image_path
                .as_deref()
                .and_then(|p| p.rsplit(['\\', '/']).next())
                .unwrap_or("")
                .to_string()
        };

        rows.push(ProcessSample {
            pid,
            ppid,
            name,
            command: image_path,
            cpu_ms,
        });
    }

    Some(TreeSample::from_processes(now_unix_ms(), root_pid, rows))
}

#[cfg(target_os = "linux")]
fn sample_linux_tree(root_pid: u32) -> Option<TreeSample> {
    extern "C" {
        fn sysconf(name: i32) -> i64;
    }
    const SC_CLK_TCK: i32 = 2;
    let clk_tck = unsafe { sysconf(SC_CLK_TCK) };
    if clk_tck <= 0 {
        return None;
    }
    let clk_tck = clk_tck as u64;

    let read_dir = std::fs::read_dir("/proc").ok()?;
    let mut all = Vec::new();
    for entry in read_dir.flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        let stat_path = entry.path().join("stat");
        let Ok(stat) = std::fs::read_to_string(stat_path) else {
            continue;
        };
        let Some(lparen) = stat.find('(') else {
            continue;
        };
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let name = stat[lparen + 1..rparen].to_string();
        let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
        // After `)`: index 0=state, 1=ppid, 11=utime, 12=stime.
        let ppid = fields.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let utime = fields.get(11).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let stime = fields.get(12).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let cpu_ms = ((utime.saturating_add(stime)) as u128 * 1000 / clk_tck as u128) as u64;
        let command = std::fs::read(entry.path().join("cmdline"))
            .ok()
            .filter(|b| !b.is_empty())
            .map(|bytes| {
                bytes
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            });
        all.push(ProcessSample {
            pid,
            ppid,
            name,
            command,
            cpu_ms,
        });
    }

    let procs = descendants_of(&all, root_pid);
    Some(TreeSample::from_processes(now_unix_ms(), root_pid, procs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_row(pid: u32, ppid: u32, cpu_ms: u64) -> ProcessSample {
        ProcessSample {
            pid,
            ppid,
            name: format!("p{pid}"),
            command: None,
            cpu_ms,
        }
    }

    #[test]
    fn tree_cpu_gain_handles_child_replacement_and_reset() {
        let prev = TreeSample::from_processes(0, 1, vec![proc_row(1, 0, 10_000), proc_row(2, 1, 5_000)]);
        // Child 2 exits and child 3 spawns with 1_200 ms CPU; total dropped below prev!
        let curr = TreeSample::from_processes(
            60_000,
            1,
            vec![proc_row(1, 0, 10_400), proc_row(3, 1, 1_200)],
        );
        assert!(curr.total_cpu_ms < prev.total_cpu_ms);
        assert_eq!(tree_cpu_gain(&prev, &curr), 1_600);
        assert!(tree_process_turnover(&prev, &curr));
        assert!(!looks_stuck(Some(&prev), &curr, None, None));

        // PID counter reset (lower CPU than previous) counts new reading directly.
        let reset_curr =
            TreeSample::from_processes(60_000, 1, vec![proc_row(1, 0, 10_000), proc_row(2, 1, 700)]);
        assert_eq!(tree_cpu_gain(&prev, &reset_curr), 700);
    }

    #[test]
    fn looks_stuck_and_stall_confirmed_match_thresholds() {
        let base = TreeSample::from_processes(0, 1, vec![proc_row(1, 0, 10_000), proc_row(2, 1, 2_000)]);
        let flat_60s =
            TreeSample::from_processes(60_000, 1, vec![proc_row(1, 0, 10_100), proc_row(2, 1, 2_100)]);
        assert!(!looks_stuck(None, &flat_60s, None, None));
        assert!(looks_stuck(Some(&base), &flat_60s, None, None));
        assert!(!stall_confirmed(&base, &flat_60s, None, None));

        // 12 minutes later: idle budget is 0.3s/min * 12 = 3.6s (3600ms).
        let flat_12m = TreeSample::from_processes(
            STALL_CONFIRM_AFTER_MS,
            1,
            vec![proc_row(1, 0, 11_000), proc_row(2, 1, 3_000)],
        );
        assert!(stall_confirmed(&base, &flat_12m, None, None));

        let working_12m = TreeSample::from_processes(
            STALL_CONFIRM_AFTER_MS,
            1,
            vec![proc_row(1, 0, 13_000), proc_row(2, 1, 4_000)],
        );
        assert!(!stall_confirmed(&base, &working_12m, None, None));
    }

    #[test]
    fn descendants_of_guards_against_cycles() {
        let all = vec![
            proc_row(10, 20, 1),
            proc_row(20, 10, 2),
            proc_row(30, 20, 3),
            proc_row(99, 0, 4),
        ];
        let tree = descendants_of(&all, 10);
        let pids: BTreeSet<u32> = tree.iter().map(|p| p.pid).collect();
        assert_eq!(pids, BTreeSet::from([10, 20, 30]));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn live_self_process_tree_samples_cpu_and_children() {
        let self_pid = std::process::id();
        let before = sample_process_tree(self_pid).expect("sample self process tree");
        assert!(before.pids().contains(&self_pid));

        // Burn a small measurable amount of CPU on this thread.
        let start = std::time::Instant::now();
        let mut acc: u64 = 0;
        while start.elapsed() < std::time::Duration::from_millis(80) {
            for i in 0..10_000u64 {
                acc = acc.wrapping_mul(6364136223846793005).wrapping_add(i);
            }
        }
        std::hint::black_box(acc);

        let after = sample_process_tree(self_pid).expect("second sample");
        assert!(after.pids().contains(&self_pid));
        assert!(
            tree_cpu_gain(&before, &after) > 0,
            "expected positive CPU gain: before={}ms after={}ms",
            before.total_cpu_ms,
            after.total_cpu_ms
        );

        #[cfg(windows)]
        {
            use std::io::Write;
            use std::process::{Command, Stdio};

            // Spawn a self-exiting stdin-blocked child (`cmd.exe /d /c "set /p _="`, never `/s`).
            let mut cmd = Command::new("cmd.exe");
            crate::spawn_env::hide_window(&mut cmd);
            let mut child = cmd
                .args(["/d", "/c", "set /p _="])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn child");
            let child_pid = child.id();

            let with_child = sample_process_tree(self_pid).expect("sample with child");
            assert!(
                with_child.child_pids.contains(&child_pid),
                "expected child pid {child_pid} in {:?}",
                with_child.child_pids
            );

            // Cleanly end the child by closing stdin with a newline (never kill by PID).
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(b"\r\n");
            }
            let _ = child.wait();
        }
    }
}
