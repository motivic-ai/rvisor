//! `/proc/<pid>/maps` and `/proc/<pid>/fd` scanning and UVM managed-memory guard.

use std::fs;
use std::path::Path;

use super::EXPECTED_PLAIN_UVM_MAP_BYTES;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum UvmCheck {
    Allowed { mappings: usize, total_bytes: u64 },
    Rejected { mappings: usize, total_bytes: u64 },
    Malformed,
}

fn maps_pathname(line: &str) -> Option<(&str, &str)> {
    let mut rest = line.trim_start();
    let mut first = "";
    for i in 0..5 {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        if i == 0 {
            first = &rest[..end];
        }
        rest = rest[end..].trim_start();
    }
    Some((first, rest.trim_end()))
}

fn is_uvm_path(path: &str) -> bool {
    path == "/dev/nvidia-uvm" || path.starts_with("/dev/nvidia-uvm ")
}

pub fn check_uvm_maps(maps_text: &str) -> UvmCheck {
    let (mut mappings, mut total_bytes) = (0usize, 0u64);
    for raw in maps_text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Some((addr, path)) = maps_pathname(line) else {
            if line.contains("/dev/nvidia-uvm") && !line.contains("/dev/nvidia-uvm-tools") {
                return UvmCheck::Malformed;
            }
            continue;
        };
        if !is_uvm_path(path) {
            continue;
        }
        let Some((start_s, end_s)) = addr.split_once('-') else {
            return UvmCheck::Malformed;
        };
        let (Ok(start), Ok(end)) = (
            u64::from_str_radix(start_s, 16),
            u64::from_str_radix(end_s, 16),
        ) else {
            return UvmCheck::Malformed;
        };
        if end <= start {
            return UvmCheck::Malformed;
        }
        let Some(next_total) = total_bytes.checked_add(end - start) else {
            return UvmCheck::Malformed;
        };
        mappings += 1;
        total_bytes = next_total;
    }

    if mappings == 0 || (mappings == 1 && total_bytes == EXPECTED_PLAIN_UVM_MAP_BYTES) {
        UvmCheck::Allowed {
            mappings,
            total_bytes,
        }
    } else {
        UvmCheck::Rejected {
            mappings,
            total_bytes,
        }
    }
}

pub fn is_nvidia_device_path(path: &str) -> bool {
    let clean = path.strip_suffix(" (deleted)").unwrap_or(path);
    matches!(
        clean,
        "/dev/nvidiactl" | "/dev/nvidia-uvm" | "/dev/nvidia-uvm-tools"
    ) || clean.starts_with("/dev/nvidia-caps/")
        || clean
            .strip_prefix("/dev/nvidia")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn maps_mentions_cuda_lib(maps_text: &str) -> bool {
    maps_text.lines().any(|line| {
        maps_pathname(line)
            .and_then(|(_, path)| {
                Path::new(path.strip_suffix(" (deleted)").unwrap_or(path))
                    .file_name()
                    .and_then(|n| n.to_str())
            })
            .is_some_and(|n| n.starts_with("libcuda.so") || n.starts_with("libnvidia-ml.so"))
    })
}

pub fn discover_nvidia_pids(
    proc_root: &Path,
    self_pid: i32,
    include_libcuda_maps: bool,
) -> Vec<i32> {
    let Ok(entries) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        if pid <= 0 || pid == self_pid {
            continue;
        }
        let pid_dir = entry.path();
        let has_fd = fs::read_dir(pid_dir.join("fd")).is_ok_and(|fds| {
            fds.flatten().any(|fd| {
                fs::read_link(fd.path())
                    .ok()
                    .and_then(|t| t.to_str().map(is_nvidia_device_path))
                    .unwrap_or(false)
            })
        });
        let matched = has_fd
            || (include_libcuda_maps
                && fs::read_to_string(pid_dir.join("maps"))
                    .is_ok_and(|m| maps_mentions_cuda_lib(&m)));
        if matched {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}
