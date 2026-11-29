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

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::build_parser::{CcBinaryTarget, LinuxSyscallBuild};
use crate::catalog::{Catalog, Category, Preset, Tier};
use crate::elf::{Arch, verify_static_elf};
use crate::json::JsonValue;

/// Pinned Abseil version matching gVisor's `MODULE.bazel`.
pub const ABSL_VERSION: &str = "20260817.0";
/// Pinned GoogleTest version matching gVisor's `MODULE.bazel`.
pub const GTEST_VERSION: &str = "1.18.0";

const ABSL_URL: &str = "https://github.com/abseil/abseil-cpp/archive/refs/tags/20260817.0.tar.gz";
const GTEST_URL: &str = "https://github.com/google/googletest/archive/refs/tags/v1.18.0.tar.gz";

const BENCHMARK_SHIM_H: &str = r#"#ifndef RVISOR_CONFORMANCE_BENCHMARK_SHIM_H_
#define RVISOR_CONFORMANCE_BENCHMARK_SHIM_H_

namespace benchmark {

extern bool FLAGS_benchmark_list_tests;

inline void Initialize(int* /*argc*/, char** /*argv*/) {}
inline void RunSpecifiedBenchmarks() {}

template <class Tp>
inline void DoNotOptimize(Tp const& value) {
  asm volatile("" : : "m"(value) : "memory");
}

template <class Tp>
inline void DoNotOptimize(Tp& value) {
  asm volatile("" : "+m"(value) : : "memory");
}

}  // namespace benchmark

#endif  // RVISOR_CONFORMANCE_BENCHMARK_SHIM_H_
"#;

const RUNFILES_SHIM_CC: &str = r#"#include <limits.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

#include <string>
#include <vector>

#include "test/util/fs_util.h"
#include "test/util/test_util.h"

namespace benchmark {
bool FLAGS_benchmark_list_tests = false;
}  // namespace benchmark

namespace gvisor {
namespace testing {

namespace {

bool PathExists(const std::string& p) {
  struct stat st = {};
  return !p.empty() && stat(p.c_str(), &st) == 0;
}

std::string SelfDir() {
  char buf[PATH_MAX];
  ssize_t n = readlink("/proc/self/exe", buf, sizeof(buf) - 1);
  if (n <= 0) {
    return "";
  }
  buf[n] = '\0';
  std::string exe(buf);
  size_t slash = exe.rfind('/');
  if (slash == std::string::npos) {
    return "";
  }
  return exe.substr(0, slash);
}

}  // namespace

std::string RunfilePath(std::string path) {
  std::string base(Basename(path));
  std::vector<std::string> candidates;

  if (const char* env = getenv("RVISOR_RUNFILES_DIR"); env != nullptr && env[0] != '\0') {
    std::string root(env);
    candidates.push_back(JoinPath(root, path));
    candidates.push_back(JoinPath(root, "helpers", base));
    candidates.push_back(JoinPath(root, base));
  }
  if (const char* env = getenv("TEST_SRCDIR"); env != nullptr && env[0] != '\0') {
    std::string root(env);
    candidates.push_back(JoinPath(root, "_main", path));
    candidates.push_back(JoinPath(root, path));
    candidates.push_back(JoinPath(root, "helpers", base));
    candidates.push_back(JoinPath(root, base));
  }

  std::string self_dir = SelfDir();
  if (!self_dir.empty()) {
    candidates.push_back(JoinPath(self_dir, "helpers", base));
    candidates.push_back(JoinPath(self_dir, base));
    candidates.push_back(JoinPath(self_dir, path));
  }

  candidates.push_back(path);

  for (const std::string& cand : candidates) {
    if (PathExists(cand)) {
      return cand;
    }
  }
  if (!self_dir.empty()) {
    return JoinPath(self_dir, "helpers", base);
  }
  return path;
}

}  // namespace testing
}  // namespace gvisor
"#;

/// Prints one line per case start and end with the pid that ran it, so the runner can
/// tell the top-level test process from a forked child that ran on into the
/// GoogleTest loop (`gtest::CASE_MARKER`).
const CASE_LISTENER_SHIM_CC: &str = r#"#include <stdio.h>
#include <unistd.h>

#include "gtest/gtest.h"

namespace {

class CaseListener : public ::testing::EmptyTestEventListener {
  void OnTestStart(const ::testing::TestInfo& info) override {
    Emit("run", info);
  }

  void OnTestEnd(const ::testing::TestInfo& info) override {
    const ::testing::TestResult& r = *info.result();
    Emit(r.Skipped() ? "skipped" : r.Failed() ? "failed" : "ok", info);
  }

  static void Emit(const char* verb, const ::testing::TestInfo& info) {
    char buf[1024];
    int n = snprintf(buf, sizeof(buf), "[rvisor-case] %d %s %s.%s %lld\n",
                     static_cast<int>(getpid()), verb, info.test_suite_name(),
                     info.name(),
                     static_cast<long long>(info.result()->elapsed_time()));
    if (n > 0 && static_cast<size_t>(n) < sizeof(buf)) {
      (void)!write(STDOUT_FILENO, buf, n);
    }
  }
};

const bool kRegistered =
    (::testing::UnitTest::GetInstance()->listeners().Append(new CaseListener),
     true);

}  // namespace
"#;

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

struct Toolchain {
    cxx: String,
    cc: String,
    ar: String,
    is_clang: bool,
}

impl Toolchain {
    fn resolve(arch: Arch, override_cxx: Option<&str>) -> Result<Self, String> {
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

    fn base_cxxflags(&self) -> Vec<String> {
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

    fn filter_copt(&self, copt: &str) -> bool {
        self.is_clang || copt != "-Wno-unknown-warning-option"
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

fn write_manifest_atomic(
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

fn ensure_static_deps(cfg: &BuildConfig, tc: &Toolchain, jobs: usize) -> Result<PathBuf, String> {
    let install_dir = cfg.cache_dir.join("install");
    let stamp_path = install_dir.join(".rvisor-deps-stamp");
    let expected_stamp = format!(
        "absl={ABSL_VERSION}\ngtest={GTEST_VERSION}\narch={}\ncxx={}\n",
        cfg.arch, tc.cxx
    );

    if !cfg.rebuild_deps
        && let Ok(existing) = fs::read_to_string(&stamp_path)
        && existing == expected_stamp
        && install_dir.join("include/gtest/gtest.h").is_file()
    {
        return Ok(install_dir);
    }

    if !tool_exists("cmake") {
        return Err(
            "`cmake` is required to build static Abseil and GoogleTest dependencies".into(),
        );
    }

    let src_dir = cfg.cache_dir.join("src");
    let build_root = cfg.cache_dir.join("cmake-build");
    fs::create_dir_all(&src_dir).map_err(|e| format!("create src dir: {e}"))?;
    fs::create_dir_all(&build_root).map_err(|e| format!("create build dir: {e}"))?;
    fs::create_dir_all(&install_dir).map_err(|e| format!("create install dir: {e}"))?;

    let absl_src = match &cfg.absl_src {
        Some(p) => p.clone(),
        None => fetch_and_extract(
            ABSL_URL,
            &src_dir.join(format!("abseil-cpp-{ABSL_VERSION}.tar.gz")),
            &src_dir.join(format!("abseil-cpp-{ABSL_VERSION}")),
            "abseil-cpp",
        )?,
    };
    let gtest_src = match &cfg.gtest_src {
        Some(p) => p.clone(),
        None => fetch_and_extract(
            GTEST_URL,
            &src_dir.join(format!("googletest-{GTEST_VERSION}.tar.gz")),
            &src_dir.join(format!("googletest-{GTEST_VERSION}")),
            "googletest",
        )?,
    };

    let use_ninja = tool_exists("ninja");
    let generator = if use_ninja { "Ninja" } else { "Unix Makefiles" };

    // Build and install Abseil statically.
    eprintln!("==> Building static abseil-cpp {ABSL_VERSION} ({generator}, -j{jobs})...");
    let absl_build = build_root.join("abseil");
    run_cmake_build(
        &absl_src,
        &absl_build,
        &install_dir,
        generator,
        tc,
        jobs,
        &[
            "-DBUILD_SHARED_LIBS=OFF",
            "-DCMAKE_BUILD_TYPE=Release",
            "-DCMAKE_CXX_STANDARD=17",
            "-DCMAKE_CXX_STANDARD_REQUIRED=ON",
            "-DABSL_PROPAGATE_CXX_STD=ON",
            "-DABSL_BUILD_TESTING=OFF",
            "-DABSL_ENABLE_INSTALL=ON",
            "-DCMAKE_POSITION_INDEPENDENT_CODE=OFF",
        ],
        "abseil-cpp",
    )?;

    // Build and install GoogleTest + GoogleMock statically.
    eprintln!("==> Building static googletest {GTEST_VERSION} ({generator}, -j{jobs})...");
    let gtest_build = build_root.join("googletest");
    run_cmake_build(
        &gtest_src,
        &gtest_build,
        &install_dir,
        generator,
        tc,
        jobs,
        &[
            "-DBUILD_SHARED_LIBS=OFF",
            "-DCMAKE_BUILD_TYPE=Release",
            "-DCMAKE_CXX_STANDARD=17",
            "-DCMAKE_CXX_STANDARD_REQUIRED=ON",
            "-DBUILD_GMOCK=ON",
            "-DINSTALL_GTEST=ON",
            "-DCMAKE_POSITION_INDEPENDENT_CODE=OFF",
        ],
        "googletest",
    )?;

    fs::write(&stamp_path, expected_stamp)
        .map_err(|e| format!("failed to write deps stamp: {e}"))?;
    Ok(install_dir)
}

fn fetch_and_extract(
    url: &str,
    tarball: &Path,
    extracted_dir: &Path,
    label: &str,
) -> Result<PathBuf, String> {
    if extracted_dir.is_dir() && extracted_dir.join("CMakeLists.txt").is_file() {
        return Ok(extracted_dir.to_path_buf());
    }
    if !tarball.is_file() {
        eprintln!("==> Downloading {label} from {url}...");
        let tmp_tar = tarball.with_extension("tar.gz.part");
        let status = Command::new("curl")
            .args(["-fsSL", "--retry", "3", "-o"])
            .arg(&tmp_tar)
            .arg(url)
            .status()
            .map_err(|e| format!("failed to execute `curl` for {label}: {e}"))?;
        if !status.success() {
            let _ = fs::remove_file(&tmp_tar);
            return Err(format!("curl failed downloading {label} ({status})"));
        }
        fs::rename(&tmp_tar, tarball)
            .map_err(|e| format!("failed to rename {}: {e}", tarball.display()))?;
    }

    let parent = extracted_dir
        .parent()
        .ok_or_else(|| "invalid extract parent".to_string())?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(tarball)
        .arg("-C")
        .arg(parent)
        .status()
        .map_err(|e| format!("failed to run `tar` for {label}: {e}"))?;
    if !status.success() {
        return Err(format!("tar extraction failed for {label} ({status})"));
    }
    if !extracted_dir.is_dir() {
        return Err(format!(
            "expected extracted directory {} after untarring {}",
            extracted_dir.display(),
            tarball.display()
        ));
    }
    Ok(extracted_dir.to_path_buf())
}

#[allow(clippy::too_many_arguments)]
fn run_cmake_build(
    src_dir: &Path,
    build_dir: &Path,
    install_dir: &Path,
    generator: &str,
    tc: &Toolchain,
    jobs: usize,
    extra_defs: &[&str],
    label: &str,
) -> Result<(), String> {
    fs::create_dir_all(build_dir).map_err(|e| format!("create cmake build dir: {e}"))?;

    let mut cfg_cmd = Command::new("cmake");
    cfg_cmd
        .arg("-S")
        .arg(src_dir)
        .arg("-B")
        .arg(build_dir)
        .arg("-G")
        .arg(generator)
        .arg(format!("-DCMAKE_INSTALL_PREFIX={}", install_dir.display()))
        .arg(format!("-DCMAKE_C_COMPILER={}", tc.cc))
        .arg(format!("-DCMAKE_CXX_COMPILER={}", tc.cxx))
        .args(extra_defs);
    let out = cfg_cmd
        .output()
        .map_err(|e| format!("failed to run cmake configure for {label}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cmake configure failed for {label}:\n{}",
            tail_output(&out.stdout, &out.stderr, 2048)
        ));
    }

    let build_out = Command::new("cmake")
        .arg("--build")
        .arg(build_dir)
        .arg("--parallel")
        .arg(jobs.to_string())
        .output()
        .map_err(|e| format!("failed to run cmake build for {label}: {e}"))?;
    if !build_out.status.success() {
        return Err(format!(
            "cmake build failed for {label}:\n{}",
            tail_output(&build_out.stdout, &build_out.stderr, 2048)
        ));
    }

    let inst_out = Command::new("cmake")
        .arg("--install")
        .arg(build_dir)
        .output()
        .map_err(|e| format!("failed to run cmake install for {label}: {e}"))?;
    if !inst_out.status.success() {
        return Err(format!(
            "cmake install failed for {label}:\n{}",
            tail_output(&inst_out.stdout, &inst_out.stderr, 2048)
        ));
    }
    Ok(())
}

fn write_shims(cache_dir: &Path) -> Result<PathBuf, String> {
    let shims_dir = cache_dir.join("shims");
    let bench_dir = shims_dir.join("benchmark");
    fs::create_dir_all(&bench_dir).map_err(|e| format!("create shims dir: {e}"))?;
    write_if_changed(&bench_dir.join("benchmark.h"), BENCHMARK_SHIM_H)?;
    write_if_changed(
        &shims_dir.join("test_util_runfiles_shim.cc"),
        RUNFILES_SHIM_CC,
    )?;
    write_if_changed(
        &shims_dir.join("case_listener_shim.cc"),
        CASE_LISTENER_SHIM_CC,
    )?;
    Ok(shims_dir)
}

fn write_if_changed(path: &Path, content: &str) -> Result<(), String> {
    if let Ok(existing) = fs::read_to_string(path)
        && existing == content
    {
        return Ok(());
    }
    fs::write(path, content).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

struct UtilObjects {
    util_archive: PathBuf,
    test_main_archive: PathBuf,
    errno_safe_allocator_obj: PathBuf,
    case_listener_obj: PathBuf,
}

fn build_gvisor_test_util(
    gvisor_dir: &Path,
    cache_dir: &Path,
    shims_dir: &Path,
    include_dir: &Path,
    tc: &Toolchain,
    jobs: usize,
    force: bool,
) -> Result<UtilObjects, String> {
    let util_src_dir = gvisor_dir.join("test/util");
    let obj_dir = cache_dir.join("util-objs");
    fs::create_dir_all(&obj_dir).map_err(|e| format!("create util-objs: {e}"))?;

    let mut util_sources = Vec::new();
    let entries = fs::read_dir(&util_src_dir)
        .map_err(|e| format!("failed to read {}: {e}", util_src_dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.ends_with(".cc") {
            continue;
        }
        if fname.ends_with("_test.cc")
            || matches!(
                fname,
                "test_main.cc"
                    | "errno_safe_allocator.cc"
                    | "test_util_runfiles.cc"
                    | "fuchsia_capability_util.cc"
                    | "save_util_other.cc"
            )
        {
            continue;
        }
        util_sources.push(path);
    }
    util_sources.push(shims_dir.join("test_util_runfiles_shim.cc"));
    util_sources.sort();

    let test_main_src = util_src_dir.join("test_main.cc");
    let alloc_src = util_src_dir.join("errno_safe_allocator.cc");
    let mut all_compile = util_sources.clone();
    all_compile.push(test_main_src.clone());
    all_compile.push(alloc_src.clone());
    all_compile.push(shims_dir.join("case_listener_shim.cc"));

    let compile_err: Mutex<Option<String>> = Mutex::new(None);
    let idx = AtomicUsize::new(0);
    let n_files = all_compile.len();

    thread::scope(|scope| {
        for _ in 0..jobs.min(n_files.max(1)) {
            scope.spawn(|| {
                loop {
                    if compile_err.lock().unwrap().is_some() {
                        break;
                    }
                    let i = idx.fetch_add(1, Ordering::Relaxed);
                    if i >= n_files {
                        break;
                    }
                    let src = &all_compile[i];
                    let stem = src.file_stem().unwrap().to_str().unwrap();
                    let obj = obj_dir.join(format!("{stem}.o"));
                    if let Err(e) = compile_cxx_object(
                        src,
                        &obj,
                        gvisor_dir,
                        shims_dir,
                        include_dir,
                        &[],
                        tc,
                        force,
                    ) {
                        let mut guard = compile_err.lock().unwrap();
                        if guard.is_none() {
                            *guard = Some(e);
                        }
                        break;
                    }
                }
            });
        }
    });

    if let Some(err) = compile_err.into_inner().unwrap() {
        return Err(err);
    }

    let util_objs: Vec<PathBuf> = util_sources
        .iter()
        .map(|s| obj_dir.join(format!("{}.o", s.file_stem().unwrap().to_str().unwrap())))
        .collect();
    let archive_path = obj_dir.join("libgvisor_test_util.a");
    if force || !archive_path.is_file() || any_newer(&util_objs, &archive_path) {
        let _ = fs::remove_file(&archive_path);
        let mut ar_cmd = Command::new(&tc.ar);
        ar_cmd.arg("rcs").arg(&archive_path).args(&util_objs);
        let out = ar_cmd
            .output()
            .map_err(|e| format!("failed to run `{}`: {e}", tc.ar))?;
        if !out.status.success() {
            return Err(format!(
                "ar failed creating libgvisor_test_util.a:\n{}",
                tail_output(&out.stdout, &out.stderr, 1024)
            ));
        }
    }

    let test_main_obj = obj_dir.join("test_main.o");
    let test_main_archive = obj_dir.join("libgvisor_test_main.a");
    if force
        || !test_main_archive.is_file()
        || any_newer(std::slice::from_ref(&test_main_obj), &test_main_archive)
    {
        let _ = fs::remove_file(&test_main_archive);
        let out = Command::new(&tc.ar)
            .arg("rcs")
            .arg(&test_main_archive)
            .arg(&test_main_obj)
            .output()
            .map_err(|e| format!("failed to run `{}`: {e}", tc.ar))?;
        if !out.status.success() {
            return Err(format!(
                "ar failed creating libgvisor_test_main.a:\n{}",
                tail_output(&out.stdout, &out.stderr, 1024)
            ));
        }
    }

    Ok(UtilObjects {
        util_archive: archive_path,
        test_main_archive,
        errno_safe_allocator_obj: obj_dir.join("errno_safe_allocator.o"),
        case_listener_obj: obj_dir.join("case_listener_shim.o"),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_local_libraries(
    build: &LinuxSyscallBuild,
    needed_libs: &std::collections::BTreeSet<String>,
    gvisor_dir: &Path,
    cache_dir: &Path,
    shims_dir: &Path,
    include_dir: &Path,
    tc: &Toolchain,
    jobs: usize,
    force: bool,
) -> Result<BTreeMap<String, Vec<PathBuf>>, String> {
    let linux_dir = gvisor_dir.join("test/syscalls/linux");
    let obj_dir = cache_dir.join("linux-lib-objs");
    fs::create_dir_all(&obj_dir).map_err(|e| format!("create linux-lib-objs: {e}"))?;

    // Collect every unique (lib_name, src_path, obj_path, copts).
    struct CompileJob {
        lib_name: String,
        src_path: PathBuf,
        obj_path: PathBuf,
        copts: Vec<String>,
    }

    let mut jobs_list = Vec::new();
    let mut map: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for lib_name in needed_libs {
        let Some(lib) = build.libraries.get(lib_name) else {
            continue;
        };
        let mut objs = Vec::new();
        for src in &lib.srcs {
            if !is_compilable_source(src) {
                continue;
            }
            let src_path = linux_dir.join(src);
            let stem = src.replace('/', "__").replace('.', "_");
            let obj_path = obj_dir.join(format!("{lib_name}__{stem}.o"));
            objs.push(obj_path.clone());
            jobs_list.push(CompileJob {
                lib_name: lib_name.clone(),
                src_path,
                obj_path,
                copts: lib.copts.clone(),
            });
        }
        map.insert(lib_name.clone(), objs);
    }

    let failed_libs: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
    let next = AtomicUsize::new(0);
    let total = jobs_list.len();

    thread::scope(|scope| {
        for _ in 0..jobs.min(total.max(1)) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= total {
                        break;
                    }
                    let job = &jobs_list[i];
                    if let Err(e) = compile_cxx_object(
                        &job.src_path,
                        &job.obj_path,
                        gvisor_dir,
                        shims_dir,
                        include_dir,
                        &job.copts,
                        tc,
                        force,
                    ) {
                        failed_libs
                            .lock()
                            .unwrap()
                            .entry(job.lib_name.clone())
                            .or_insert(e);
                    }
                }
            });
        }
    });

    // Remove libs that failed to compile so dependent binaries fail gracefully with diagnostics
    // rather than aborting the entire suite build.
    for (lib_name, err) in failed_libs.into_inner().unwrap() {
        eprintln!("warning: local cc_library `:{lib_name}` failed to compile: {err}");
        map.remove(&lib_name);
    }

    Ok(map)
}

#[allow(clippy::too_many_arguments)]
fn build_single_binary(
    bin: &CcBinaryTarget,
    is_helper: bool,
    tier: Option<Tier>,
    categories: Vec<Category>,
    build: &LinuxSyscallBuild,
    local_lib_objs: &BTreeMap<String, Vec<PathBuf>>,
    util_objs: &UtilObjects,
    gtest_a: &Path,
    gmock_a: &Path,
    absl_libs: &[PathBuf],
    gvisor_dir: &Path,
    cache_dir: &Path,
    shims_dir: &Path,
    include_dir: &Path,
    out_dir: &Path,
    arch: Arch,
    tc: &Toolchain,
    force: bool,
) -> TargetBuildOutcome {
    let start = Instant::now();
    let out_bin = out_dir.join(&bin.name);
    let linux_dir = gvisor_dir.join("test/syscalls/linux");
    let obj_dir = cache_dir.join("bin-objs");
    let _ = fs::create_dir_all(&obj_dir);

    let (local_libs, all_deps) = build.resolve_transitive_deps(&bin.deps);
    let mut src_paths = Vec::new();
    for src in &bin.srcs {
        if is_compilable_source(src) {
            src_paths.push(linux_dir.join(src));
        }
    }

    // Collect local library objects first so cache freshness checks include all link inputs.
    let mut extra_objs = Vec::new();
    for lib_name in &local_libs {
        match local_lib_objs.get(lib_name) {
            Some(objs) => extra_objs.extend(objs.iter().cloned()),
            None => {
                return TargetBuildOutcome {
                    name: bin.name.clone(),
                    is_helper,
                    tier,
                    categories,
                    status: BuildStatus::Failed,
                    duration_ms: start.elapsed().as_millis() as u64,
                    binary_size_bytes: None,
                    verified_static: false,
                    error: Some(format!(
                        "dependency local cc_library `:{lib_name}` failed to build"
                    )),
                };
            }
        }
    }

    let uses_test_main = all_deps.iter().any(|d| d.ends_with(":test_main"));
    let uses_errno_alloc = bin
        .malloc
        .as_deref()
        .is_some_and(|m| m.contains("errno_safe_allocator"));

    let mut freshness_inputs = src_paths.clone();
    freshness_inputs.extend(extra_objs.iter().cloned());
    freshness_inputs.push(util_objs.util_archive.clone());
    if uses_test_main {
        freshness_inputs.push(util_objs.test_main_archive.clone());
    }
    if uses_errno_alloc {
        freshness_inputs.push(util_objs.errno_safe_allocator_obj.clone());
    }
    if !is_helper {
        freshness_inputs.push(util_objs.case_listener_obj.clone());
    }
    freshness_inputs.push(gtest_a.to_path_buf());
    freshness_inputs.push(gmock_a.to_path_buf());
    freshness_inputs.extend(absl_libs.iter().cloned());

    // Fast path: reuse existing verified static binary if the link inputs are the same
    // list as last time and none is newer.
    let inputs_stamp = obj_dir.join(format!("{}.inputs", bin.name));
    let inputs_text: String = freshness_inputs
        .iter()
        .map(|p| format!("{}\n", p.display()))
        .collect();
    if !force
        && out_bin.is_file()
        && fs::read_to_string(&inputs_stamp).is_ok_and(|s| s == inputs_text)
        && !any_newer(&freshness_inputs, &out_bin)
        && verify_static_elf(&out_bin, Some(arch)).is_ok()
    {
        let sz = fs::metadata(&out_bin).ok().map(|m| m.len());
        return TargetBuildOutcome {
            name: bin.name.clone(),
            is_helper,
            tier,
            categories,
            status: BuildStatus::Cached,
            duration_ms: start.elapsed().as_millis() as u64,
            binary_size_bytes: sz,
            verified_static: true,
            error: None,
        };
    }

    // Compile binary's own source files.
    let mut bin_objs = Vec::new();
    for src_path in &src_paths {
        let fname = src_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("src");
        let obj_path = obj_dir.join(format!("{}__{}.o", bin.name, fname.replace('.', "_")));
        if let Err(e) = compile_cxx_object(
            src_path,
            &obj_path,
            gvisor_dir,
            shims_dir,
            include_dir,
            &bin.copts,
            tc,
            force,
        ) {
            return TargetBuildOutcome {
                name: bin.name.clone(),
                is_helper,
                tier,
                categories,
                status: BuildStatus::Failed,
                duration_ms: start.elapsed().as_millis() as u64,
                binary_size_bytes: None,
                verified_static: false,
                error: Some(e),
            };
        }
        bin_objs.push(obj_path);
    }

    // Link fully statically into a temp file, verify zero PT_INTERP, then atomically rename.
    let tmp_out = out_dir.join(format!(".{}.tmp.{}", bin.name, std::process::id()));

    let mut link_cmd = Command::new(&tc.cxx);
    link_cmd
        .arg("-static")
        .arg("-pthread")
        .arg("-o")
        .arg(&tmp_out)
        .args(&bin_objs)
        .args(&extra_objs);

    if uses_test_main {
        link_cmd.arg(&util_objs.test_main_archive);
    }
    if uses_errno_alloc {
        link_cmd.arg(&util_objs.errno_safe_allocator_obj);
    }
    if !is_helper {
        link_cmd.arg(&util_objs.case_listener_obj);
    }
    link_cmd
        .arg(&util_objs.util_archive)
        .arg(gmock_a)
        .arg(gtest_a);

    link_cmd.arg("-Wl,--start-group");
    link_cmd.args(absl_libs);
    link_cmd.arg("-Wl,--end-group");

    // Ensure static pthread linkage on glibc <2.34 as well as >=2.34.
    link_cmd.args(["-Wl,--whole-archive", "-lpthread", "-Wl,--no-whole-archive"]);

    for opt in &bin.linkopts {
        link_cmd.arg(opt);
    }
    link_cmd.args(["-lrt", "-lm", "-ldl"]);

    let link_out = match link_cmd.output() {
        Ok(o) => o,
        Err(e) => {
            let _ = fs::remove_file(&tmp_out);
            return TargetBuildOutcome {
                name: bin.name.clone(),
                is_helper,
                tier,
                categories,
                status: BuildStatus::Failed,
                duration_ms: start.elapsed().as_millis() as u64,
                binary_size_bytes: None,
                verified_static: false,
                error: Some(format!("failed to spawn linker `{}`: {e}", tc.cxx)),
            };
        }
    };

    if !link_out.status.success() {
        let _ = fs::remove_file(&tmp_out);
        return TargetBuildOutcome {
            name: bin.name.clone(),
            is_helper,
            tier,
            categories,
            status: BuildStatus::Failed,
            duration_ms: start.elapsed().as_millis() as u64,
            binary_size_bytes: None,
            verified_static: false,
            error: Some(format!(
                "static link failed:\n{}",
                tail_output(&link_out.stdout, &link_out.stderr, 1024)
            )),
        };
    }

    // Verify ELF has zero PT_INTERP and zero PT_DYNAMIC.
    if let Err(e) = verify_static_elf(&tmp_out, Some(arch)) {
        let _ = fs::remove_file(&tmp_out);
        return TargetBuildOutcome {
            name: bin.name.clone(),
            is_helper,
            tier,
            categories,
            status: BuildStatus::Failed,
            duration_ms: start.elapsed().as_millis() as u64,
            binary_size_bytes: None,
            verified_static: false,
            error: Some(format!("ELF static verification failed: {e}")),
        };
    }

    if let Err(e) = fs::rename(&tmp_out, &out_bin) {
        let _ = fs::remove_file(&tmp_out);
        return TargetBuildOutcome {
            name: bin.name.clone(),
            is_helper,
            tier,
            categories,
            status: BuildStatus::Failed,
            duration_ms: start.elapsed().as_millis() as u64,
            binary_size_bytes: None,
            verified_static: false,
            error: Some(format!("rename binary failed: {e}")),
        };
    }

    let _ = fs::write(&inputs_stamp, &inputs_text);
    let sz = fs::metadata(&out_bin).ok().map(|m| m.len());
    TargetBuildOutcome {
        name: bin.name.clone(),
        is_helper,
        tier,
        categories,
        status: BuildStatus::Built,
        duration_ms: start.elapsed().as_millis() as u64,
        binary_size_bytes: sz,
        verified_static: true,
        error: None,
    }
}

fn install_script_and_rseq_helpers(
    gvisor_dir: &Path,
    helpers_dir: &Path,
    arch: Arch,
    tc: &Toolchain,
    force: bool,
) {
    // Copy exit_script.sh -> helpers/exit_script with +x permissions.
    let exit_script_src = gvisor_dir.join("test/syscalls/linux/exit_script.sh");
    let exit_script_dst = helpers_dir.join("exit_script");
    if exit_script_src.is_file()
        && (force || !exit_script_dst.is_file())
        && fs::copy(&exit_script_src, &exit_script_dst).is_ok()
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&exit_script_dst, fs::Permissions::from_mode(0o755));
        }
    }

    // Build standalone freestanding rseq binary (matching test/syscalls/linux/rseq/BUILD).
    let rseq_dir = gvisor_dir.join("test/syscalls/linux/rseq");
    let rseq_dst = helpers_dir.join("rseq");
    if rseq_dir.is_dir() && (force || !rseq_dst.is_file()) {
        let (crit_s, start_s) = match arch {
            Arch::X86_64 => ("critical_amd64.S", "start_amd64.S"),
            Arch::Aarch64 => ("critical_arm64.S", "start_arm64.S"),
        };
        let mut cmd = Command::new(&tc.cxx);
        cmd.current_dir(gvisor_dir)
            .args([
                "-I.",
                "-O2",
                "-std=c++17",
                "-static",
                "-no-pie",
                "-nostdlib",
                "-ffreestanding",
                "-fno-exceptions",
                "-o",
            ])
            .arg(&rseq_dst)
            .arg(rseq_dir.join(crit_s))
            .arg(rseq_dir.join(start_s))
            .arg(rseq_dir.join("rseq.cc"));
        if let Ok(out) = cmd.output()
            && !out.status.success()
        {
            eprintln!(
                "warning: standalone rseq helper failed to build:\n{}",
                tail_output(&out.stdout, &out.stderr, 512)
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_cxx_object(
    src: &Path,
    obj: &Path,
    gvisor_dir: &Path,
    shims_dir: &Path,
    include_dir: &Path,
    extra_copts: &[String],
    tc: &Toolchain,
    force: bool,
) -> Result<(), String> {
    if !force && obj.is_file() && !any_newer(&[src.to_path_buf()], obj) {
        return Ok(());
    }
    let tmp_obj = obj.with_extension(format!("o.tmp.{}", std::process::id()));
    let mut cmd = Command::new(&tc.cxx);
    cmd.args(tc.base_cxxflags())
        .arg("-I")
        .arg(gvisor_dir)
        .arg("-I")
        .arg(shims_dir)
        .arg("-I")
        .arg(include_dir);
    for opt in extra_copts {
        if tc.filter_copt(opt) {
            cmd.arg(opt);
        }
    }
    cmd.arg("-c").arg(src).arg("-o").arg(&tmp_obj);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run `{}` on {}: {e}", tc.cxx, src.display()))?;
    if !out.status.success() {
        let _ = fs::remove_file(&tmp_obj);
        return Err(format!(
            "compile failed for {}:\n{}",
            src.display(),
            tail_output(&out.stdout, &out.stderr, 1024)
        ));
    }
    fs::rename(&tmp_obj, obj).map_err(|e| format!("failed to rename {}: {e}", obj.display()))?;
    Ok(())
}

fn is_compilable_source(src: &str) -> bool {
    src.ends_with(".cc") || src.ends_with(".cpp") || src.ends_with(".c") || src.ends_with(".S")
}

fn find_install_dirs(install_dir: &Path) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let include_dir = install_dir.join("include");
    if !include_dir.is_dir() {
        return Err(format!("missing include dir {}", include_dir.display()));
    }
    let mut lib_dirs = Vec::new();
    for candidate in [
        "lib",
        "lib64",
        "lib/x86_64-linux-gnu",
        "lib/aarch64-linux-gnu",
    ] {
        let p = install_dir.join(candidate);
        if p.is_dir() {
            lib_dirs.push(p);
        }
    }
    if lib_dirs.is_empty() {
        return Err(format!(
            "no lib directory found under {}",
            install_dir.display()
        ));
    }
    Ok((include_dir, lib_dirs))
}

fn find_static_lib(lib_dirs: &[PathBuf], filename: &str) -> Result<PathBuf, String> {
    for dir in lib_dirs {
        let p = dir.join(filename);
        if p.is_file() {
            return Ok(p);
        }
    }
    Err(format!(
        "static library `{filename}` not found in {lib_dirs:?}"
    ))
}

fn collect_absl_libs(lib_dirs: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut libs = Vec::new();
    for dir in lib_dirs {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(name) = path.file_name().and_then(|s| s.to_str())
                    && name.starts_with("libabsl_")
                    && name.ends_with(".a")
                {
                    libs.push(path);
                }
            }
        }
    }
    libs.sort();
    libs.dedup();
    if libs.is_empty() {
        return Err(format!(
            "no `libabsl_*.a` static archives found in {lib_dirs:?}"
        ));
    }
    Ok(libs)
}

fn any_newer(inputs: &[PathBuf], output: &Path) -> bool {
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

fn tool_exists(name: &str) -> bool {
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

fn tail_output(stdout: &[u8], stderr: &[u8], max_bytes: usize) -> String {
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

/// Format a human-readable duration string from milliseconds.
pub fn format_duration_ms(ms: u64) -> String {
    let d = Duration::from_millis(ms);
    if ms >= 1000 {
        format!("{:.2}s", d.as_secs_f64())
    } else {
        format!("{ms}ms")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn write_manifest_atomic_merges_existing_targets_on_filtered_build() {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let dir = env::temp_dir().join(format!(
            "rvisor-manifest-merge-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("manifest.json");

        let make_report = |name: &str| BuildReport {
            arch: Arch::X86_64,
            compiler: "g++".into(),
            out_dir: dir.clone(),
            cache_dir: dir.clone(),
            deps_elapsed_ms: 0,
            util_elapsed_ms: 0,
            libs_elapsed_ms: 0,
            targets_elapsed_ms: 1,
            total_elapsed_ms: 1,
            outcomes: vec![TargetBuildOutcome {
                name: name.into(),
                is_helper: false,
                tier: Some(Tier::G1Adjacent),
                categories: Vec::new(),
                status: BuildStatus::Built,
                duration_ms: 1,
                binary_size_bytes: Some(1234),
                verified_static: true,
                error: None,
            }],
        };

        write_manifest_atomic(&manifest, &make_report("brk_test"), false).unwrap();
        write_manifest_atomic(&manifest, &make_report("mmap_test"), true).unwrap();

        let parsed = crate::json::parse(&fs::read_to_string(&manifest).unwrap()).unwrap();
        let names: Vec<&str> = parsed
            .get("targets")
            .and_then(JsonValue::as_array)
            .unwrap()
            .iter()
            .filter_map(|v| v.get("name").and_then(JsonValue::as_str))
            .collect();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(names, vec!["brk_test", "mmap_test"]);
    }
}
