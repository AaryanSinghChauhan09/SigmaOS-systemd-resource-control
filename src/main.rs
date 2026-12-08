#![forbid(unsafe_code)]
//! SigmaOS-systemd-resource-control — resource control CLI.
//!
//! Commands:
//!   parse <file>          parse resource-control directives from unit file
//!   show <unit>           systemctl show resource props for a unit
//!   cgroup <unit|path>    live cgroup v2 control files
//!   values                test value parsers (infinity/512M/50%/1s)

use std::path::Path;
use std::process::ExitCode;

use systemd_resource_control::{
    cgroup_controls, parse_byte_limit, parse_cpu_quota, parse_resource_control, unit_cgroup,
    unit_resource_props,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-systemd-resource-control: {msg}");
    ExitCode::from(1)
}

fn usage() -> ExitCode {
    eprintln!("usage: sigmaos-systemd-resource-control <parse|show|cgroup|values> ...");
    ExitCode::from(2)
}

fn fmt_bytes(b: Option<u64>) -> String {
    match b {
        None => "(unset)".into(),
        Some(u64::MAX) => "infinity".into(),
        Some(n) => {
            const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
            let mut v = n as f64;
            let mut i = 0;
            while v >= 1024.0 && i < 4 {
                v /= 1024.0;
                i += 1;
            }
            format!("{v:.1}{}", U[i])
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return usage();
    };
    match cmd.as_str() {
        "parse" => {
            let Some(f) = args.get(1) else { return usage() };
            match std::fs::read_to_string(f) {
                Ok(text) => {
                    let rc = parse_resource_control(&text);
                    println!("CPUWeight:           {:?}", rc.cpu_weight);
                    println!("CPUQuota:            {:?}", rc.cpu_quota);
                    println!("CPUQuotaPeriodSec:   {:?}", rc.cpu_quota_period_us);
                    println!(
                        "MemoryMin:           {:?}",
                        rc.memory_min.map(|b| format!("{b:?}"))
                    );
                    println!(
                        "MemoryLow:           {:?}",
                        rc.memory_low.map(|b| format!("{b:?}"))
                    );
                    println!(
                        "MemoryHigh:          {:?}",
                        rc.memory_high.map(|b| format!("{b:?}"))
                    );
                    println!(
                        "MemoryMax:           {:?}",
                        rc.memory_max.map(|b| format!("{b:?}"))
                    );
                    println!(
                        "MemorySwapMax:       {:?}",
                        rc.memory_swap_max.map(|b| format!("{b:?}"))
                    );
                    println!(
                        "TasksMax:            {:?}",
                        rc.tasks_max.map(|b| format!("{b:?}"))
                    );
                    println!("IOWeight:            {:?}", rc.io_weight);
                    println!("IOReadBandwidthMax:  {:?}", rc.io_read_bw_max);
                    println!("IOWriteBandwidthMax: {:?}", rc.io_write_bw_max);
                    println!("DeviceAllow:         {:?}", rc.device_allow);
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "show" => {
            let Some(u) = args.get(1) else { return usage() };
            match unit_resource_props(u) {
                Ok(p) => {
                    for k in [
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
                    ] {
                        println!("{k}={}", p.get(k).map(String::as_str).unwrap_or(""));
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "cgroup" => {
            let Some(target) = args.get(1) else {
                return usage();
            };
            // Accept unit name or cgroup path.
            let path = if target.contains('/') || target.starts_with(".") {
                Path::new(target).to_path_buf()
            } else {
                match unit_cgroup(target) {
                    Ok(Some(p)) => p,
                    Ok(None) => return fail(format!("{target} has no cgroup")),
                    Err(e) => return fail(e),
                }
            };
            let c = cgroup_controls(&path);
            println!("cgroup: {}", path.display());
            println!("cpu.weight:    {:?}", c.cpu_weight);
            println!("cpu.max:       {:?}", c.cpu_max);
            println!("memory.min:    {}", fmt_bytes(c.memory_min));
            println!("memory.low:    {}", fmt_bytes(c.memory_low));
            println!("memory.high:   {}", fmt_bytes(c.memory_high));
            println!("memory.max:    {}", fmt_bytes(c.memory_max));
            println!("pids.max:      {}", fmt_bytes(c.pids_max));
            println!("io.weight:     {:?}", c.io_weight);
            ExitCode::SUCCESS
        }
        "values" => {
            for v in ["infinity", "max", "512M", "1G", "1024", "100"] {
                println!("byte {v:10} -> {:?}", parse_byte_limit(v));
            }
            for v in ["infinity", "50%", "200%", "100ms/200ms", "1s"] {
                println!("quota {v:12} -> {:?}", parse_cpu_quota(v));
            }
            ExitCode::SUCCESS
        }
        _ => usage(),
    }
}
