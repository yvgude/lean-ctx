//! Memory dump CLI: `lean-ctx memory dump` (alias: `lean-ctx memory-dump`).
//!
//! Prints every lean-ctx process's memory footprint (RSS, PSS, private, shared,
//! swap, threads) and the largest mappings inside the biggest process — so you can
//! see *what* is eating the machine. A baseline is persisted to
//! `<data_dir>/memory-dump-state.json` after every dump; once total RSS is ≥10%
//! larger than the last recorded dump, the run prints an attribution section
//! (per-process and per-mapping deltas) that accounts for the new data.
//!
//! Flags:
//!   `--purge`      — run `jemalloc_purge()` on this process before dumping
//!                    (frees retained jemalloc pages back to the OS)
//!   `--max-rss <N>` — stop and report only processes above/below N kB total RSS
//!
//! To limit heap growth in practice:
//!   - Use cgroups: `systemd-run --scope --property=MemoryMax=4G ./target/debug/lean-ctx serve --host 127.0.0.1 --port 8871 --auth-token --json --stateless`
//!   - Tune jemalloc via env var: `export JEMALLOC_CONF="dirty_decay_ms:0,abort:false,mtmpl:false,retire:false,msize:256M,msize_limit:4G"`
//!   - Set ulimit: `ulimit -v 4000000` (4GB virtual memory limit)
//!   - The lean-ctx serve process itself has no direct heap pruning knobs — jemalloc manages heap growth internally.
//!
//! To inspect heap contents, view individual smaps mappings below each process;
//! each `[anon]`/`[heap]` range can be read with `gdb` / `hexdump` / `xxd`.

use std::collections::BTreeMap;
use std::fs;

use serde::{Deserialize, Serialize};

use crate::config_io::write_atomic_with_backup;
use crate::core::data_dir::lean_ctx_data_dir;

/// Growth threshold: attribute the delta when total RSS is ≥10% larger than the
/// last recorded dump.
const GROWTH_THRESHOLD: f64 = 1.10;

/// Number of largest mappings shown per section.
const TOP_MAPPINGS: usize = 8;

/// Baseline written after every dump.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DumpState {
    total_rss_kb: u64,
    procs: BTreeMap<u32, ProcMem>,
}

/// One lean-ctx process's memory snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProcMem {
    pid: u32,
    comm: String,
    rss_kb: u64,
    pss_kb: u64,
    private_kb: u64,
    shared_kb: u64,
    swap_kb: u64,
    threads: u64,
}

/// Entry point. `args` are the words after `memory` (e.g. `["dump"]`).
pub(crate) fn cmd_memory_dump(args: &[String]) {
    if let Some(first) = args.first()
        && first != "dump"
        && !first.starts_with('-')
    {
        eprintln!("Usage: lean-ctx memory dump [--purge] [--max-rss <kb>]");
        std::process::exit(1);
    }
    let mut purge = false;
    let mut max_rss: Option<u64> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--purge" => purge = true,
            "--max-rss" => {
                if let Some(v) = iter.next() {
                    max_rss = v.parse::<u64>().ok();
                }
            }
            _ => {}
        }
    }
    if purge {
        crate::core::memory_guard::jemalloc_purge();
    }
    run_dump(max_rss);
}

fn run_dump(max_rss: Option<u64>) {
    let data_dir = match lean_ctx_data_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("memory-dump: cannot resolve data dir: {e}");
            std::process::exit(1);
        }
    };
    let state_file = data_dir.join("memory-dump-state.json");

    let prev_state: DumpState = fs::read_to_string(&state_file)
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_default();

    let (total_rss_kb, cur_procs) = snapshot();

    println!("=== lean-ctx memory dump ===");
    println!("total rss: {}", fmt_kb(total_rss_kb));
    println!("processes: {}", cur_procs.len());
    for (pid, p) in &cur_procs {
        println!(
            "  pid {pid} ({}) rss={} pss={} private={} shared={} swap={} threads={}",
            p.comm,
            fmt_kb(p.rss_kb),
            fmt_kb(p.pss_kb),
            fmt_kb(p.private_kb),
            fmt_kb(p.shared_kb),
            fmt_kb(p.swap_kb),
            p.threads,
        );
    }

    let prev_total = prev_state.total_rss_kb;
    let grew_10pct = prev_total > 0 && total_rss_kb as f64 >= prev_total as f64 * GROWTH_THRESHOLD;

    if prev_total == 0 {
        println!("\n(no previous baseline recorded — this dump is the baseline)");
    } else {
        let pct = (total_rss_kb as f64 / prev_total as f64) * 100.0;
        println!(
            "\nvs last dump: {pct:.1}% of previous total RSS ({})",
            fmt_kb(prev_total)
        );
        if grew_10pct {
            print_attribution(&cur_procs, &prev_state.procs);
        }
    }

    if let Some(limit) = max_rss {
        let over: Vec<_> = cur_procs.iter().filter(|(_, p)| p.rss_kb > limit).collect();
        if over.is_empty() {
            println!("\nall processes under max-rss limit ({})", fmt_kb(limit));
        } else {
            println!("\n=== processes over max-rss limit ({}) ===", fmt_kb(limit));
            for (pid, p) in over {
                println!("  pid {pid} rss={}", fmt_kb(p.rss_kb));
            }
        }
    }

    if let Some((pid, _)) = cur_procs.iter().max_by_key(|(_, p)| p.rss_kb) {
        println!("\n=== largest mappings (pid {pid}) ===");
        print_mappings(*pid);
        println!("\n=== top individual mappings (pid {pid}) ===");
        print_smaps_entries(*pid, 12);
    }

    let new_state = DumpState {
        total_rss_kb,
        procs: cur_procs,
    };
    let content = serde_json::to_string(&new_state).unwrap_or_default();
    if let Err(e) = write_atomic_with_backup(&state_file, &content) {
        eprintln!("memory-dump: failed to persist baseline: {e}");
        std::process::exit(1);
    }
}

/// Attribution section when growth ≥10%: which processes account for the new data.
fn print_attribution(cur: &BTreeMap<u32, ProcMem>, prev: &BTreeMap<u32, ProcMem>) {
    println!("\n=== ≥10% growth — accounting for the new data ===");
    let mut deltas: Vec<(u32, i64)> = cur
        .iter()
        .map(|(pid, p)| {
            let prev_rss = prev.get(pid).map_or(0, |pp| pp.rss_kb);
            (*pid, p.rss_kb as i64 - prev_rss as i64)
        })
        .filter(|(_, d)| *d != 0)
        .collect();
    deltas.sort_by(|a, b| b.1.cmp(&a.1));

    for (pid, delta) in deltas.iter().take(TOP_MAPPINGS) {
        let sign = if *delta >= 0 { '+' } else { '-' };
        let note = if prev.contains_key(pid) { "" } else { " (new process)" };
        println!("  pid {pid}{note}: {sign}{}", fmt_kb(delta.unsigned_abs()));
    }

    // Per-mapping attribution inside the single largest-growing process.
    if let Some((pid, delta)) = deltas.first()
        && *delta > 0
    {
        println!("  new data inside pid {pid} (top mappings now):");
        for (label, rss_kb) in top_mappings(*pid) {
            println!("    {label:<40} {}", fmt_kb(rss_kb));
        }
    }
}

/// Snapshot every lean-ctx process's memory via /proc.
fn snapshot() -> (u64, BTreeMap<u32, ProcMem>) {
    let mut procs = BTreeMap::new();
    for pid in lean_ctx_pids() {
        let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|c| c.trim().to_string())
            .unwrap_or_else(|_| format!("pid-{pid}"));

        let (rss_kb, swap_kb, threads) = parse_status(&proc_file(pid, "status").unwrap_or_default());
        let (pss_kb, private_kb, shared_kb) =
            parse_smaps_rollup(&proc_file(pid, "smaps_rollup").unwrap_or_default());

        procs.insert(
            pid,
            ProcMem {
                pid,
                comm,
                rss_kb,
                pss_kb,
                private_kb,
                shared_kb,
                swap_kb,
                threads,
            },
        );
    }
    let total_rss_kb = procs.values().map(|p| p.rss_kb).sum();
    (total_rss_kb, procs)
}

/// All lean-ctx processes found under /proc (by comm). Empty on non-Linux.
fn lean_ctx_pids() -> Vec<u32> {
    let entries = match fs::read_dir("/proc") {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(comm) = fs::read_to_string(format!("/proc/{name}/comm")) else {
            continue;
        };
        if comm.trim().contains("lean-ctx") {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

fn proc_file(pid: u32, file: &str) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/{file}")).ok()
}

/// Parse `/proc/<pid>/status` → (rss_kb, vmswap_kb, threads).
fn parse_status(status_text: &str) -> (u64, u64, u64) {
    let mut rss_kb: u64 = 0;
    let mut swap_kb: u64 = 0;
    let mut threads: u64 = 0;
    for line in status_text.lines() {
        let line = line.trim();
        let value = || {
            line.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
        };
        if line.starts_with("VmRSS:") {
            rss_kb = value().unwrap_or(0);
        } else if line.starts_with("VmSwap:") {
            swap_kb = value().unwrap_or(0);
        } else if line.starts_with("Threads:") {
            threads = value().unwrap_or(0);
        }
    }
    (rss_kb, swap_kb, threads)
}

/// Parse `/proc/<pid>/smaps_rollup` → (pss_kb, private_kb, shared_kb).
fn parse_smaps_rollup(text: &str) -> (u64, u64, u64) {
    let mut pss_kb: u64 = 0;
    let mut private_kb: u64 = 0;
    let mut shared_kb: u64 = 0;
    for line in text.lines() {
        let line = line.trim();
        let value = || {
            line.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
        };
        if line.starts_with("Pss:") {
            pss_kb = value().unwrap_or(0);
        } else if line.starts_with("Private_Clean:") || line.starts_with("Private_Dirty:") {
            private_kb = private_kb.saturating_add(value().unwrap_or(0));
        } else if line.starts_with("Shared_Clean:") || line.starts_with("Shared_Dirty:") {
            shared_kb = shared_kb.saturating_add(value().unwrap_or(0));
        }
    }
    (pss_kb, private_kb, shared_kb)
}

/// Aggregate `/proc/<pid>/smaps` per-mapping RSS and keep the largest labels.
fn parse_smaps_top(text: &str) -> Vec<(String, u64)> {
    let mut per_label: BTreeMap<String, u64> = BTreeMap::new();
    let mut current_label = String::new();
    let mut current_rss: u64 = 0;

    fn flush(per_label: &mut BTreeMap<String, u64>, label: &str, rss: u64) {
        if rss == 0 {
            return;
        }
        *per_label.entry(label.to_string()).or_insert(0) += rss;
    }

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        // Mapping headers: "addr perms offset dev inode [path]" — perms is 4 chars
        // made only of r/w/x/s/p (e.g. "r-xp", "rw-p").
        let is_header = parts.len() >= 5
            && parts.len() <= 6
            && parts[1].len() == 4
            && parts[1]
                .bytes()
                .all(|b| matches!(b, b'r' | b'w' | b'x' | b's' | b'p' | b'-'));
        if is_header {
            flush(&mut per_label, &current_label, current_rss);
            current_label.clear();
            current_rss = 0;
            match parts.get(5) {
                Some(path) if path.starts_with('[') => current_label = (*path).to_string(),
                Some(path) => {
                    let base = path.split('/').next_back().unwrap_or(path);
                    current_label = (*base).to_string();
                }
                None => current_label = "[anon]".to_string(),
            }
        } else if line.starts_with("Rss:") {
            current_rss = current_rss.saturating_add(
                line.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0),
            );
        }
    }
    flush(&mut per_label, &current_label, current_rss);

    let mut entries: Vec<(String, u64)> = per_label.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1));
    entries.truncate(TOP_MAPPINGS);
    entries
}

/// Top mappings for a process by aggregated Rss.
fn top_mappings(pid: u32) -> Vec<(String, u64)> {
    fs::read_to_string(format!("/proc/{pid}/smaps"))
        .map(|t| parse_smaps_top(&t))
        .unwrap_or_default()
}

fn print_mappings(pid: u32) {
    let top = top_mappings(pid);
    if top.is_empty() {
        println!("  (no smaps available)");
        return;
    }
    for (label, rss_kb) in top {
        println!("  {label:<40} {}", fmt_kb(rss_kb));
    }
}

/// One individual smaps mapping: address range, permissions, RSS.
struct SmapsEntry {
    range: String,
    perms: String,
    rss_kb: u64,
}

fn parse_smaps_entries(text: &str) -> Vec<SmapsEntry> {
    let mut entries: Vec<SmapsEntry> = Vec::new();
    let mut current: Option<SmapsEntry> = None;

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let is_header = parts.len() >= 5
            && parts[1].len() == 4
            && parts[1]
                .bytes()
                .all(|b| matches!(b, b'r' | b'w' | b'x' | b's' | b'p' | b'-'));
        if is_header {
            if let Some(e) = current.take() {
                entries.push(e);
            }
            current = Some(SmapsEntry {
                range: parts[0].to_string(),
                perms: parts[1].to_string(),
                rss_kb: 0,
            });
        } else if line.starts_with("Rss:")
            && let Some(e) = current.as_mut()
        {
            e.rss_kb = e.rss_kb.saturating_add(
                line.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0),
            );
        }
    }
    if let Some(e) = current.take() {
        entries.push(e);
    }
    entries
}

/// Print the top individual mappings (address ranges) by RSS — the actual heap
/// regions you can inspect with gdb / hexdump / xxd.
fn print_smaps_entries(pid: u32, limit: usize) {
    let Ok(text) = fs::read_to_string(format!("/proc/{pid}/smaps")) else {
        println!("  (no smaps available)");
        return;
    };
    let mut entries = parse_smaps_entries(&text);
    entries.sort_by(|a, b| b.rss_kb.cmp(&a.rss_kb));
    entries.truncate(limit);
    for e in entries {
        println!("  {:<30} {} {}", e.range, e.perms, fmt_kb(e.rss_kb));
    }
}


/// Human-readable kB formatting.
fn fmt_kb(kb: u64) -> String {
    let mut f = kb as f64;
    for unit in ["kB", "MB", "GB", "TB"] {
        if f < 1024.0 {
            return format!("{f:.2} {unit}");
        }
        f /= 1024.0;
    }
    format!("{f:.2} PB")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_fields() {
        let status = "Name:\tlean-ctx\nVmRSS:\t  10240 kB\nVmSwap:\t     0 kB\nThreads:\t12\n";
        let (rss, swap, threads) = parse_status(status);
        assert_eq!((rss, swap, threads), (10240, 0, 12));
    }

    #[test]
    fn parses_smaps_rollup() {
        let rollup = "Rss:\t 2048 kB\nPss:\t 1536 kB\nPrivate_Clean:\t 512 kB\nPrivate_Dirty:\t 1024 kB\nShared_Clean:\t 256 kB\nShared_Dirty:\t 256 kB\n";
        let (pss, private, shared) = parse_smaps_rollup(rollup);
        assert_eq!((pss, private, shared), (1536, 1536, 512));
    }

    #[test]
    fn smaps_top_aggregates_by_label() {
        let smaps = "7f0000000000 rw-p 00000000 08:01 1 \n\
                     Size: 100 kB\nRss: 400 kB\n\
                     7f0000001000 rw-p 00000000 08:01 2 [heap]\n\
                     Size: 100 kB\nRss: 200 kB\n\
                     7f0000002000 rw-p 00000000 08:01 3 [heap]\n\
                     Size: 100 kB\nRss: 100 kB\n";
        let top = parse_smaps_top(smaps);
        // [heap] aggregates 300, anon 400 → sorted desc: anon first.
        assert_eq!(top[0], ("[anon]".to_string(), 400));
        assert_eq!(top[1], ("[heap]".to_string(), 300));
    }

    #[test]
    fn growth_threshold_crosses_at_10pct() {
        assert!(1000_u64 as f64 >= 900_u64 as f64 * GROWTH_THRESHOLD);
        assert!(1000_u64 as f64 >= 999_u64 as f64 * GROWTH_THRESHOLD);
        assert!(!(1000_u64 as f64 >= 950_u64 as f64 * GROWTH_THRESHOLD));
    }

    #[test]
    fn fmt_kb_renders_units() {
        assert_eq!(fmt_kb(512), "512.00 kB");
        assert_eq!(fmt_kb(2048), "2.00 MB");
        assert_eq!(fmt_kb(3 * 1024 * 1024), "3.00 GB");
    }
}
