use std::collections::BTreeMap;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::json::JsonValue;

/// Host environment metadata captured alongside a conformance pass matrix.
///
/// Intentionally omits any hostname to preserve public-repository hygiene.
#[derive(Clone, Debug)]
pub struct HostMetadata {
    pub os: String,
    pub arch: String,
    pub kernel: String,
    pub cpu_threads: usize,
    pub runner: String,
    pub runner_version: Option<String>,
    pub runner_platform: Option<String>,
    pub unix_timestamp_secs: u64,
}

impl HostMetadata {
    pub fn detect(runner: &str) -> Self {
        Self::detect_with_details(runner, None, None)
    }

    pub fn detect_with_details(
        runner: &str,
        runner_version: Option<String>,
        runner_platform: Option<String>,
    ) -> Self {
        let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let cpu_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let unix_timestamp_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            kernel,
            cpu_threads,
            runner: runner.to_string(),
            runner_version,
            runner_platform,
            unix_timestamp_secs,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("os".into(), JsonValue::Str(self.os.clone()));
        m.insert("arch".into(), JsonValue::Str(self.arch.clone()));
        m.insert("kernel".into(), JsonValue::Str(self.kernel.clone()));
        m.insert(
            "cpu_threads".into(),
            JsonValue::Int(self.cpu_threads as i64),
        );
        m.insert("runner".into(), JsonValue::Str(self.runner.clone()));
        if let Some(ver) = &self.runner_version {
            m.insert("runner_version".into(), JsonValue::Str(ver.clone()));
        }
        if let Some(plat) = &self.runner_platform {
            m.insert("runner_platform".into(), JsonValue::Str(plat.clone()));
        }
        m.insert(
            "unix_timestamp_secs".into(),
            JsonValue::Int(self.unix_timestamp_secs as i64),
        );
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Self {
        Self {
            os: v
                .get("os")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            arch: v
                .get("arch")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            kernel: v
                .get("kernel")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            cpu_threads: v
                .get("cpu_threads")
                .and_then(JsonValue::as_u64)
                .unwrap_or(1) as usize,
            runner: v
                .get("runner")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            runner_version: v
                .get("runner_version")
                .and_then(JsonValue::as_str)
                .map(ToOwned::to_owned),
            runner_platform: v
                .get("runner_platform")
                .and_then(JsonValue::as_str)
                .map(ToOwned::to_owned),
            unix_timestamp_secs: v
                .get("unix_timestamp_secs")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
        }
    }
}
