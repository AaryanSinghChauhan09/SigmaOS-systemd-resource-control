#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-systemd-resource-control: cgroup resource control model.
//!
//! - Resource-control directives parser for unit files:
//!   CPUWeight/CPUQuota/CPUQuotaPeriodSec, MemoryMin/Low/High/Max/
//!   SwapMax, TasksMax, IOWeight, IORead/WriteBandwidthMax,
//!   DeviceAllow, ManagedOOM* — across [Service]/[Slice]/[Scope].
//! - Byte/percent/time value parsing (`infinity`, `10%`, `100M`,
//!   `1h`, `max`).
//! - Live backend: `systemctl show` properties + cgroup v2 file
//!   verification (`cpu.weight`, `memory.high/max`, `pids.max`,
//!   `io.weight`).
//!
//! Env: `SIGMAOS_SYSTEMCTL`, `SIGMAOS_CGROUP_ROOT`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

fn systemctl_bin() -> String {
    std::env::var("SIGMAOS_SYSTEMCTL").unwrap_or_else(|_| "systemctl".into())
}

fn cgroup_root() -> PathBuf {
    std::env::var("SIGMAOS_CGROUP_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/sys/fs/cgroup"))
}

/// Byte-size value: `infinity`, `max`, or size with K/M/G/T suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteLimit {
    /// No limit.
    Infinity,
    /// Explicit byte count.
    Bytes(u64),
}

/// Parse a byte-size string (`infinity`, `max`, `100`, `512M`, `1G`).
pub fn parse_byte_limit(s: &str) -> Option<ByteLimit> {
    let t = s.trim();
    if t == "infinity" || t == "max" {
        return Some(ByteLimit::Infinity);
    }
    let (num, mult) = if let Some(rest) = t.strip_suffix('T') {
        (rest, 1u64 << 40)
    } else if let Some(rest) = t.strip_suffix('G') {
        (rest, 1u64 << 30)
    } else if let Some(rest) = t.strip_suffix('M') {
        (rest, 1u64 << 20)
    } else if let Some(rest) = t.strip_suffix('K') {
        (rest, 1u64 << 10)
    } else {
        (t, 1u64)
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .map(|n| ByteLimit::Bytes(n.saturating_mul(mult)))
}

/// CPU quota value: `infinity` or percentage (`50%`, `0.5s`? no —
/// CPUQuota= takes `%` or time-per-period like `200ms`/`1s` per 100ms).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CpuQuota {
    /// No quota.
    Infinity,
    /// Percent of one CPU (may exceed 100 for multi-core).
    Percent(f64),
}

/// Parse CPUQuota= value.
pub fn parse_cpu_quota(s: &str) -> Option<CpuQuota> {
    let t = s.trim();
    if t == "infinity" {
        return Some(CpuQuota::Infinity);
    }
    if let Some(pct) = t.strip_suffix('%') {
        return pct.trim().parse::<f64>().ok().map(CpuQuota::Percent);
    }
    // `Xms`/`Xs` per `Yms`/`Ys` period → percent = X/Y*100.
    let parts: Vec<&str> = t.split('/').collect();
    if parts.len() == 2 {
        let a = parse_duration_us(parts[0].trim())?;
        let b = parse_duration_us(parts[1].trim())?;
        if b > 0 {
            return Some(CpuQuota::Percent(a as f64 / b as f64 * 100.0));
        }
    }
    // Bare duration → percent of 100ms default period.
    parse_duration_us(t).map(|us| CpuQuota::Percent(us as f64 / 1000.0))
}

/// Parse a duration string to microseconds: `100ms`, `1s`, `1min`,
/// `1h`, `1d`, or bare number (seconds for quota contexts we treat as us? —
/// systemd timespan: bare = seconds).
fn parse_duration_us(s: &str) -> Option<u64> {
    let t = s.trim();
    for (suffix, mult) in [
        ("ms", 1_000u64),
        ("us", 1u64),
        ("s", 1_000_000u64),
        ("min", 60_000_000u64),
        ("h", 3_600_000_000u64),
        ("d", 86_400_000_000u64),
    ] {
        if let Some(rest) = t.strip_suffix(suffix) {
            // order matters: "min" before nothing conflicts; "ms" before "s"
            // handled since we check ms first? suffix list order: check longest first.
            return rest
                .trim()
                .parse::<u64>()
                .ok()
                .map(|n| n.saturating_mul(mult));
        }
    }
    // bare number = seconds
    t.parse::<u64>().ok().map(|n| n.saturating_mul(1_000_000))
}

/// Resource-control directives from a unit file.
#[derive(Debug, Clone, Default)]
pub struct ResourceControl {
    /// CPUWeight= (1–10000).
    pub cpu_weight: Option<u64>,
    /// CPUQuota=.
    pub cpu_quota: Option<CpuQuota>,
    /// CPUQuotaPeriodSec= microseconds.
    pub cpu_quota_period_us: Option<u64>,
    /// MemoryMin= bytes.
    pub memory_min: Option<ByteLimit>,
    /// MemoryLow=.
    pub memory_low: Option<ByteLimit>,
    /// MemoryHigh=.
    pub memory_high: Option<ByteLimit>,
    /// MemoryMax=.
    pub memory_max: Option<ByteLimit>,
    /// MemorySwapMax=.
    pub memory_swap_max: Option<ByteLimit>,
    /// TasksMax= (infinity allowed).
    pub tasks_max: Option<ByteLimit>,
    /// IOWeight= (1–10000).
    pub io_weight: Option<u64>,
    /// IOReadBandwidthMax= entries `dev bytes`.
    pub io_read_bw_max: Vec<(String, u64)>,
    /// IOWriteBandwidthMax=.
    pub io_write_bw_max: Vec<(String, u64)>,
    /// DeviceAllow= entries.
    pub device_allow: Vec<String>,
}

/// Parse resource-control keys from unit file text.
/// Only [Service]/[Slice]/[Scope] sections count (and [Unit]? no —
/// resource control lives in the exec-ish sections).
pub fn parse_resource_control(text: &str) -> ResourceControl {
    let mut rc = ResourceControl::default();
    let mut section = String::new();
    for raw in text.lines() {
        let s = raw.trim();
        if s.starts_with('[') {
            section = s.trim_matches(|c| c == '[' || c == ']').to_string();
            continue;
        }
        if !matches!(section.as_str(), "Service" | "Slice" | "Scope") {
            continue;
        }
        if s.starts_with('#') || s.starts_with(';') || s.is_empty() {
            continue;
        }
        let Some(eq) = s.find('=') else { continue };
        let key = s[..eq].trim();
        let val = s[eq + 1..].trim();
        match key {
            "CPUWeight" => rc.cpu_weight = val.parse().ok(),
            "CPUQuota" => rc.cpu_quota = parse_cpu_quota(val),
            "CPUQuotaPeriodSec" => rc.cpu_quota_period_us = parse_duration_us(val),
            "MemoryMin" => rc.memory_min = parse_byte_limit(val),
            "MemoryLow" => rc.memory_low = parse_byte_limit(val),
            "MemoryHigh" => rc.memory_high = parse_byte_limit(val),
            "MemoryMax" => rc.memory_max = parse_byte_limit(val),
            "MemorySwapMax" => rc.memory_swap_max = parse_byte_limit(val),
            "TasksMax" => rc.tasks_max = parse_byte_limit(val),
            "IOWeight" => rc.io_weight = val.parse().ok(),
            "IOReadBandwidthMax" => {
                for tok in val.split_whitespace() {
                    let mut it = tok.split_whitespace();
                    if let (Some(dev), Some(bw)) = (it.next(), it.next()) {
                        if let Some(ByteLimit::Bytes(n)) = parse_byte_limit(bw) {
                            rc.io_read_bw_max.push((dev.to_string(), n));
                        }
                    }
                }
            }
            "IOWriteBandwidthMax" => {
                for tok in val.split_whitespace() {
                    let mut it = tok.split_whitespace();
                    if let (Some(dev), Some(bw)) = (it.next(), it.next()) {
                        if let Some(ByteLimit::Bytes(n)) = parse_byte_limit(bw) {
                            rc.io_write_bw_max.push((dev.to_string(), n));
                        }
                    }
                }
            }
            "DeviceAllow" => {
                rc.device_allow
                    .extend(val.split_whitespace().map(String::from));
            }
            _ => {}
        }
    }
    rc
}

/// `systemctl show` backend for resource-control properties.
pub fn unit_resource_props(unit: &str) -> io::Result<BTreeMap<String, String>> {
    const PROPS: &[&str] = &[
        "CPUWeight",
        "CPUQuotaPerSecUSec",
        "CPUQuotaPeriodUSec",
        "MemoryMin",
        "MemoryLow",
        "MemoryHigh",
        "MemoryMax",
        "MemorySwapMax",
        "TasksMax",
        "IOWeight",
        "IODeviceWeight",
        "ManagedOOMSwap",
        "ManagedOOMMemoryPressure",
        "ManagedOOMMemoryPressureLimit",
    ];
    let out = Command::new(systemctl_bin())
        .args(["show", unit, "--no-pager"])
        .args(PROPS.iter().flat_map(|p| ["-p", p]))
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!("systemctl show {unit} failed")));
    }
    let mut map = BTreeMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    Ok(map)
}

/// Map a unit to its cgroup v2 path via `systemctl show ControlGroup`.
pub fn unit_cgroup(unit: &str) -> io::Result<Option<PathBuf>> {
    let out = Command::new(systemctl_bin())
        .args(["show", unit, "-p", "ControlGroup", "--no-pager"])
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!("systemctl show {unit} failed")));
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(v) = line.strip_prefix("ControlGroup=") {
            if v.is_empty() {
                return Ok(None);
            }
            return Ok(Some(cgroup_root().join(v.trim_start_matches('/'))));
        }
    }
    Ok(None)
}

/// Live cgroup file values for a cgroup path.
#[derive(Debug, Clone, Default)]
pub struct CgroupControls {
    /// cpu.weight (1–10000).
    pub cpu_weight: Option<u64>,
    /// cpu.max "quota period".
    pub cpu_max: Option<(u64, u64)>,
    /// memory.min/low/high/max bytes (u64::MAX = max).
    pub memory_min: Option<u64>,
    /// memory.low.
    pub memory_low: Option<u64>,
    /// memory.high.
    pub memory_high: Option<u64>,
    /// memory.max.
    pub memory_max: Option<u64>,
    /// pids.max.
    pub pids_max: Option<u64>,
    /// io.weight.
    pub io_weight: Option<u64>,
}

fn read_cgroup_file(base: &Path, name: &str) -> Option<String> {
    fs::read_to_string(base.join(name))
        .ok()
        .map(|s| s.trim().to_string())
}

fn parse_cgroup_bytes(v: &str) -> Option<u64> {
    match v {
        "max" | "infinity" => Some(u64::MAX),
        _ => v.parse().ok(),
    }
}

/// Read live control values from a cgroup dir.
pub fn cgroup_controls(path: &Path) -> CgroupControls {
    let mut c = CgroupControls::default();
    if let Some(v) = read_cgroup_file(path, "cpu.weight") {
        c.cpu_weight = v.parse().ok();
    }
    if let Some(v) = read_cgroup_file(path, "cpu.max") {
        // "max 100000" or "20000 100000"
        let mut it = v.split_whitespace();
        if let (Some(q), Some(p)) = (it.next(), it.next()) {
            if q != "max" {
                if let (Ok(a), Ok(b)) = (q.parse::<u64>(), p.parse::<u64>()) {
                    c.cpu_max = Some((a, b));
                }
            }
        }
    }
    for (file, slot) in [
        ("memory.min", 0u8),
        ("memory.low", 1),
        ("memory.high", 2),
        ("memory.max", 3),
    ] {
        if let Some(v) = read_cgroup_file(path, file) {
            let n = parse_cgroup_bytes(&v);
            match slot {
                0 => c.memory_min = n,
                1 => c.memory_low = n,
                2 => c.memory_high = n,
                _ => c.memory_max = n,
            }
        }
    }
    if let Some(v) = read_cgroup_file(path, "pids.max") {
        c.pids_max = parse_cgroup_bytes(&v);
    }
    if let Some(v) = read_cgroup_file(path, "io.weight") {
        c.io_weight = v.parse().ok();
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn byte_limit_parse() {
        assert_eq!(parse_byte_limit("infinity"), Some(ByteLimit::Infinity));
        assert_eq!(parse_byte_limit("max"), Some(ByteLimit::Infinity));
        assert_eq!(parse_byte_limit("512M"), Some(ByteLimit::Bytes(512 << 20)));
        assert_eq!(parse_byte_limit("1G"), Some(ByteLimit::Bytes(1 << 30)));
        assert_eq!(parse_byte_limit("1024"), Some(ByteLimit::Bytes(1024)));
    }

    #[test]
    fn cpu_quota_parse() {
        assert_eq!(parse_cpu_quota("infinity"), Some(CpuQuota::Infinity));
        assert_eq!(parse_cpu_quota("50%"), Some(CpuQuota::Percent(50.0)));
        assert_eq!(parse_cpu_quota("200%"), Some(CpuQuota::Percent(200.0)));
        let q = parse_cpu_quota("100ms/200ms").unwrap();
        match q {
            CpuQuota::Percent(p) => assert!((p - 50.0).abs() < 0.01),
            _ => panic!(),
        }
    }

    #[test]
    fn unit_file_parse() {
        let text = "[Service]\nCPUWeight=500\nCPUQuota=50%\nMemoryMax=1G\nMemoryHigh=512M\nTasksMax=100\nIOWeight=200\n\n[Unit]\nAfter=foo\n";
        let rc = parse_resource_control(text);
        assert_eq!(rc.cpu_weight, Some(500));
        assert_eq!(rc.cpu_quota, Some(CpuQuota::Percent(50.0)));
        assert_eq!(rc.memory_max, Some(ByteLimit::Bytes(1 << 30)));
        assert_eq!(rc.memory_high, Some(ByteLimit::Bytes(512 << 20)));
        assert_eq!(rc.tasks_max, Some(ByteLimit::Bytes(100)));
        assert_eq!(rc.io_weight, Some(200));
    }

    #[test]
    fn slice_section_parse() {
        let text = "[Slice]\nMemoryMax=2G\nCPUWeight=100\n";
        let rc = parse_resource_control(text);
        assert_eq!(rc.memory_max, Some(ByteLimit::Bytes(2 << 30)));
        assert_eq!(rc.cpu_weight, Some(100));
    }

    #[test]
    fn live_show() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        match unit_resource_props("user.slice") {
            Ok(p) => {
                eprintln!(
                    "user.slice: MemoryMax={:?} CPUWeight={:?} TasksMax={:?}",
                    p.get("MemoryMax"),
                    p.get("CPUWeight"),
                    p.get("TasksMax")
                );
            }
            Err(e) => eprintln!("show err: {e}"),
        }
        if let Ok(Some(cg)) = unit_cgroup("user.slice") {
            eprintln!("cgroup: {}", cg.display());
            let c = cgroup_controls(&cg);
            eprintln!(
                "cpu.weight={:?} memory.max={:?} pids.max={:?} io.weight={:?}",
                c.cpu_weight, c.memory_max, c.pids_max, c.io_weight
            );
        }
    }
}
