#![forbid(unsafe_code)]

#[path = "../codegen.rs"]
mod codegen;
mod common;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_sys::{
    MAX_SYSCALL_NR, RestartKind, SyscallArgs, SyscallOutcome, dispatch_syscall,
    dispatch_syscall_arm64, dispatch_syscall_x86_64, lookup_syscall, lookup_syscall_arm64,
    lookup_syscall_x86_64, sys,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rustc_bin() -> std::ffi::OsString {
    std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into())
}

/// Builds a temporary crate around the REAL output of `codegen::collect_item_modules`
/// and `codegen::generate_dispatch_code` and compiles it with `rustc`.
fn compile_generated_crate(
    prefix: &str,
    sys_files: &[(&str, &str)],
    main_body: Option<&str>,
) -> (TempDir, PathBuf, Output) {
    let tmp = TempDir::new(prefix);
    let sys_dir = tmp.0.join("sys");
    fs::create_dir_all(&sys_dir).expect("create sys dir");

    for (name, contents) in sys_files {
        fs::write(sys_dir.join(name), contents).expect("write syscall fixture");
    }

    let modules = codegen::collect_item_modules(&sys_dir);
    let generated = codegen::generate_dispatch_code(&sys_dir, &modules);
    fs::write(tmp.0.join("sys_generated.rs"), generated).expect("write sys_generated.rs");

    let mut root_src = String::from(
        r#"#![forbid(unsafe_code)]

pub const MAX_SYSCALL_NR: usize = 512;

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SyscallArgs {
    pub args: [u64; 6],
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SyscallOutcome {
    Return(u64),
    Error(i32),
}

pub type SyscallHandler = fn(&SyscallArgs) -> SyscallOutcome;

#[derive(Copy, Clone)]
pub struct SyscallEntry {
    pub nr: usize,
    pub name: &'static str,
    pub handler: SyscallHandler,
}

#[derive(Copy, Clone)]
pub struct SyscallSpec {
    pub name: &'static str,
    pub nr_arm64: Option<usize>,
    pub nr_x86_64: Option<usize>,
    pub handler: SyscallHandler,
}

pub mod sys {
    include!("sys_generated.rs");
}
"#,
    );

    if let Some(body) = main_body {
        root_src.push_str("\nfn main() {\n");
        root_src.push_str(body);
        root_src.push_str("\n}\n");
    }

    let root_path = tmp.0.join("root.rs");
    fs::write(&root_path, root_src).expect("write root.rs");

    let out_path = if main_body.is_some() {
        tmp.0.join("harness_bin")
    } else {
        tmp.0.join("libharness.rlib")
    };

    let mut cmd = Command::new(rustc_bin());
    cmd.arg("--edition=2024");
    if main_body.is_some() {
        cmd.arg("--crate-type=bin").arg("-D").arg("warnings");
    } else {
        cmd.arg("--crate-type=lib");
    }
    cmd.arg(&root_path).arg("-o").arg(&out_path);

    let output = cmd.output().expect("invoke rustc");
    (tmp, out_path, output)
}

#[test]
fn real_syscalls_are_generated_and_slot_511_is_unregistered() {
    const GETPID_ARM64: usize = 172;
    const GETPID_X86_64: usize = 39;
    const EXIT_GROUP_ARM64: usize = 94;
    const EXIT_GROUP_X86_64: usize = 231;
    const RETIRED_PLACEHOLDER_NR: usize = MAX_SYSCALL_NR - 1;

    // Real syscalls are registered in both architecture tables and in REGISTERED_SYSCALLS.
    let entry_arm64 = lookup_syscall_arm64(GETPID_ARM64).expect("getpid registered on arm64");
    assert_eq!(entry_arm64.nr, GETPID_ARM64);
    assert_eq!(entry_arm64.name, "getpid");

    let entry_x86_64 = lookup_syscall_x86_64(GETPID_X86_64).expect("getpid registered on x86_64");
    assert_eq!(entry_x86_64.nr, GETPID_X86_64);
    assert_eq!(entry_x86_64.name, "getpid");

    let exit_arm64 =
        lookup_syscall_arm64(EXIT_GROUP_ARM64).expect("exit_group registered on arm64");
    assert_eq!(exit_arm64.nr, EXIT_GROUP_ARM64);
    assert_eq!(exit_arm64.name, "exit_group");

    let exit_x86_64 =
        lookup_syscall_x86_64(EXIT_GROUP_X86_64).expect("exit_group registered on x86_64");
    assert_eq!(exit_x86_64.nr, EXIT_GROUP_X86_64);
    assert_eq!(exit_x86_64.name, "exit_group");

    #[cfg(target_arch = "x86_64")]
    let active_getpid_nr = GETPID_X86_64;
    #[cfg(not(target_arch = "x86_64"))]
    let active_getpid_nr = GETPID_ARM64;
    let entry_active = lookup_syscall(active_getpid_nr).expect("getpid registered on active arch");
    assert_eq!(entry_active.nr, active_getpid_nr);
    assert_eq!(entry_active.name, "getpid");

    let spec = sys::REGISTERED_SYSCALLS
        .iter()
        .find(|s| s.name == "getpid")
        .expect("getpid present in REGISTERED_SYSCALLS");
    assert_eq!(spec.nr_arm64, Some(GETPID_ARM64));
    assert_eq!(spec.nr_x86_64, Some(GETPID_X86_64));

    assert!(
        sys::REGISTERED_SYSCALLS
            .iter()
            .all(|s| s.name != "placeholder"),
        "step-0 placeholder must not be present in production REGISTERED_SYSCALLS"
    );

    let mut env = common::TestKernelEnv::new_stub();
    let default_args = SyscallArgs::default();
    let expected_pid = u64::from(env.tasks.task_meta(&env.thread, env.task).unwrap().tgid);

    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            (spec.handler)(&mut ctx, &default_args),
            SyscallOutcome::Return(expected_pid)
        );
        assert_eq!(
            dispatch_syscall_arm64(GETPID_ARM64, &mut ctx, &default_args),
            SyscallOutcome::Return(expected_pid)
        );
        assert_eq!(
            dispatch_syscall_x86_64(GETPID_X86_64, &mut ctx, &default_args),
            SyscallOutcome::Return(expected_pid)
        );
        assert_eq!(
            dispatch_syscall(active_getpid_nr, &mut ctx, &default_args),
            SyscallOutcome::Return(expected_pid)
        );

        // Retired slot 511, adjacent unregistered slot, and out-of-range slots return ENOSYS cleanly.
        for nr in [
            RETIRED_PLACEHOLDER_NR,
            RETIRED_PLACEHOLDER_NR - 1,
            MAX_SYSCALL_NR,
            usize::MAX,
        ] {
            assert!(lookup_syscall_arm64(nr).is_none());
            assert!(lookup_syscall_x86_64(nr).is_none());
            assert!(lookup_syscall(nr).is_none());
            assert_eq!(
                dispatch_syscall_arm64(nr, &mut ctx, &default_args),
                SyscallOutcome::Error(Errno::ENOSYS)
            );
            assert_eq!(
                dispatch_syscall_x86_64(nr, &mut ctx, &default_args),
                SyscallOutcome::Error(Errno::ENOSYS)
            );
            assert_eq!(
                dispatch_syscall(nr, &mut ctx, &default_args),
                SyscallOutcome::Error(Errno::ENOSYS)
            );
        }
    }

    env.teardown();
}

#[test]
fn syscall_outcome_conversions_and_variants() {
    assert_eq!(
        SyscallOutcome::from(Errno::EINVAL),
        SyscallOutcome::Error(Errno::EINVAL)
    );
    assert_eq!(SyscallOutcome::from(Ok(0)), SyscallOutcome::Return(0));
    assert_eq!(SyscallOutcome::from(Ok(99)), SyscallOutcome::Return(99));
    assert_eq!(
        SyscallOutcome::from(Err(Errno::EFAULT)),
        SyscallOutcome::Error(Errno::EFAULT)
    );

    let res_ok: Result<u64, Errno> = Ok(1234);
    let res_err: Result<u64, Errno> = Err(Errno::ENOSYS);
    assert_eq!(SyscallOutcome::from(res_ok), SyscallOutcome::Return(1234));
    assert_eq!(
        SyscallOutcome::from(res_err),
        SyscallOutcome::Error(Errno::ENOSYS)
    );

    assert_eq!(
        SyscallOutcome::from(RestartKind::Sys),
        SyscallOutcome::Restart(RestartKind::Sys)
    );
    assert_eq!(
        SyscallOutcome::from(RestartKind::NoIntr),
        SyscallOutcome::Restart(RestartKind::NoIntr)
    );
    assert_eq!(
        SyscallOutcome::from(RestartKind::NoHand),
        SyscallOutcome::Restart(RestartKind::NoHand)
    );
    assert_eq!(
        SyscallOutcome::from(RestartKind::RestartBlock),
        SyscallOutcome::Restart(RestartKind::RestartBlock)
    );
    assert_eq!(
        SyscallOutcome::from(RestartKind::StopTheWorld),
        SyscallOutcome::Restart(RestartKind::StopTheWorld)
    );

    let outcomes = [
        SyscallOutcome::Return(0),
        SyscallOutcome::Error(Errno::EPERM),
        SyscallOutcome::NoWriteReturn,
        SyscallOutcome::ExitTask(1),
        SyscallOutcome::ExitGroup(42),
        SyscallOutcome::Restart(RestartKind::StopTheWorld),
    ];
    for (i, a) in outcomes.iter().enumerate() {
        for (j, b) in outcomes.iter().enumerate() {
            assert_eq!(a == b, i == j);
        }
    }
}

#[test]
fn collect_item_modules_filters_and_sorts_deterministically() {
    let tmp = TempDir::new("rvisor-collect-modules");
    fs::write(tmp.0.join("zeta.rs"), "").expect("write zeta.rs");
    fs::write(tmp.0.join("alpha.rs"), "").expect("write alpha.rs");
    fs::write(tmp.0.join("mod.rs"), "").expect("write mod.rs");
    fs::write(tmp.0.join("_helper.rs"), "").expect("write _helper.rs");
    fs::write(tmp.0.join("README.txt"), "").expect("write README.txt");
    fs::create_dir(tmp.0.join("subdir")).expect("create subdir");

    assert!(codegen::is_valid_ident("getpid"));
    assert!(codegen::is_valid_ident("rt_sigaction2"));
    assert!(!codegen::is_valid_ident(""));
    assert!(!codegen::is_valid_ident("Upper"));
    assert!(!codegen::is_valid_ident("1bad"));
    assert!(!codegen::is_valid_ident("bad-name"));

    let modules = codegen::collect_item_modules(&tmp.0);
    assert_eq!(modules, vec!["alpha".to_owned(), "zeta".to_owned()]);
}

#[test]
fn codegen_rejects_duplicate_arm64_syscall_number() {
    let (_tmp, _out, output) = compile_generated_crate(
        "rvisor-dup-arm64",
        &[
            (
                "alpha.rs",
                r#"
use crate::{SyscallArgs, SyscallOutcome};
pub const SYSCALL_NAME: &str = "alpha";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(172);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(39);
pub fn handle(_args: &SyscallArgs) -> SyscallOutcome { SyscallOutcome::Return(1) }
"#,
            ),
            (
                "beta.rs",
                r#"
use crate::{SyscallArgs, SyscallOutcome};
pub const SYSCALL_NAME: &str = "beta";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(172);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(40);
pub fn handle(_args: &SyscallArgs) -> SyscallOutcome { SyscallOutcome::Return(2) }
"#,
            ),
        ],
        None,
    );

    assert!(
        !output.status.success(),
        "expected duplicate arm64 syscall numbers to fail compilation"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("duplicate arm64 syscall number registered by src/sys/beta.rs"),
        "expected arm64 duplicate compile error, got:\n{stderr}"
    );
}

#[test]
fn codegen_rejects_duplicate_x86_64_syscall_number() {
    let (_tmp, _out, output) = compile_generated_crate(
        "rvisor-dup-x86_64",
        &[
            (
                "alpha.rs",
                r#"
use crate::{SyscallArgs, SyscallOutcome};
pub const SYSCALL_NAME: &str = "alpha";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(172);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(39);
pub fn handle(_args: &SyscallArgs) -> SyscallOutcome { SyscallOutcome::Return(1) }
"#,
            ),
            (
                "beta.rs",
                r#"
use crate::{SyscallArgs, SyscallOutcome};
pub const SYSCALL_NAME: &str = "beta";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(173);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(39);
pub fn handle(_args: &SyscallArgs) -> SyscallOutcome { SyscallOutcome::Return(2) }
"#,
            ),
        ],
        None,
    );

    assert!(
        !output.status.success(),
        "expected duplicate x86_64 syscall numbers to fail compilation"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("duplicate x86_64 syscall number registered by src/sys/beta.rs"),
        "expected x86_64 duplicate compile error, got:\n{stderr}"
    );
}

#[test]
fn codegen_supports_x86_64_only_syscall() {
    let (_tmp, bin_path, output) = compile_generated_crate(
        "rvisor-x86_64-only",
        &[
            (
                "open.rs",
                r#"
use crate::{SyscallArgs, SyscallOutcome};
pub const SYSCALL_NAME: &str = "open";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(2);
pub fn handle(args: &SyscallArgs) -> SyscallOutcome {
    if args.args[0] == 0 {
        SyscallOutcome::Error(2)
    } else {
        SyscallOutcome::Return(args.args[0])
    }
}
"#,
            ),
            (
                "mod.rs",
                r#"compile_error!("mod.rs must not be included by codegen");"#,
            ),
            (
                "_helper.rs",
                r#"compile_error!("_helper.rs must not be included by codegen");"#,
            ),
        ],
        Some(
            r#"
    assert!(sys::SYSCALL_TABLE_ARM64.iter().all(|slot| slot.is_none()));

    let entry = sys::SYSCALL_TABLE_X86_64[2].expect("open registered in SYSCALL_TABLE_X86_64");
    assert_eq!(entry.nr, 2);
    assert_eq!(entry.name, "open");
    assert_eq!((entry.handler)(&SyscallArgs::default()), SyscallOutcome::Error(2));
    assert_eq!(
        (entry.handler)(&SyscallArgs { args: [5, 0, 0, 0, 0, 0] }),
        SyscallOutcome::Return(5)
    );

    for (idx, slot) in sys::SYSCALL_TABLE_X86_64.iter().enumerate() {
        if idx != 2 {
            assert!(slot.is_none(), "unexpected x86_64 entry at slot {idx}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    assert!(sys::SYSCALL_TABLE[2].is_some());
    #[cfg(not(target_arch = "x86_64"))]
    assert!(sys::SYSCALL_TABLE[2].is_none());

    assert_eq!(sys::REGISTERED_SYSCALLS.len(), 1);
    let spec = sys::REGISTERED_SYSCALLS[0];
    assert_eq!(spec.name, "open");
    assert_eq!(spec.nr_arm64, None);
    assert_eq!(spec.nr_x86_64, Some(2));
    assert_eq!(
        (spec.handler)(&SyscallArgs { args: [9, 0, 0, 0, 0, 0] }),
        SyscallOutcome::Return(9)
    );
"#,
        ),
    );

    assert!(
        output.status.success(),
        "expected x86-64-only syscall crate to compile cleanly with -D warnings, stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let run = Command::new(&bin_path)
        .output()
        .expect("run compiled x86-64-only harness");
    assert!(
        run.status.success(),
        "x86-64-only harness failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn codegen_supports_mixed_multi_arch_and_arm64_only_syscalls() {
    let (_tmp, bin_path, output) = compile_generated_crate(
        "rvisor-mixed-multi-arch",
        &[
            (
                "getpid.rs",
                r#"
use crate::{SyscallArgs, SyscallOutcome};
pub const SYSCALL_NAME: &str = "getpid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(172);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(39);
pub fn handle(_args: &SyscallArgs) -> SyscallOutcome { SyscallOutcome::Return(1000) }
"#,
            ),
            (
                "open.rs",
                r#"
use crate::{SyscallArgs, SyscallOutcome};
pub const SYSCALL_NAME: &str = "open";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(2);
pub fn handle(_args: &SyscallArgs) -> SyscallOutcome { SyscallOutcome::Return(2) }
"#,
            ),
            (
                "arm64_special.rs",
                r#"
use crate::{SyscallArgs, SyscallOutcome};
pub const SYSCALL_NAME: &str = "arm64_special";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(56);
pub const SYSCALL_NR_X86_64: Option<usize> = None;
pub fn handle(_args: &SyscallArgs) -> SyscallOutcome { SyscallOutcome::Return(56) }
"#,
            ),
        ],
        Some(
            r#"
    assert_eq!(sys::SYSCALL_TABLE_ARM64[172].unwrap().name, "getpid");
    assert_eq!(sys::SYSCALL_TABLE_ARM64[56].unwrap().name, "arm64_special");
    assert!(sys::SYSCALL_TABLE_ARM64[2].is_none());
    assert!(sys::SYSCALL_TABLE_ARM64[39].is_none());

    assert_eq!(sys::SYSCALL_TABLE_X86_64[39].unwrap().name, "getpid");
    assert_eq!(sys::SYSCALL_TABLE_X86_64[2].unwrap().name, "open");
    assert!(sys::SYSCALL_TABLE_X86_64[56].is_none());
    assert!(sys::SYSCALL_TABLE_X86_64[172].is_none());

    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(sys::SYSCALL_TABLE[39].unwrap().name, "getpid");
        assert_eq!(sys::SYSCALL_TABLE[2].unwrap().name, "open");
        assert!(sys::SYSCALL_TABLE[56].is_none());
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        assert_eq!(sys::SYSCALL_TABLE[172].unwrap().name, "getpid");
        assert_eq!(sys::SYSCALL_TABLE[56].unwrap().name, "arm64_special");
        assert!(sys::SYSCALL_TABLE[2].is_none());
    }

    let names: Vec<&str> = sys::REGISTERED_SYSCALLS.iter().map(|s| s.name).collect();
    assert_eq!(names, vec!["arm64_special", "getpid", "open"]);
    assert_eq!(sys::REGISTERED_SYSCALLS[0].nr_arm64, Some(56));
    assert_eq!(sys::REGISTERED_SYSCALLS[0].nr_x86_64, None);
    assert_eq!(sys::REGISTERED_SYSCALLS[1].nr_arm64, Some(172));
    assert_eq!(sys::REGISTERED_SYSCALLS[1].nr_x86_64, Some(39));
    assert_eq!(sys::REGISTERED_SYSCALLS[2].nr_arm64, None);
    assert_eq!(sys::REGISTERED_SYSCALLS[2].nr_x86_64, Some(2));
    assert_eq!((sys::REGISTERED_SYSCALLS[0].handler)(&SyscallArgs::default()), SyscallOutcome::Return(56));
    assert_eq!((sys::REGISTERED_SYSCALLS[1].handler)(&SyscallArgs::default()), SyscallOutcome::Return(1000));
    assert_eq!((sys::REGISTERED_SYSCALLS[2].handler)(&SyscallArgs::default()), SyscallOutcome::Return(2));
"#,
        ),
    );

    assert!(
        output.status.success(),
        "expected mixed multi-arch crate to compile cleanly with -D warnings, stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let run = Command::new(&bin_path)
        .output()
        .expect("run compiled mixed multi-arch harness");
    assert!(
        run.status.success(),
        "mixed multi-arch harness failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn codegen_rejects_out_of_range_arm64_syscall_number() {
    let (_tmp, _out, output) = compile_generated_crate(
        "rvisor-oob-arm64",
        &[(
            "oob_arm64.rs",
            r#"
use crate::{MAX_SYSCALL_NR, SyscallArgs, SyscallOutcome};
pub const SYSCALL_NAME: &str = "oob_arm64";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(MAX_SYSCALL_NR);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(1);
pub fn handle(_args: &SyscallArgs) -> SyscallOutcome { SyscallOutcome::Return(0) }
"#,
        )],
        None,
    );

    assert!(
        !output.status.success(),
        "expected out-of-range arm64 syscall number to fail compilation"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "arm64 syscall number in src/sys/oob_arm64.rs is out of range (must be < MAX_SYSCALL_NR)"
        ),
        "expected arm64 out-of-range compile error, got:\n{stderr}"
    );
}

#[test]
fn codegen_rejects_out_of_range_x86_64_syscall_number() {
    let (_tmp, _out, output) = compile_generated_crate(
        "rvisor-oob-x86_64",
        &[(
            "oob_x86_64.rs",
            r#"
use crate::{MAX_SYSCALL_NR, SyscallArgs, SyscallOutcome};
pub const SYSCALL_NAME: &str = "oob_x86_64";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(1);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(MAX_SYSCALL_NR);
pub fn handle(_args: &SyscallArgs) -> SyscallOutcome { SyscallOutcome::Return(0) }
"#,
        )],
        None,
    );

    assert!(
        !output.status.success(),
        "expected out-of-range x86_64 syscall number to fail compilation"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "x86_64 syscall number in src/sys/oob_x86_64.rs is out of range (must be < MAX_SYSCALL_NR)"
        ),
        "expected x86_64 out-of-range compile error, got:\n{stderr}"
    );
}
