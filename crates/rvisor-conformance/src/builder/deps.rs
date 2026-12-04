use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::BuildConfig;
use super::toolchain::{Toolchain, tail_output, tool_exists};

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

pub(super) fn ensure_static_deps(
    cfg: &BuildConfig,
    tc: &Toolchain,
    jobs: usize,
) -> Result<PathBuf, String> {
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

pub(super) fn write_shims(cache_dir: &Path) -> Result<PathBuf, String> {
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

pub(super) fn find_install_dirs(install_dir: &Path) -> Result<(PathBuf, Vec<PathBuf>), String> {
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

pub(super) fn find_static_lib(lib_dirs: &[PathBuf], filename: &str) -> Result<PathBuf, String> {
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

pub(super) fn collect_absl_libs(lib_dirs: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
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
