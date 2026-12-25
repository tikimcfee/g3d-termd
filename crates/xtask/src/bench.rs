//! Release benchmark harness with JSON snapshots and before-vs-after comparison
//! (`xtask bench --save <json> | --compare <json>`).
//!
//! Runs:
//! 1. `cargo test --release -p g3d-vt --test baseline_bench -- --nocapture`
//! 2. `cargo test --release -p g3d-termd --bin g3d-termd bench_extract_cells -- --ignored --nocapture`
//! 3. `cargo build --release -p g3d-termd -p g3d` (recording binary sizes)
//!
//! Always fails loud if any steady-state VT workload records `allocs_per_mb > 0`.

use crate::check::cargo_bin;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const SCHEMA_VERSION: u32 = 1;
const RELEASE_BINS: [&str; 2] = ["g3d-termd", "g3d"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BenchReport {
    pub schema_version: u32,
    pub git_rev: String,
    pub vt_workloads: Vec<VtWorkloadMetric>,
    pub vt_memory_bytes_per_row: u64,
    pub vt_reflow_ms: Vec<(String, f64)>,
    pub cells_extract_us: Vec<(String, f64)>,
    pub binary_sizes: Vec<(String, u64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VtWorkloadMetric {
    pub name: String,
    pub mb_per_sec: f64,
    pub allocs_per_mb: u64,
    pub alloc_bytes_per_mb: u64,
}

#[derive(Debug, Clone)]
pub struct BenchOpts {
    pub save: Option<PathBuf>,
    pub compare: Option<PathBuf>,
    pub max_binary_growth_pct: f64,
}

#[derive(Debug, Default)]
struct ParsedVtBench {
    vt_workloads: Vec<VtWorkloadMetric>,
    vt_memory_bytes_per_row: Option<u64>,
    vt_reflow_ms: Vec<(String, f64)>,
}

fn non_zero_preserving_u64(v: f64) -> Result<u64, String> {
    if !v.is_finite() || v < 0.0 {
        return Err(format!("invalid non-negative metric value: {v}"));
    }
    if v > 0.0 && v < 1.0 { Ok(1) } else { Ok(v.round() as u64) }
}

fn parse_key_value_f64(line: &str, key: &str) -> Result<f64, String> {
    let idx = line.find(key).ok_or_else(|| format!("missing `{key}` in benchmark line: {line:?}"))?;
    let after = &line[idx + key.len()..];
    let token = after
        .split_whitespace()
        .next()
        .ok_or_else(|| format!("missing value after `{key}` in benchmark line: {line:?}"))?;
    token.parse::<f64>().map_err(|e| format!("invalid float `{token}` for `{key}` in {line:?}: {e}"))
}

fn parse_vt_bench_output(output: &str) -> Result<ParsedVtBench, String> {
    let mut parsed = ParsedVtBench::default();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("baseline feed ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() < 4 || parts[3] != "MB/s" {
                return Err(format!("malformed `baseline feed` line: {line:?}"));
            }
            let workload = parts[0];
            let sb_label = parts[1];
            let mb_per_sec: f64 =
                parts[2].parse().map_err(|e| format!("invalid MB/s `{}` in {line:?}: {e}", parts[2]))?;
            let allocs_per_mb = non_zero_preserving_u64(parse_key_value_f64(line, "allocs/MB=")?)?;
            let alloc_bytes_per_mb = non_zero_preserving_u64(parse_key_value_f64(line, "alloc_B/MB=")?)?;
            parsed.vt_workloads.push(VtWorkloadMetric {
                name: format!("{workload}/{sb_label}"),
                mb_per_sec,
                allocs_per_mb,
                alloc_bytes_per_mb,
            });
        } else if line.starts_with("baseline memory ") {
            let suffix_pos = line
                .find(" B/row)")
                .ok_or_else(|| format!("malformed `baseline memory` line (missing ` B/row)`): {line:?}"))?;
            let before = &line[..suffix_pos];
            let open_pos =
                before.rfind('(').ok_or_else(|| format!("malformed `baseline memory` line (missing `(`): {line:?}"))?;
            let num_str = before[open_pos + 1..].trim();
            let val: f64 = num_str.parse().map_err(|e| format!("invalid B/row `{num_str}` in {line:?}: {e}"))?;
            parsed.vt_memory_bytes_per_row = Some(non_zero_preserving_u64(val)?);
        } else if line.starts_with("baseline reflow ") {
            let (_, rhs) = line.split_once(':').ok_or_else(|| format!("malformed `baseline reflow` line: {line:?}"))?;
            for item in rhs.split(',') {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                let (label, ms_raw) =
                    item.split_once('=').ok_or_else(|| format!("malformed reflow entry `{item}` in {line:?}"))?;
                let ms_str = ms_raw
                    .trim()
                    .strip_suffix("ms")
                    .ok_or_else(|| format!("reflow timing `{ms_raw}` missing `ms` suffix in {line:?}"))?;
                let ms: f64 =
                    ms_str.trim().parse().map_err(|e| format!("invalid reflow ms `{ms_str}` in {line:?}: {e}"))?;
                parsed.vt_reflow_ms.push((label.trim().to_owned(), ms));
            }
        }
    }

    if parsed.vt_workloads.is_empty() {
        return Err("no `baseline feed ...` lines found in `g3d-vt` baseline_bench output".to_owned());
    }
    if parsed.vt_memory_bytes_per_row.is_none() {
        return Err("no `baseline memory ...` line found in `g3d-vt` baseline_bench output".to_owned());
    }
    if parsed.vt_reflow_ms.is_empty() {
        return Err("no `baseline reflow ...` line found in `g3d-vt` baseline_bench output".to_owned());
    }
    Ok(parsed)
}

fn parse_cells_extract_output(output: &str) -> Result<Vec<(String, f64)>, String> {
    let mut metrics = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        let Some(rest) = line.strip_prefix("extract ") else { continue };
        let Some((label, rhs)) = rest.split_once(':') else {
            return Err(format!("malformed `extract` line: {line:?}"));
        };
        let us_str =
            rhs.trim().strip_suffix("us/call").ok_or_else(|| format!("`extract` line missing `us/call`: {line:?}"))?;
        let us: f64 = us_str.trim().parse().map_err(|e| format!("invalid us/call `{us_str}` in {line:?}: {e}"))?;
        metrics.push((label.trim().to_owned(), us));
    }
    if metrics.is_empty() {
        return Err("no `extract <name>: <N> us/call` lines found in `bench_extract_cells` output".to_owned());
    }
    Ok(metrics)
}

/// Fails loud if any steady-state VT workload allocated (`allocs_per_mb > 0`).
pub fn verify_zero_steady_state_allocs(report: &BenchReport) -> Result<(), String> {
    let offenders: Vec<String> = report
        .vt_workloads
        .iter()
        .filter(|w| w.allocs_per_mb > 0)
        .map(|w| format!("{} (allocs/MB={}, alloc_B/MB={})", w.name, w.allocs_per_mb, w.alloc_bytes_per_mb))
        .collect();
    if !offenders.is_empty() {
        return Err(format!(
            "steady-state zero-alloc invariant violated in {} workload(s): {}",
            offenders.len(),
            offenders.join(", ")
        ));
    }
    Ok(())
}

/// Expected steady-state VT workload count printed by `crates/g3d-vt/tests/baseline_bench.rs`
/// (5 workload families x 2 scrollback depths).
const EXPECTED_VT_WORKLOADS: usize = 10;

/// Fails loud if any binary in `current` is missing from `baseline` (or has baseline size 0),
/// or grew past `max_growth_pct` relative to `baseline` (`D3`).
pub fn check_binary_growth(baseline: &BenchReport, current: &BenchReport, max_growth_pct: f64) -> Result<(), String> {
    if !max_growth_pct.is_finite() || max_growth_pct < 0.0 {
        return Err(format!("invalid --max-binary-growth-pct: {max_growth_pct}"));
    }
    if current.binary_sizes.is_empty() {
        return Err("current benchmark report contains no binary sizes".to_owned());
    }
    let base_map: HashMap<&str, u64> = baseline.binary_sizes.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    let mut violations = Vec::new();
    for (bin, cur_size) in &current.binary_sizes {
        let Some(&base_size) = base_map.get(bin.as_str()) else {
            violations.push(format!("{bin}: missing from baseline report"));
            continue;
        };
        if base_size == 0 {
            violations.push(format!("{bin}: baseline size is 0 B"));
            continue;
        }
        let growth_pct = (*cur_size as f64 - base_size as f64) / base_size as f64 * 100.0;
        if growth_pct > max_growth_pct {
            violations.push(format!(
                "{bin}: {base_size} B -> {cur_size} B (+{growth_pct:.2}% exceeds limit +{max_growth_pct:.2}%)"
            ));
        }
    }
    if !violations.is_empty() {
        return Err(format!("binary size comparison failed: {}", violations.join("; ")));
    }
    Ok(())
}

/// Fails loud if `baseline` and `current` do not cover the same set of VT workloads (`D3`), so a
/// truncated or stale baseline never silently exits 0.
pub fn check_baseline_workload_parity(baseline: &BenchReport, current: &BenchReport) -> Result<(), String> {
    let base_names: std::collections::BTreeSet<&str> = baseline.vt_workloads.iter().map(|w| w.name.as_str()).collect();
    let cur_names: std::collections::BTreeSet<&str> = current.vt_workloads.iter().map(|w| w.name.as_str()).collect();
    let missing_in_base: Vec<&str> = cur_names.difference(&base_names).copied().collect();
    let missing_in_cur: Vec<&str> = base_names.difference(&cur_names).copied().collect();
    if missing_in_base.is_empty() && missing_in_cur.is_empty() {
        return Ok(());
    }
    let mut parts = Vec::new();
    if !missing_in_base.is_empty() {
        parts.push(format!("missing in baseline: {}", missing_in_base.join(", ")));
    }
    if !missing_in_cur.is_empty() {
        parts.push(format!("vanished from current: {}", missing_in_cur.join(", ")));
    }
    Err(format!("VT workload mismatch between baseline and current report ({})", parts.join("; ")))
}

/// Atomically writes `report` as pretty-printed JSON to `path`.
pub fn save_report(report: &BenchReport, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(report).map_err(|e| format!("serialize BenchReport: {e}"))?;
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp.{}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    fs::write(&tmp, format!("{json}\n")).and_then(|()| fs::rename(&tmp, path)).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("cannot save {}: {e}", path.display())
    })
}

/// Loads a previously saved [`BenchReport`] JSON file and checks its `schema_version`.
pub fn load_report(path: &Path) -> Result<BenchReport, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let report: BenchReport =
        serde_json::from_str(&text).map_err(|e| format!("invalid benchmark JSON in {}: {e}", path.display()))?;
    if report.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "{}: unsupported schema_version {} (expected {SCHEMA_VERSION})",
            path.display(),
            report.schema_version
        ));
    }
    Ok(report)
}

fn fmt_delta_pct(before: f64, after: f64) -> String {
    if before == 0.0 {
        return "n/a".to_owned();
    }
    let pct = (after - before) / before * 100.0;
    format!("{pct:+.1}%")
}

fn fmt_ratio(num: f64, den: f64) -> String {
    if den <= 0.0 || num <= 0.0 {
        return "n/a".to_owned();
    }
    format!("{:.2}x", num / den)
}

fn index_occurrences<'a, T: Copy>(items: &'a [(String, T)]) -> HashMap<(&'a str, usize), T> {
    let mut counts: HashMap<&'a str, usize> = HashMap::new();
    let mut map = HashMap::new();
    for (name, val) in items {
        let occ = counts.entry(name.as_str()).or_insert(0);
        map.insert((name.as_str(), *occ), *val);
        *occ += 1;
    }
    map
}

/// Formats a standalone summary table for a single [`BenchReport`].
pub fn format_summary(report: &BenchReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Benchmark Summary (rev `{}`)", report.git_rev);
    let _ = writeln!(out);
    let _ = writeln!(out, "## VT Throughput (`g3d-vt` baseline_bench)");
    let _ = writeln!(out, "| Workload | MB/s | allocs/MB | alloc B/MB |");
    let _ = writeln!(out, "|---|---:|---:|---:|");
    for w in &report.vt_workloads {
        let _ =
            writeln!(out, "| `{}` | {:.1} | {} | {} |", w.name, w.mb_per_sec, w.allocs_per_mb, w.alloc_bytes_per_mb);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## VT Memory & Reflow (5k lines)");
    let _ = writeln!(out, "- Live heap: **{} B/row**", report.vt_memory_bytes_per_row);
    for (step, ms) in &report.vt_reflow_ms {
        let _ = writeln!(out, "- Reflow `{step}`: **{ms:.2} ms**");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Packed Cells Extraction (`g3d-termd`)");
    for (name, us) in &report.cells_extract_us {
        let _ = writeln!(out, "- `{name}`: **{us:.2} us/call**");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Release Binary Sizes");
    for (bin, bytes) in &report.binary_sizes {
        let _ = writeln!(out, "- `{bin}`: **{} B** ({:.2} MiB)", bytes, *bytes as f64 / (1024.0 * 1024.0));
    }
    out
}

/// Formats a Markdown before-vs-after comparison table between `baseline` and `current`.
pub fn format_comparison(baseline: &BenchReport, current: &BenchReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Benchmark Comparison (`{}` -> `{}`)", baseline.git_rev, current.git_rev);
    let _ = writeln!(out);

    let _ = writeln!(out, "## VT Throughput (higher is better)");
    let _ = writeln!(out, "| Workload | Baseline MB/s | Current MB/s | Delta | Speedup | Allocs/MB |");
    let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|");
    let base_vt: HashMap<&str, &VtWorkloadMetric> =
        baseline.vt_workloads.iter().map(|w| (w.name.as_str(), w)).collect();
    for cur in &current.vt_workloads {
        if let Some(base) = base_vt.get(cur.name.as_str()) {
            let _ = writeln!(
                out,
                "| `{}` | {:.1} | {:.1} | {} | {} | {} |",
                cur.name,
                base.mb_per_sec,
                cur.mb_per_sec,
                fmt_delta_pct(base.mb_per_sec, cur.mb_per_sec),
                fmt_ratio(cur.mb_per_sec, base.mb_per_sec),
                cur.allocs_per_mb,
            );
        } else {
            let _ =
                writeln!(out, "| `{}` | n/a | {:.1} | n/a | n/a | {} |", cur.name, cur.mb_per_sec, cur.allocs_per_mb);
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "## VT Memory & Reflow (lower is better)");
    let _ = writeln!(out, "| Metric | Baseline | Current | Delta | Speedup |");
    let _ = writeln!(out, "|---|---:|---:|---:|---:|");
    let _ = writeln!(
        out,
        "| `memory/5k-lines` | {} B/row | {} B/row | {} | {} |",
        baseline.vt_memory_bytes_per_row,
        current.vt_memory_bytes_per_row,
        fmt_delta_pct(baseline.vt_memory_bytes_per_row as f64, current.vt_memory_bytes_per_row as f64),
        fmt_ratio(baseline.vt_memory_bytes_per_row as f64, current.vt_memory_bytes_per_row as f64),
    );

    let base_reflow = index_occurrences(&baseline.vt_reflow_ms);
    let mut cur_reflow_occ: HashMap<&str, usize> = HashMap::new();
    for (step, cur_ms) in &current.vt_reflow_ms {
        let occ = cur_reflow_occ.entry(step.as_str()).or_insert(0);
        let label = if *occ == 0 { format!("reflow/{step}") } else { format!("reflow/{step}#{}", *occ + 1) };
        if let Some(&base_ms) = base_reflow.get(&(step.as_str(), *occ)) {
            let _ = writeln!(
                out,
                "| `{label}` | {base_ms:.2} ms | {cur_ms:.2} ms | {} | {} |",
                fmt_delta_pct(base_ms, *cur_ms),
                fmt_ratio(base_ms, *cur_ms),
            );
        } else {
            let _ = writeln!(out, "| `{label}` | n/a | {cur_ms:.2} ms | n/a | n/a |");
        }
        *occ += 1;
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "## Packed Cells Extraction (lower is better)");
    let _ = writeln!(out, "| Case | Baseline us/call | Current us/call | Delta | Speedup |");
    let _ = writeln!(out, "|---|---:|---:|---:|---:|");
    let base_cells = index_occurrences(&baseline.cells_extract_us);
    let mut cur_cells_occ: HashMap<&str, usize> = HashMap::new();
    for (name, cur_us) in &current.cells_extract_us {
        let occ = cur_cells_occ.entry(name.as_str()).or_insert(0);
        if let Some(&base_us) = base_cells.get(&(name.as_str(), *occ)) {
            let _ = writeln!(
                out,
                "| `{name}` | {base_us:.2} | {cur_us:.2} | {} | {} |",
                fmt_delta_pct(base_us, *cur_us),
                fmt_ratio(base_us, *cur_us),
            );
        } else {
            let _ = writeln!(out, "| `{name}` | n/a | {cur_us:.2} | n/a | n/a |");
        }
        *occ += 1;
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "## Release Binary Sizes (lower is better)");
    let _ = writeln!(out, "| Binary | Baseline B | Current B | Delta |");
    let _ = writeln!(out, "|---|---:|---:|---:|");
    let base_bins: HashMap<&str, u64> = baseline.binary_sizes.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    for (bin, cur_bytes) in &current.binary_sizes {
        if let Some(&base_bytes) = base_bins.get(bin.as_str()) {
            let _ = writeln!(
                out,
                "| `{bin}` | {base_bytes} | {cur_bytes} | {} |",
                fmt_delta_pct(base_bytes as f64, *cur_bytes as f64)
            );
        } else {
            let _ = writeln!(out, "| `{bin}` | n/a | {cur_bytes} | n/a |");
        }
    }

    out
}

fn target_dir(root: &Path) -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => root.join(dir),
        None => root.join("target"),
    }
}

fn git_rev(root: &Path) -> String {
    Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn run_capture(root: &Path, args: &[&str]) -> Result<String, String> {
    println!("==> xtask bench: cargo {}", args.join(" "));
    let out = Command::new(cargo_bin())
        .current_dir(root)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run `cargo {}`: {e}", args.join(" ")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(format!(
            "`cargo {}` failed ({}):\n{}\n{}",
            args.join(" "),
            out.status,
            stdout.trim_end(),
            stderr.trim_end()
        ));
    }
    Ok(stdout)
}

/// Runs the release benchmarks, validates zero steady-state allocations, and saves / compares
/// according to `opts`.
pub fn run(root: &Path, opts: &BenchOpts) -> Result<(), String> {
    // Validate CLI cap upfront before spending ~20 s running release benchmarks (`J7`).
    if !opts.max_binary_growth_pct.is_finite() || opts.max_binary_growth_pct < 0.0 {
        return Err(format!("invalid --max-binary-growth-pct: {}", opts.max_binary_growth_pct));
    }
    let baseline = match &opts.compare {
        Some(path) => Some(load_report(path)?),
        None => None,
    };

    let vt_stdout =
        run_capture(root, &["test", "--release", "-p", "g3d-vt", "--test", "baseline_bench", "--", "--nocapture"])?;
    let parsed_vt = parse_vt_bench_output(&vt_stdout)?;
    if parsed_vt.vt_workloads.len() != EXPECTED_VT_WORKLOADS {
        return Err(format!(
            "expected {EXPECTED_VT_WORKLOADS} VT workloads from `baseline_bench`, parsed {}",
            parsed_vt.vt_workloads.len()
        ));
    }

    let cells_stdout = run_capture(
        root,
        &[
            "test",
            "--release",
            "-p",
            "g3d-termd",
            "--bin",
            "g3d-termd",
            "bench_extract_cells",
            "--",
            "--ignored",
            "--nocapture",
        ],
    )?;
    let cells_extract_us = parse_cells_extract_output(&cells_stdout)?;

    let _ = run_capture(root, &["build", "--release", "-p", "g3d-termd", "-p", "g3d"])?;
    let rel_dir = target_dir(root).join("release");
    let mut binary_sizes = Vec::with_capacity(RELEASE_BINS.len());
    for bin in RELEASE_BINS {
        let bin_path = rel_dir.join(bin);
        let len = fs::metadata(&bin_path).map_err(|e| format!("cannot stat {}: {e}", bin_path.display()))?.len();
        binary_sizes.push((bin.to_owned(), len));
    }

    let report = BenchReport {
        schema_version: SCHEMA_VERSION,
        git_rev: git_rev(root),
        vt_workloads: parsed_vt.vt_workloads,
        vt_memory_bytes_per_row: parsed_vt.vt_memory_bytes_per_row.unwrap_or(0),
        vt_reflow_ms: parsed_vt.vt_reflow_ms,
        cells_extract_us,
        binary_sizes,
    };

    verify_zero_steady_state_allocs(&report)?;

    if let Some(save_path) = &opts.save {
        save_report(&report, save_path)?;
        println!("saved benchmark report to {}", save_path.display());
    }

    if let Some(base) = &baseline {
        print!("{}", format_comparison(base, &report));
        check_baseline_workload_parity(base, &report)?;
        check_binary_growth(base, &report, opts.max_binary_growth_pct)?;
    } else {
        print!("{}", format_summary(&report));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    const SAMPLE_VT_OUTPUT: &str = "\
running 1 test
g3d-vt sizes: Cell=8 B, RowMeta=16 B, Style=24 B
baseline feed plain      sb=0     1420.5 MB/s    0.70 ns/B  allocs/MB=       0  alloc_B/MB=         0
baseline feed plain      sb=500   1210.0 MB/s    0.83 ns/B  allocs/MB=       0  alloc_B/MB=         0
baseline feed sgr        sb=0      510.2 MB/s    1.96 ns/B  allocs/MB=       0  alloc_B/MB=         0
baseline memory 5k lines: 4.18 MB live heap, 6810 sb rows (614 B/row), feed 380.2 MB/s
baseline reflow 5k lines: 80x40=1.24ms, 120x40=0.95ms, 200x50=1.52ms, 120x40=0.88ms
test stage2_parse_alloc_and_reflow_baseline ... ok
";

    const SAMPLE_CELLS_OUTPUT: &str = "\
running 1 test
extract unchanged: 0.24 us/call
extract one_row:   1.85 us/call
extract full_40r:  14.20 us/call
test cells::tests::bench_extract_cells ... ok
";

    fn sample_report(rev: &str, scale: f64, allocs: u64, bin_bytes: u64) -> BenchReport {
        let vt = parse_vt_bench_output(SAMPLE_VT_OUTPUT).unwrap();
        let cells = parse_cells_extract_output(SAMPLE_CELLS_OUTPUT).unwrap();
        BenchReport {
            schema_version: SCHEMA_VERSION,
            git_rev: rev.to_owned(),
            vt_workloads: vt
                .vt_workloads
                .into_iter()
                .map(|mut w| {
                    w.mb_per_sec *= scale;
                    w.allocs_per_mb = allocs;
                    w
                })
                .collect(),
            vt_memory_bytes_per_row: vt.vt_memory_bytes_per_row.unwrap(),
            vt_reflow_ms: vt.vt_reflow_ms.into_iter().map(|(k, v)| (k, v / scale)).collect(),
            cells_extract_us: cells.into_iter().map(|(k, v)| (k, v / scale)).collect(),
            binary_sizes: vec![("g3d-termd".to_owned(), bin_bytes), ("g3d".to_owned(), 2_000_000)],
        }
    }

    #[test]
    fn parsers_extract_all_vt_and_cells_metrics() {
        let vt = parse_vt_bench_output(SAMPLE_VT_OUTPUT).unwrap();
        assert_eq!(vt.vt_workloads.len(), 3);
        assert_eq!(vt.vt_workloads[0].name, "plain/sb=0");
        assert!((vt.vt_workloads[0].mb_per_sec - 1420.5).abs() < 1e-6);
        assert_eq!(vt.vt_workloads[0].allocs_per_mb, 0);
        assert_eq!(vt.vt_memory_bytes_per_row, Some(614));
        assert_eq!(
            vt.vt_reflow_ms,
            vec![
                ("80x40".to_owned(), 1.24),
                ("120x40".to_owned(), 0.95),
                ("200x50".to_owned(), 1.52),
                ("120x40".to_owned(), 0.88),
            ]
        );

        let cells = parse_cells_extract_output(SAMPLE_CELLS_OUTPUT).unwrap();
        assert_eq!(
            cells,
            vec![("unchanged".to_owned(), 0.24), ("one_row".to_owned(), 1.85), ("full_40r".to_owned(), 14.20),]
        );
    }

    #[test]
    fn json_save_and_load_roundtrips_exact() {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("xtask-bench-rt-{}-{id}", std::process::id()));
        let file = dir.join("nested/report.json");
        let report = sample_report("abc1234", 1.0, 0, 5_000_000);
        save_report(&report, &file).unwrap();
        let loaded = load_report(&file).unwrap();
        assert_eq!(loaded, report);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn steady_state_allocations_fail_loud() {
        let ok = sample_report("abc1234", 1.0, 0, 5_000_000);
        verify_zero_steady_state_allocs(&ok).unwrap();

        let bad_vt = SAMPLE_VT_OUTPUT.replace("allocs/MB=       0", "allocs/MB=      12");
        let parsed = parse_vt_bench_output(&bad_vt).unwrap();
        assert_eq!(parsed.vt_workloads[0].allocs_per_mb, 12);

        let bad = sample_report("abc1234", 1.0, 12, 5_000_000);
        let err = verify_zero_steady_state_allocs(&bad).unwrap_err();
        assert!(err.contains("zero-alloc invariant violated"), "{err}");
        assert!(err.contains("plain/sb=0"), "{err}");
    }

    #[test]
    fn compare_table_formats_deltas_and_enforces_binary_growth_limit() {
        let base = sample_report("base111", 1.0, 0, 5_000_000);
        let faster = sample_report("head222", 1.25, 0, 5_500_000);
        let table = format_comparison(&base, &faster);
        assert!(table.contains("# Benchmark Comparison (`base111` -> `head222`)"), "{table}");
        assert!(table.contains("`plain/sb=0`"), "{table}");
        assert!(table.contains("+25.0%"), "{table}");
        assert!(table.contains("1.25x"), "{table}");
        assert!(table.contains("`reflow/120x40#2`"), "{table}");
        assert!(table.contains("`unchanged`"), "{table}");
        assert!(table.contains("`g3d-termd`"), "{table}");

        // +10% growth passes a 15% cap, fails a 5% cap.
        check_baseline_workload_parity(&base, &faster).unwrap();
        check_binary_growth(&base, &faster, 15.0).unwrap();
        let err = check_binary_growth(&base, &faster, 5.0).unwrap_err();
        assert!(err.contains("g3d-termd"), "{err}");
        assert!(err.contains("exceeds limit"), "{err}");
    }

    #[test]
    fn compare_fails_loud_on_missing_baseline_binaries_or_mismatched_workloads() {
        let cur = sample_report("head222", 1.0, 0, 5_000_000);

        let mut empty_bins = sample_report("base111", 1.0, 0, 5_000_000);
        empty_bins.binary_sizes.clear();
        let err = check_binary_growth(&empty_bins, &cur, 15.0).unwrap_err();
        assert!(err.contains("missing from baseline"), "{err}");

        let mut zero_bin = sample_report("base111", 1.0, 0, 0);
        zero_bin.binary_sizes[0].1 = 0;
        let err = check_binary_growth(&zero_bin, &cur, 15.0).unwrap_err();
        assert!(err.contains("baseline size is 0 B"), "{err}");

        let mut truncated = sample_report("base111", 1.0, 0, 5_000_000);
        truncated.vt_workloads.pop();
        let err = check_baseline_workload_parity(&truncated, &cur).unwrap_err();
        assert!(err.contains("missing in baseline"), "{err}");
        assert!(err.contains("sgr/sb=0"), "{err}");

        let mut vanished = sample_report("base111", 1.0, 0, 5_000_000);
        vanished.vt_workloads.push(VtWorkloadMetric {
            name: "retired/sb=0".to_owned(),
            mb_per_sec: 100.0,
            allocs_per_mb: 0,
            alloc_bytes_per_mb: 0,
        });
        let err = check_baseline_workload_parity(&vanished, &cur).unwrap_err();
        assert!(err.contains("vanished from current"), "{err}");
        assert!(err.contains("retired/sb=0"), "{err}");
    }
}
