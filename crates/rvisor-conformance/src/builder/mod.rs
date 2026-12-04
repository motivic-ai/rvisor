#![forbid(unsafe_code)]

//! Reproducible fully-static C++ builder for gVisor Linux syscall tests.
//!
//! Builds pinned `abseil-cpp` and `googletest` statically into a local cache
//! directory (`target/conformance-cache/<arch>`) via CMake + Ninja, compiles
//! gVisor's `//test/util` support library and local `cc_library` targets once,
//! then compiles and links selected `test/syscalls/linux/*_test` targets (and
//! their helper workloads) in parallel with `-static`.
//!
//! Every produced binary is verified with [`crate::elf::verify_static_elf`] to
//! ensure it has zero `PT_INTERP` and zero `PT_DYNAMIC` headers.

mod compile;
mod deps;
#[cfg(test)]
mod tests;
mod toolchain;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::build_parser::{CcBinaryTarget, LinuxSyscallBuild};
use crate::catalog::{Catalog, Category, Preset, Tier};
use crate::elf::Arch;
use crate::json::JsonValue;

pub use self::deps::{ABSL_VERSION, GTEST_VERSION};

use self::compile::{
    build_gvisor_test_util, build_local_libraries, build_single_binary,
    install_script_and_rseq_helpers,
};
use self::deps::{
    collect_absl_libs, ensure_static_deps, find_install_dirs, find_static_lib, write_shims,
};
use self::toolchain::Toolchain;

/// Configuration for [`build_suite`].
#[derive(Clone, Debug)]
pub struct BuildConfig {
    pub gvisor_dir: PathBuf,
    pub out_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub arch: Arch,
    pub filter: Option<String>,
    pub tier: Option<Tier>,
    pub preset: Option<Preset>,
    pub category: Option<Category>,
    pub jobs: usize,
    pub force: bool,
    pub rebuild_deps: bool,
    pub cxx: Option<String>,
    pub absl_src: Option<PathBuf>,
    pub gtest_src: Option<PathBuf>,
}

/// Outcome of building a single binary target.
#[derive(Clone, Debug)]
pub struct TargetBuildOutcome {
    pub name: String,
    pub is_helper: bool,
    pub tier: Option<Tier>,
    pub categories: Vec<Category>,
    pub status: BuildStatus,
    pub duration_ms: u64,
    pub binary_size_bytes: Option<u64>,
    pub verified_static: bool,
    pub error: Option<String>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BuildStatus {
    Built,
    Cached,
    SkippedUnsupportedArch,
    Failed,
}

impl BuildStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Built => "built",
            Self::Cached => "cached",
            Self::SkippedUnsupportedArch => "skipped_arch",
            Self::Failed => "failed",
        }
    }
}

/// Summary report returned by [`build_suite`].
#[derive(Clone, Debug)]
pub struct BuildReport {
    pub arch: Arch,
    pub compiler: String,
    pub out_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub deps_elapsed_ms: u64,
    pub util_elapsed_ms: u64,
    pub libs_elapsed_ms: u64,
    pub targets_elapsed_ms: u64,
    pub total_elapsed_ms: u64,
    pub outcomes: Vec<TargetBuildOutcome>,
}

impl BuildReport {
    pub fn test_outcomes(&self) -> impl Iterator<Item = &TargetBuildOutcome> {
        self.outcomes.iter().filter(|o| !o.is_helper)
    }

    pub fn count_tests(&self, status: BuildStatus) -> usize {
        self.test_outcomes().filter(|o| o.status == status).count()
    }

    pub fn static_verified_count(&self) -> usize {
        self.test_outcomes().filter(|o| o.verified_static).count()
    }

    pub fn to_json(&self) -> JsonValue {
        let mut root = BTreeMap::new();
        root.insert("arch".into(), JsonValue::Str(self.arch.as_str().into()));
        root.insert("compiler".into(), JsonValue::Str(self.compiler.clone()));
        root.insert(
            "out_dir".into(),
            JsonValue::Str(self.out_dir.display().to_string()),
        );
        root.insert(
            "deps_elapsed_ms".into(),
            JsonValue::Int(self.deps_elapsed_ms as i64),
        );
        root.insert(
            "util_elapsed_ms".into(),
            JsonValue::Int(self.util_elapsed_ms as i64),
        );
        root.insert(
            "libs_elapsed_ms".into(),
            JsonValue::Int(self.libs_elapsed_ms as i64),
        );
        root.insert(
            "targets_elapsed_ms".into(),
            JsonValue::Int(self.targets_elapsed_ms as i64),
        );
        root.insert(
            "total_elapsed_ms".into(),
            JsonValue::Int(self.total_elapsed_ms as i64),
        );
        let built = self.count_tests(BuildStatus::Built);
        let cached = self.count_tests(BuildStatus::Cached);
        let skipped = self.count_tests(BuildStatus::SkippedUnsupportedArch);
        let failed = self.count_tests(BuildStatus::Failed);
        root.insert("tests_built".into(), JsonValue::Int(built as i64));
        root.insert("tests_cached".into(), JsonValue::Int(cached as i64));
        root.insert("tests_skipped_arch".into(), JsonValue::Int(skipped as i64));
        root.insert("tests_failed".into(), JsonValue::Int(failed as i64));
        root.insert(
            "tests_static_verified".into(),
            JsonValue::Int(self.static_verified_count() as i64),
        );

        let items = self
            .outcomes
            .iter()
            .map(|o| {
                let mut m = BTreeMap::new();
                m.insert("name".into(), JsonValue::Str(o.name.clone()));
                m.insert("is_helper".into(), JsonValue::Bool(o.is_helper));
                if let Some(t) = o.tier {
                    m.insert("tier".into(), JsonValue::Str(t.as_str().into()));
                }
                m.insert(
                    "categories".into(),
                    JsonValue::Array(
                        o.categories
                            .iter()
                            .map(|c| JsonValue::Str(c.as_str().into()))
                            .collect(),
                    ),
                );
                m.insert("status".into(), JsonValue::Str(o.status.as_str().into()));
                m.insert("duration_ms".into(), JsonValue::Int(o.duration_ms as i64));
                if let Some(sz) = o.binary_size_bytes {
                    m.insert("binary_size_bytes".into(), JsonValue::Int(sz as i64));
                }
                m.insert("verified_static".into(), JsonValue::Bool(o.verified_static));
                if let Some(err) = &o.error {
                    m.insert("error".into(), JsonValue::Str(err.clone()));
                }
                JsonValue::Object(m)
            })
            .collect();
        root.insert("targets".into(), JsonValue::Array(items));
        JsonValue::Object(root)
    }
}

/// Build selected gVisor Linux syscall tests (and helper binaries) as fully
/// static ELF binaries.
pub fn build_suite(cfg: &BuildConfig) -> Result<BuildReport, String> {
    let total_start = Instant::now();
    let jobs = cfg.jobs.max(1);
    let tc = Toolchain::resolve(cfg.arch, cfg.cxx.as_deref())?;

    fs::create_dir_all(&cfg.out_dir)
        .map_err(|e| format!("failed to create {}: {e}", cfg.out_dir.display()))?;
    fs::create_dir_all(&cfg.cache_dir)
        .map_err(|e| format!("failed to create {}: {e}", cfg.cache_dir.display()))?;

    let build = LinuxSyscallBuild::load(&cfg.gvisor_dir, cfg.arch)?;
    let catalog = Catalog::from_build(
        &build,
        Some(&cfg.gvisor_dir.join("test/syscalls/linux")),
        cfg.arch,
    );

    // 1. Ensure static Abseil + GoogleTest dependencies in cache_dir.
    let deps_start = Instant::now();
    let install_dir = ensure_static_deps(cfg, &tc, jobs)?;
    let deps_elapsed_ms = deps_start.elapsed().as_millis() as u64;

    // 2. Write generated shims into cache_dir/shims.
    let shims_dir = write_shims(&cfg.cache_dir)?;

    // 3. Collect installed static libraries (gtest, gmock, absl).
    let (include_dir, lib_dirs) = find_install_dirs(&install_dir)?;
    let gtest_a = find_static_lib(&lib_dirs, "libgtest.a")?;
    let gmock_a = find_static_lib(&lib_dirs, "libgmock.a")?;
    let absl_libs = collect_absl_libs(&lib_dirs)?;

    // 4. Precompile gVisor //test/util objects into cache_dir/util-objs.
    let util_start = Instant::now();
    let util_objs = build_gvisor_test_util(
        &cfg.gvisor_dir,
        &cfg.cache_dir,
        &shims_dir,
        &include_dir,
        &tc,
        jobs,
        cfg.force,
    )?;
    let util_elapsed_ms = util_start.elapsed().as_millis() as u64;

    // 5. Select requested test targets from catalog.
    let selected_entries =
        catalog.filter_with_preset(cfg.tier, cfg.preset, cfg.category, cfg.filter.as_deref());
    let selected_map: BTreeMap<&str, (Tier, Vec<Category>)> = selected_entries
        .iter()
        .map(|e| (e.name.as_str(), (e.tier, e.categories.clone())))
        .collect();

    let selected_bins: Vec<&CcBinaryTarget> = build
        .binaries
        .iter()
        .filter(|b| selected_map.contains_key(b.name.as_str()))
        .collect();

    // Determine which local `:cc_library` targets are transitively needed.
    let mut needed_libs = std::collections::BTreeSet::new();
    for bin in &selected_bins {
        let (libs, _) = build.resolve_transitive_deps(&bin.deps);
        for lib in libs {
            needed_libs.insert(lib);
        }
    }

    // 6. Precompile needed local `test/syscalls/linux` cc_library objects in parallel.
    let libs_start = Instant::now();
    let local_lib_objs = build_local_libraries(
        &build,
        &needed_libs,
        &cfg.gvisor_dir,
        &cfg.cache_dir,
        &shims_dir,
        &include_dir,
        &tc,
        jobs,
        cfg.force,
    )?;
    let libs_elapsed_ms = libs_start.elapsed().as_millis() as u64;

    // 7. Build helper binaries (`exec_*`, `sigaltstack_check`, `priority_execve`, `exit_script`, `rseq`).
    let targets_start = Instant::now();
    let helpers_dir = cfg.out_dir.join("helpers");
    fs::create_dir_all(&helpers_dir)
        .map_err(|e| format!("failed to create {}: {e}", helpers_dir.display()))?;

    let helper_bins: Vec<&CcBinaryTarget> = build
        .binaries
        .iter()
        .filter(|b| !b.name.ends_with("_test"))
        .collect();

    let mut outcomes = Vec::new();
    for h in &helper_bins {
        let res = build_single_binary(
            h,
            true,
            None,
            Vec::new(),
            &build,
            &local_lib_objs,
            &util_objs,
            &gtest_a,
            &gmock_a,
            &absl_libs,
            &cfg.gvisor_dir,
            &cfg.cache_dir,
            &shims_dir,
            &include_dir,
            &helpers_dir,
            cfg.arch,
            &tc,
            cfg.force,
        );
        outcomes.push(res);
    }
    install_script_and_rseq_helpers(&cfg.gvisor_dir, &helpers_dir, cfg.arch, &tc, cfg.force);

    // 8. Build all selected test binaries in parallel!
    let next_idx = AtomicUsize::new(0);
    let results_mutex: Mutex<Vec<TargetBuildOutcome>> = Mutex::new(Vec::new());
    let total_selected = selected_bins.len();
    let done_counter = AtomicUsize::new(0);

    thread::scope(|scope| {
        let worker_count = jobs.min(total_selected.max(1));
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= total_selected {
                        break;
                    }
                    let bin = selected_bins[i];
                    let (tier, cats) = selected_map
                        .get(bin.name.as_str())
                        .cloned()
                        .unwrap_or((Tier::SingleThread, Vec::new()));

                    let outcome = if bin.srcs.is_empty() {
                        TargetBuildOutcome {
                            name: bin.name.clone(),
                            is_helper: false,
                            tier: Some(tier),
                            categories: cats,
                            status: BuildStatus::SkippedUnsupportedArch,
                            duration_ms: 0,
                            binary_size_bytes: None,
                            verified_static: false,
                            error: Some(format!(
                                "no source files for arch {} (select_arch excludes it)",
                                cfg.arch
                            )),
                        }
                    } else {
                        build_single_binary(
                            bin,
                            false,
                            Some(tier),
                            cats,
                            &build,
                            &local_lib_objs,
                            &util_objs,
                            &gtest_a,
                            &gmock_a,
                            &absl_libs,
                            &cfg.gvisor_dir,
                            &cfg.cache_dir,
                            &shims_dir,
                            &include_dir,
                            &cfg.out_dir,
                            cfg.arch,
                            &tc,
                            cfg.force,
                        )
                    };

                    let finished = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    if finished.is_multiple_of(25)
                        || finished == total_selected
                        || outcome.status == BuildStatus::Failed
                    {
                        eprintln!(
                            "[build {finished}/{total_selected}] {} -> {} ({} ms)",
                            outcome.name,
                            outcome.status.as_str(),
                            outcome.duration_ms
                        );
                    }
                    results_mutex.lock().unwrap().push(outcome);
                }
            });
        }
    });

    let mut test_outcomes = results_mutex.into_inner().unwrap();
    test_outcomes.sort_by(|a, b| a.name.cmp(&b.name));
    outcomes.extend(test_outcomes);

    let targets_elapsed_ms = targets_start.elapsed().as_millis() as u64;
    let total_elapsed_ms = total_start.elapsed().as_millis() as u64;

    let report = BuildReport {
        arch: cfg.arch,
        compiler: tc.cxx.clone(),
        out_dir: cfg.out_dir.clone(),
        cache_dir: cfg.cache_dir.clone(),
        deps_elapsed_ms,
        util_elapsed_ms,
        libs_elapsed_ms,
        targets_elapsed_ms,
        total_elapsed_ms,
        outcomes,
    };

    // Persist build manifest alongside binaries atomically, preserving existing
    // metadata entries when building a filtered subset.
    let manifest_path = cfg.out_dir.join("manifest.json");
    write_manifest_atomic(
        &manifest_path,
        &report,
        cfg.filter.is_some()
            || cfg.tier.is_some()
            || cfg.preset.is_some()
            || cfg.category.is_some(),
    )?;

    Ok(report)
}

pub(super) fn write_manifest_atomic(
    manifest_path: &Path,
    report: &BuildReport,
    merge_existing: bool,
) -> Result<(), String> {
    let mut final_json = report.to_json();
    if merge_existing
        && let Ok(existing_text) = fs::read_to_string(manifest_path)
        && let Ok(existing_val) = crate::json::parse(&existing_text)
        && let Some(existing_targets) = existing_val.get("targets").and_then(JsonValue::as_array)
        && let JsonValue::Object(ref mut obj) = final_json
        && let Some(JsonValue::Array(new_targets)) = obj.get("targets").cloned()
    {
        let mut by_name: BTreeMap<String, JsonValue> = BTreeMap::new();
        for item in existing_targets {
            if let Some(name) = item.get("name").and_then(JsonValue::as_str) {
                by_name.insert(name.to_string(), item.clone());
            }
        }
        for item in new_targets {
            if let Some(name) = item.get("name").and_then(JsonValue::as_str) {
                by_name.insert(name.to_string(), item);
            }
        }
        obj.insert(
            "targets".into(),
            JsonValue::Array(by_name.into_values().collect()),
        );
    }

    let tmp_path =
        manifest_path.with_file_name(format!(".manifest.json.tmp.{}", std::process::id()));
    fs::write(&tmp_path, final_json.to_json_pretty())
        .map_err(|e| format!("write temp manifest {}: {e}", tmp_path.display()))?;
    if let Err(e) = fs::rename(&tmp_path, manifest_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("rename manifest {}: {e}", manifest_path.display()));
    }
    Ok(())
}

/// Format a human-readable duration string from milliseconds.
pub fn format_duration_ms(ms: u64) -> String {
    let d = Duration::from_millis(ms);
    if ms >= 1000 {
        format!("{:.2}s", d.as_secs_f64())
    } else {
        format!("{ms}ms")
    }
}
