#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_sys::{
    PLACEHOLDER_SYSCALL_NR, SyscallArgs, dispatch_syscall, lookup_syscall, sys,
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

#[test]
fn placeholder_syscall_is_generated_and_dispatched() {
    let entry = lookup_syscall(PLACEHOLDER_SYSCALL_NR).expect("placeholder syscall registered");
    assert_eq!(entry.nr, PLACEHOLDER_SYSCALL_NR);
    assert_eq!(entry.name, "placeholder");
    assert!(
        sys::REGISTERED_SYSCALLS
            .iter()
            .any(|e| e.nr == PLACEHOLDER_SYSCALL_NR && e.name == "placeholder")
    );

    assert_eq!(
        dispatch_syscall(PLACEHOLDER_SYSCALL_NR, &SyscallArgs::default()),
        Err(Errno::ENOSYS)
    );
    assert_eq!(
        dispatch_syscall(
            PLACEHOLDER_SYSCALL_NR,
            &SyscallArgs {
                args: [42, 0, 0, 0, 0, 0]
            }
        ),
        Ok(42)
    );

    // Unregistered slots return ENOSYS cleanly.
    assert!(lookup_syscall(PLACEHOLDER_SYSCALL_NR - 1).is_none());
    assert_eq!(
        dispatch_syscall(PLACEHOLDER_SYSCALL_NR - 1, &SyscallArgs::default()),
        Err(Errno::ENOSYS)
    );
    assert_eq!(
        dispatch_syscall(usize::MAX, &SyscallArgs::default()),
        Err(Errno::ENOSYS)
    );
}

#[test]
fn duplicate_syscall_number_is_a_compile_error() {
    let tmp = TempDir::new("rvisor-dup-syscall");
    let src = tmp.0.join("dup.rs");
    let out = tmp.0.join("libdup.rlib");

    // Mirrors the exact const-table construction emitted by build.rs when two
    // files claim the same syscall number.
    fs::write(
        &src,
        r#"
#![forbid(unsafe_code)]
const MAX_SYSCALL_NR: usize = 512;
mod a { pub const SYSCALL_NR: usize = 172; }
mod b { pub const SYSCALL_NR: usize = 172; }
pub const TABLE: [Option<usize>; MAX_SYSCALL_NR] = {
    let mut table: [Option<usize>; MAX_SYSCALL_NR] = [None; MAX_SYSCALL_NR];
    {
        let nr = a::SYSCALL_NR;
        assert!(table[nr].is_none(), "duplicate syscall number registered by src/sys/a.rs");
        table[nr] = Some(nr);
    }
    {
        let nr = b::SYSCALL_NR;
        assert!(table[nr].is_none(), "duplicate syscall number registered by src/sys/b.rs");
        table[nr] = Some(nr);
    }
    table
};
"#,
    )
    .expect("write dup.rs");

    let output = Command::new("rustc")
        .arg("--crate-type=lib")
        .arg("--edition=2024")
        .arg(&src)
        .arg("-o")
        .arg(&out)
        .output()
        .expect("invoke rustc");

    assert!(
        !output.status.success(),
        "expected duplicate syscall numbers to fail compilation"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("duplicate syscall number registered by src/sys/b.rs"),
        "expected duplicate-number compile error, got:\n{stderr}"
    );
}
