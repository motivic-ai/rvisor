use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::elf::Arch;

pub(super) struct Toolchain {
    pub(super) cxx: String,
    pub(super) cc: String,
    pub(super) ar: String,
    is_clang: bool,
}

impl Toolchain {
    pub(super) fn resolve(arch: Arch, override_cxx: Option<&str>) -> Result<Self, String> {
        let host = Arch::host().unwrap_or(Arch::X86_64);
        let cxx = if let Some(c) = override_cxx {
            c.to_string()
        } else if arch == host {
            find_first_tool(&["g++", "clang++"])
                .ok_or_else(|| "no C++ compiler found (need `g++` or `clang++`)".to_string())?
        } else {
            match arch {
                Arch::Aarch64 => find_first_tool(&[
                    "aarch64-linux-gnu-g++",
                    "aarch64-linux-musl-g++",
                ])
                .ok_or_else(|| {
                    "cross-compiling for aarch64 requires `aarch64-linux-gnu-g++` or `aarch64-linux-musl-g++` (or pass `--cxx`)"
                        .to_string()
                })?,
                Arch::X86_64 => find_first_tool(&[
                    "x86_64-linux-gnu-g++",
                    "x86_64-linux-musl-g++",
                ])
                .ok_or_else(|| {
                    "cross-compiling for x86_64 requires `x86_64-linux-gnu-g++` or `x86_64-linux-musl-g++` (or pass `--cxx`)"
                        .to_string()
                })?,
            }
        };

        let cc = if cxx.ends_with("g++") {
            format!("{}gcc", &cxx[..cxx.len() - 3])
        } else if cxx.ends_with("clang++") {
            format!("{}clang", &cxx[..cxx.len() - 7])
        } else {
            "gcc".to_string()
        };

        let ar = if let Some(prefix) = cxx.strip_suffix("g++") {
            if !prefix.is_empty() && tool_exists(&format!("{prefix}ar")) {
                format!("{prefix}ar")
            } else {
                "ar".to_string()
            }
        } else {
            "ar".to_string()
        };

        let ver_out = Command::new(&cxx)
            .arg("--version")
            .output()
            .map_err(|e| format!("failed to run `{cxx} --version`: {e}"))?;
        if !ver_out.status.success() {
            return Err(format!("`{cxx} --version` failed"));
        }
        let ver_str = String::from_utf8_lossy(&ver_out.stdout);
        let is_clang = ver_str.to_ascii_lowercase().contains("clang");

        Ok(Self {
            cxx,
            cc,
            ar,
            is_clang,
        })
    }

    pub(super) fn base_cxxflags(&self) -> Vec<String> {
        let mut flags = vec![
            "-std=c++17".into(),
            "-O2".into(),
            "-U_FORTIFY_SOURCE".into(),
            "-D_FORTIFY_SOURCE=0".into(),
            "-pthread".into(),
            "-D__linux__".into(),
            "-Wno-sign-compare".into(),
            "-Wno-unused-result".into(),
            "-Wno-unknown-pragmas".into(),
            "-Wno-deprecated-declarations".into(),
        ];
        if !self.is_clang {
            flags.push("-Wno-maybe-uninitialized".into());
            flags.push("-Wno-stringop-overflow".into());
            flags.push("-Wno-format-truncation".into());
            flags.push("-Wno-restrict".into());
        }
        flags
    }

    pub(super) fn filter_copt(&self, copt: &str) -> bool {
        self.is_clang || copt != "-Wno-unknown-warning-option"
    }
}

pub(super) fn any_newer(inputs: &[PathBuf], output: &Path) -> bool {
    let Ok(out_meta) = fs::metadata(output) else {
        return true;
    };
    let Ok(out_mtime) = out_meta.modified() else {
        return true;
    };
    for inp in inputs {
        if let Ok(m) = fs::metadata(inp)
            && let Ok(t) = m.modified()
            && t > out_mtime
        {
            return true;
        }
    }
    false
}

pub(super) fn tool_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn find_first_tool(candidates: &[&str]) -> Option<String> {
    candidates
        .iter()
        .find(|&&c| tool_exists(c))
        .map(|&s| s.to_string())
}

pub(super) fn tail_output(stdout: &[u8], stderr: &[u8], max_bytes: usize) -> String {
    let mut combined = String::new();
    if !stderr.is_empty() {
        combined.push_str(&String::from_utf8_lossy(stderr));
    }
    if !stdout.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(stdout));
    }
    if combined.len() <= max_bytes {
        combined
    } else {
        let start = combined.ceil_char_boundary(combined.len() - max_bytes);
        format!("... (truncated)\n{}", &combined[start..])
    }
}
