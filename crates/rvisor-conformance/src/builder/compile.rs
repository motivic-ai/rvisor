use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Instant;

use crate::build_parser::{CcBinaryTarget, LinuxSyscallBuild};
use crate::catalog::{Category, Tier};
use crate::elf::{Arch, verify_static_elf};

use super::toolchain::{Toolchain, any_newer, tail_output};
use super::{BuildStatus, TargetBuildOutcome};

pub(super) struct UtilObjects {
    util_archive: PathBuf,
    test_main_archive: PathBuf,
    errno_safe_allocator_obj: PathBuf,
    case_listener_obj: PathBuf,
}

pub(super) fn build_gvisor_test_util(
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
pub(super) fn build_local_libraries(
    build: &LinuxSyscallBuild,
    needed_libs: &BTreeSet<String>,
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
pub(super) fn build_single_binary(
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

pub(super) fn install_script_and_rseq_helpers(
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
