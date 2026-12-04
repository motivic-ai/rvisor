use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::catalog::{Category, Preset, Tier};
use crate::json::{self, JsonValue};

use super::platform::{
    RunnerKind, WardenMode, check_rvisor_platform_prereqs, resolve_rvisor_platform,
};

/// Discovered test binary plus optional catalog metadata loaded from `manifest.json`.
#[derive(Clone, Debug)]
pub struct DiscoveredBinary {
    pub name: String,
    pub path: PathBuf,
    pub tier: Option<Tier>,
    pub categories: Vec<Category>,
}

/// Discover executable test binaries under `bins_dir`, enriching with
/// tier/category metadata from `manifest.json` if present.
pub fn discover_binaries(
    bins_dir: &Path,
    tier_filter: Option<Tier>,
    preset_filter: Option<Preset>,
    cat_filter: Option<Category>,
    name_filter: Option<&str>,
) -> Result<Vec<DiscoveredBinary>, String> {
    let meta_map = load_manifest_metadata(&bins_dir.join("manifest.json"));
    let entries = fs::read_dir(bins_dir)
        .map_err(|e| format!("failed to read bins dir {}: {e}", bins_dir.display()))?;

    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') || name.ends_with(".json") || name.ends_with(".md") {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }

        let (tier, categories) = meta_map.get(name).cloned().unwrap_or((None, Vec::new()));

        if let Some(want_tier) = tier_filter
            && tier != Some(want_tier)
        {
            continue;
        }
        if let Some(want_preset) = preset_filter
            && !want_preset.matches_binary(name)
        {
            continue;
        }
        if let Some(want_cat) = cat_filter
            && !categories.contains(&want_cat)
        {
            continue;
        }
        if let Some(sub) = name_filter
            && !name.contains(sub)
        {
            continue;
        }

        found.push(DiscoveredBinary {
            name: name.to_string(),
            path,
            tier,
            categories,
        });
    }

    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

fn load_manifest_metadata(manifest_path: &Path) -> BTreeMap<String, (Option<Tier>, Vec<Category>)> {
    let mut map = BTreeMap::new();
    let Ok(text) = fs::read_to_string(manifest_path) else {
        return map;
    };
    let Ok(root) = json::parse(&text) else {
        return map;
    };
    let Some(targets) = root.get("targets").and_then(JsonValue::as_array) else {
        return map;
    };
    for item in targets {
        let Some(name) = item.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        let tier = item
            .get("tier")
            .and_then(JsonValue::as_str)
            .and_then(|s| Tier::parse(s).ok());
        let cats = item
            .get("categories")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .filter_map(|s| Category::parse(s).ok())
                    .collect()
            })
            .unwrap_or_default();
        map.insert(name.to_string(), (tier, cats));
    }
    map
}

/// Query `runsc --version` and return the first non-empty line, if available.
pub fn detect_runsc_version(runsc_bin: &Path) -> Option<String> {
    detect_binary_version(runsc_bin)
}

pub(super) fn detect_binary_version(bin: &Path) -> Option<String> {
    let output = Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(ToOwned::to_owned);
    first.or_else(|| {
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(ToOwned::to_owned)
    })
}

/// Validate that the selected runner backend is available before launching tests.
pub fn validate_runner(runner: &RunnerKind) -> Result<(), String> {
    match runner {
        RunnerKind::Native => Ok(()),
        RunnerKind::Rvisor {
            warden_bin,
            platform,
            mode,
            busybox,
        } => {
            let resolved = resolve_rvisor_platform(platform.as_deref())?;
            if !warden_bin.is_file() {
                return Err(format!(
                    "rvisor runner: warden binary not found at {}",
                    warden_bin.display()
                ));
            }
            if *mode == WardenMode::Direct && !busybox.as_deref().is_some_and(Path::is_file) {
                return Err(format!(
                    "rvisor runner: no static busybox for the guest's /bin at {} (run `cargo xtask fixtures` or pass `--busybox <path>`)",
                    busybox
                        .as_deref()
                        .map_or("<none>".into(), |p| p.display().to_string())
                ));
            }
            check_rvisor_platform_prereqs(resolved)?;
            Ok(())
        }
        RunnerKind::Runsc { runsc_bin, .. } => {
            let status = Command::new(runsc_bin)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            match status {
                Ok(s) if s.success() => Ok(()),
                Ok(s) => Err(format!(
                    "runsc runner: `{}` --version exited with {s}",
                    runsc_bin.display()
                )),
                Err(e) => Err(format!(
                    "runsc runner: `{}` is not installed or not executable: {e}",
                    runsc_bin.display()
                )),
            }
        }
    }
}
