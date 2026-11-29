//! Host device-cgroup confinement for broker processes.
//!
//! [`DeviceCgroup::create`] makes a fresh cgroup v2 directory and attaches a hand-assembled
//! `BPF_PROG_TYPE_CGROUP_DEVICE` program that allows only the listed character devices and
//! denies everything else (all block devices included). [`DeviceCgroup::confine`] makes a
//! `std::process::Command` join that cgroup in the child before `exec`. The kernel checks the
//! program on `open(2)` of a device node and on `mknod(2)`; descriptors a process already holds
//! are not re-checked.
//!
//! Confinement only holds while the confined process is unprivileged: a non-root uid without
//! `CAP_SYS_ADMIN`, `CAP_BPF` or `CAP_NET_ADMIN`. A root process can migrate itself out of the
//! cgroup or detach the program, so callers must drop to such a uid (`Command::uid` / `gid`)
//! and refuse to place GPUs otherwise.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

/// `mknod(2)` of the device node.
pub const ACCESS_MKNOD: u32 = 1;
/// `open(2)` for reading.
pub const ACCESS_READ: u32 = 2;
/// `open(2)` for writing.
pub const ACCESS_WRITE: u32 = 4;

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const CGROUP2_SUPER_MAGIC: i64 = 0x6367_7270;

const BPF_PROG_LOAD: libc::c_long = 5;
const BPF_PROG_ATTACH: libc::c_long = 8;
const BPF_PROG_QUERY: libc::c_long = 16;
const BPF_PROG_TYPE_CGROUP_DEVICE: u32 = 15;
const BPF_CGROUP_DEVICE: u32 = 6;
const BPF_F_ALLOW_OVERRIDE: u32 = 1;
const BPF_F_ALLOW_MULTI: u32 = 2;
/// `BPF_MAXINSNS`; also keeps every jump offset far inside `i16`.
const MAX_INSNS: usize = 4096;
const PROLOGUE_EPILOGUE_INSNS: usize = 9;
const BPF_DEVCG_DEV_CHAR: i32 = 2;

/// One allowed character device: `None` for `major` or `minor` matches any number.
/// `access` is a mask of `ACCESS_*`; a request is allowed only if every bit it asks for is set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceRule {
    pub major: Option<u32>,
    pub minor: Option<u32>,
    pub access: u32,
}

impl DeviceRule {
    /// Allows `access` on the character device `major:minor`.
    pub const fn char(major: u32, minor: u32, access: u32) -> Self {
        Self {
            major: Some(major),
            minor: Some(minor),
            access,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BpfInsn {
    pub code: u8,
    pub regs: u8,
    pub off: i16,
    pub imm: i32,
}

const fn insn(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> BpfInsn {
    BpfInsn {
        code,
        regs: (src << 4) | dst,
        off,
        imm,
    }
}

const LDX_W: u8 = 0x61;
const ALU32_AND_K: u8 = 0x54;
const ALU32_RSH_K: u8 = 0x74;
const ALU32_MOV_X: u8 = 0xbc;
const ALU64_MOV_K: u8 = 0xb7;
const JMP32_JNE_K: u8 = 0x56;
const JMP32_JSET_K: u8 = 0x46;
const EXIT: u8 = 0x95;

/// Assembles the allowlist program over `struct bpf_cgroup_dev_ctx { access_type, major, minor }`
/// where `access_type = (ACCESS_* << 16) | BPF_DEVCG_DEV_*`. Returns 1 to allow, 0 to deny.
pub(crate) fn device_filter(rules: &[DeviceRule]) -> io::Result<Vec<BpfInsn>> {
    let mut body = Vec::new();
    for rule in rules {
        let mut checks = Vec::new();
        let denied = !rule.access & (ACCESS_MKNOD | ACCESS_READ | ACCESS_WRITE);
        if denied != 0 {
            checks.push((JMP32_JSET_K, 3, denied as i32));
        }
        if let Some(major) = rule.major {
            checks.push((JMP32_JNE_K, 4, major as i32));
        }
        if let Some(minor) = rule.minor {
            checks.push((JMP32_JNE_K, 5, minor as i32));
        }
        let len = checks.len() + 2;
        for (i, (code, reg, imm)) in checks.into_iter().enumerate() {
            body.push(insn(code, reg, 0, (len - i - 1) as i16, imm));
        }
        body.push(insn(ALU64_MOV_K, 0, 0, 0, 1));
        body.push(insn(EXIT, 0, 0, 0, 0));
        if body.len() + PROLOGUE_EPILOGUE_INSNS > MAX_INSNS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} device rules exceed {MAX_INSNS} BPF instructions",
                    rules.len()
                ),
            ));
        }
    }
    let mut prog = vec![
        insn(LDX_W, 2, 1, 0, 0),
        insn(ALU32_MOV_X, 3, 2, 0, 0),
        insn(ALU32_RSH_K, 3, 0, 0, 16),
        insn(ALU32_AND_K, 2, 0, 0, 0xffff),
        insn(LDX_W, 4, 1, 4, 0),
        insn(LDX_W, 5, 1, 8, 0),
        insn(JMP32_JNE_K, 2, 0, body.len() as i16, BPF_DEVCG_DEV_CHAR),
    ];
    prog.extend(body);
    prog.push(insn(ALU64_MOV_K, 0, 0, 0, 0));
    prog.push(insn(EXIT, 0, 0, 0, 0));
    Ok(prog)
}

#[repr(C)]
struct ProgLoadAttr {
    prog_type: u32,
    insn_cnt: u32,
    insns: u64,
    license: u64,
    log_level: u32,
    log_size: u32,
    log_buf: u64,
    kern_version: u32,
    prog_flags: u32,
    prog_name: [u8; 16],
}

#[repr(C)]
struct ProgQueryAttr {
    target_fd: u32,
    attach_type: u32,
    query_flags: u32,
    attach_flags: u32,
    prog_ids: u64,
    prog_cnt: u32,
}

#[repr(C)]
struct ProgAttachAttr {
    target_fd: u32,
    attach_bpf_fd: u32,
    attach_type: u32,
    attach_flags: u32,
}

fn bpf<T>(cmd: libc::c_long, attr: &mut T) -> io::Result<libc::c_long> {
    // SAFETY: `attr` is a live, fully initialised `repr(C)` prefix of `union bpf_attr`
    // whose size is passed alongside; the kernel zero-extends the rest.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_bpf,
            cmd,
            attr as *mut T as *mut libc::c_void,
            std::mem::size_of::<T>() as libc::c_long,
        )
    };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

fn load_program(insns: &[BpfInsn]) -> io::Result<OwnedFd> {
    let license = c"Apache-2.0";
    let mut log = Vec::new();
    let mut first_err: Option<io::Error> = None;
    loop {
        let mut attr = ProgLoadAttr {
            prog_type: BPF_PROG_TYPE_CGROUP_DEVICE,
            insn_cnt: insns.len() as u32,
            insns: insns.as_ptr() as u64,
            license: license.as_ptr() as u64,
            log_level: u32::from(!log.is_empty()),
            log_size: log.len() as u32,
            log_buf: if log.is_empty() {
                0
            } else {
                log.as_mut_ptr() as u64
            },
            kern_version: 0,
            prog_flags: 0,
            prog_name: *b"rvisor_devcg\0\0\0\0",
        };
        let err = match bpf(BPF_PROG_LOAD, &mut attr) {
            // SAFETY: a successful `BPF_PROG_LOAD` returns a new descriptor owned by us.
            Ok(fd) => return Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) }),
            Err(err) => err,
        };
        let Some(first) = first_err else {
            if err.raw_os_error() == Some(libc::EPERM) {
                return Err(err);
            }
            first_err = Some(err);
            log = vec![0u8; 64 * 1024];
            continue;
        };
        let end = log.iter().position(|&b| b == 0).unwrap_or(log.len());
        let truncated = if err.raw_os_error() == Some(libc::ENOSPC) {
            " (log truncated)"
        } else {
            ""
        };
        return Err(io::Error::new(
            first.kind(),
            format!(
                "BPF_PROG_LOAD(cgroup device): {first}; verifier log{truncated}: {}",
                String::from_utf8_lossy(&log[..end])
            ),
        ));
    }
}

/// Refuses parents under an ancestor whose device program was attached with
/// `BPF_F_ALLOW_OVERRIDE`: ours would replace that policy instead of adding to it.
fn check_no_override_ancestor(parent: &Path) -> io::Result<()> {
    for dir in parent.ancestors() {
        if !is_cgroup2(dir).unwrap_or(false) {
            break;
        }
        let file = File::open(dir)?;
        let mut attr = ProgQueryAttr {
            target_fd: file.as_raw_fd() as u32,
            attach_type: BPF_CGROUP_DEVICE,
            query_flags: 0,
            attach_flags: 0,
            prog_ids: 0,
            prog_cnt: 0,
        };
        bpf(BPF_PROG_QUERY, &mut attr)?;
        if attr.prog_cnt > 0 && attr.attach_flags & BPF_F_ALLOW_OVERRIDE != 0 {
            return Err(io::Error::other(format!(
                "{} has a device program attached with BPF_F_ALLOW_OVERRIDE",
                dir.display()
            )));
        }
    }
    Ok(())
}

fn attach_program(cgroup: &File, prog: &OwnedFd, flags: u32) -> io::Result<()> {
    let mut attr = ProgAttachAttr {
        target_fd: cgroup.as_raw_fd() as u32,
        attach_bpf_fd: prog.as_raw_fd() as u32,
        attach_type: BPF_CGROUP_DEVICE,
        attach_flags: flags,
    };
    bpf(BPF_PROG_ATTACH, &mut attr).map(drop)
}

fn is_cgroup2(path: &Path) -> io::Result<bool> {
    let dir = File::open(path)?;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `dir` is an open descriptor and `st` is writable storage for `statfs`.
    if unsafe { libc::fstatfs(dir.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatfs` succeeded and initialised `st`.
    #[allow(clippy::unnecessary_cast)]
    Ok(unsafe { st.assume_init() }.f_type as i64 == CGROUP2_SUPER_MAGIC)
}

/// Returns the cgroup v2 directory of the calling process (`/sys/fs/cgroup/<path>`).
pub fn current_cgroup_dir() -> io::Result<PathBuf> {
    let text = fs::read_to_string("/proc/self/cgroup")?;
    let rel = text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no cgroup v2 hierarchy"))?;
    Ok(Path::new(CGROUP_ROOT).join(rel.trim_start_matches('/')))
}

/// A cgroup v2 directory this process created with a device allowlist attached.
///
/// Dropping it removes the directory (the kernel then frees the attached program); processes
/// still inside keep it busy, so reap them first or call [`DeviceCgroup::kill`].
#[derive(Debug)]
pub struct DeviceCgroup {
    path: PathBuf,
}

impl DeviceCgroup {
    /// Creates `parent/name` (failing if it exists) and attaches the allowlist `rules`.
    pub fn create(parent: &Path, name: &str, rules: &[DeviceRule]) -> io::Result<Self> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid cgroup name `{name}`"),
            ));
        }
        if !is_cgroup2(parent)? {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} is not on cgroup v2", parent.display()),
            ));
        }
        let insns = device_filter(rules)?;
        check_no_override_ancestor(parent)?;
        let path = parent.join(name);
        fs::create_dir(&path)?;
        let cgroup = Self { path };
        let dir = File::open(&cgroup.path)?;
        let prog = load_program(&insns)?;
        attach_program(&dir, &prog, BPF_F_ALLOW_MULTI)?;
        Ok(cgroup)
    }

    /// Takes ownership of a cgroup created earlier, for example by a previous worker process.
    pub fn adopt(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Releases ownership without removing the cgroup, so it can outlive this process.
    pub fn into_path(self) -> PathBuf {
        std::mem::take(&mut std::mem::ManuallyDrop::new(self).path)
    }

    /// Makes `cmd`'s child join this cgroup before `exec`. The child must also run as an
    /// unprivileged uid (see the module docs) or it can leave the cgroup.
    pub fn confine(&self, cmd: &mut Command) -> io::Result<()> {
        let procs = OpenOptions::new()
            .write(true)
            .open(self.path.join("cgroup.procs"))?;
        // SAFETY: the hook only calls `write(2)`, which is async-signal-safe, on a descriptor
        // the closure owns; it allocates nothing.
        unsafe {
            cmd.pre_exec(move || {
                let rc = libc::write(procs.as_raw_fd(), b"0".as_ptr().cast(), 1);
                if rc == 1 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });
        }
        Ok(())
    }

    /// Removes the cgroup, reporting failure (Drop does the same but ignores errors).
    pub fn remove(self) -> io::Result<()> {
        remove_dir_retrying(&std::mem::ManuallyDrop::new(self).path)
    }

    /// SIGKILLs every process in the cgroup (`cgroup.kill`).
    pub fn kill(&self) -> io::Result<()> {
        fs::write(self.path.join("cgroup.kill"), "1")
    }
}

impl Drop for DeviceCgroup {
    fn drop(&mut self) {
        let _ = remove_dir_retrying(&self.path);
    }
}

fn remove_dir_retrying(path: &Path) -> io::Result<()> {
    // Exited tasks can hold the cgroup busy for a moment after they are reaped.
    for _ in 0..200 {
        match fs::remove_dir(path) {
            Err(err) if err.raw_os_error() == Some(libc::EBUSY) => {
                thread::sleep(Duration::from_millis(5))
            }
            other => return other,
        }
    }
    fs::remove_dir(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEV_BLOCK: u32 = 1;
    const DEV_CHAR: u32 = 2;

    fn run(prog: &[BpfInsn], ctx: [u32; 3]) -> u64 {
        let mut r = [0u64; 11];
        let mut pc = 0usize;
        loop {
            let i = prog[pc];
            let (dst, src) = ((i.regs & 0xf) as usize, (i.regs >> 4) as usize);
            pc += 1;
            let jump = |taken: bool| if taken { i.off as isize } else { 0 };
            let mut skip = 0isize;
            match i.code {
                LDX_W => {
                    assert_eq!(src, 1);
                    r[dst] = u64::from(ctx[i.off as usize / 4]);
                }
                ALU32_MOV_X => r[dst] = r[src] & 0xffff_ffff,
                ALU32_RSH_K => r[dst] = (r[dst] as u32 >> i.imm) as u64,
                ALU32_AND_K => r[dst] = (r[dst] as u32 & i.imm as u32) as u64,
                ALU64_MOV_K => r[dst] = i.imm as i64 as u64,
                JMP32_JNE_K => skip = jump(r[dst] as u32 != i.imm as u32),
                JMP32_JSET_K => skip = jump(r[dst] as u32 & i.imm as u32 != 0),
                EXIT => return r[0],
                other => panic!("unexpected opcode {other:#x}"),
            }
            pc = pc.checked_add_signed(skip).unwrap();
        }
    }

    fn allowed(rules: &[DeviceRule], kind: u32, access: u32, major: u32, minor: u32) -> bool {
        run(
            &device_filter(rules).unwrap(),
            [(access << 16) | kind, major, minor],
        ) == 1
    }

    const RW: u32 = ACCESS_READ | ACCESS_WRITE;

    #[test]
    fn empty_allowlist_denies_everything() {
        assert!(!allowed(&[], DEV_CHAR, ACCESS_READ, 1, 3));
    }

    #[test]
    fn exact_rule_allows_only_its_device_and_bits() {
        let rules = [DeviceRule::char(1, 3, RW)];
        assert!(allowed(&rules, DEV_CHAR, ACCESS_READ, 1, 3));
        assert!(allowed(&rules, DEV_CHAR, RW, 1, 3));
        assert!(!allowed(&rules, DEV_CHAR, ACCESS_MKNOD, 1, 3));
        assert!(!allowed(&rules, DEV_CHAR, ACCESS_READ, 1, 5));
        assert!(!allowed(&rules, DEV_CHAR, ACCESS_READ, 2, 3));
        assert!(!allowed(&rules, DEV_BLOCK, ACCESS_READ, 1, 3));
    }

    #[test]
    fn access_bits_must_all_be_granted() {
        let rules = [DeviceRule::char(1, 5, ACCESS_READ)];
        assert!(allowed(&rules, DEV_CHAR, ACCESS_READ, 1, 5));
        assert!(!allowed(&rules, DEV_CHAR, ACCESS_WRITE, 1, 5));
        assert!(!allowed(&rules, DEV_CHAR, RW, 1, 5));
    }

    #[test]
    fn wildcards_match_any_number() {
        let any_major = [DeviceRule {
            major: None,
            minor: Some(3),
            access: RW,
        }];
        assert!(allowed(&any_major, DEV_CHAR, RW, 1, 3));
        assert!(allowed(&any_major, DEV_CHAR, RW, 195, 3));
        assert!(!allowed(&any_major, DEV_CHAR, RW, 1, 5));
        let any_minor = [DeviceRule {
            major: Some(195),
            minor: None,
            access: ACCESS_MKNOD | RW,
        }];
        assert!(allowed(&any_minor, DEV_CHAR, ACCESS_MKNOD, 195, 255));
        assert!(!allowed(&any_minor, DEV_CHAR, ACCESS_READ, 1, 255));
    }

    #[test]
    fn later_rules_are_reached_and_high_numbers_compare_unsigned() {
        let rules = [
            DeviceRule::char(1, 3, ACCESS_READ),
            DeviceRule::char(10, 258, RW),
            DeviceRule::char(0xffff_fff0, 0x8000_0000, RW),
        ];
        assert!(allowed(&rules, DEV_CHAR, RW, 10, 258));
        assert!(allowed(&rules, DEV_CHAR, RW, 0xffff_fff0, 0x8000_0000));
        assert!(!allowed(&rules, DEV_CHAR, RW, 0xffff_fff0, 0));
        assert!(!allowed(&rules, DEV_CHAR, ACCESS_WRITE, 1, 3));
    }

    #[test]
    fn rejects_bad_names() {
        for name in ["", ".", "..", "a/b"] {
            let err = DeviceCgroup::create(Path::new(CGROUP_ROOT), name, &[]).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn too_many_rules_is_invalid_input_not_a_wrapped_jump() {
        let rules = vec![DeviceRule::char(1, 3, ACCESS_READ); 13108];
        let err = device_filter(&rules).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let fits = vec![DeviceRule::char(1, 3, ACCESS_READ); 800];
        assert!(device_filter(&fits).unwrap().len() <= MAX_INSNS);
    }

    #[test]
    fn refuses_parent_under_allow_override_ancestor() {
        let require = std::env::var_os("RVISOR_DEVCG_REQUIRE").is_some_and(|v| v == "1");
        let outer = current_cgroup_dir()
            .unwrap()
            .join(format!("rvisor-devcg-override-{}", std::process::id()));
        if let Err(err) = fs::create_dir(&outer) {
            assert!(
                !require,
                "RVISOR_DEVCG_REQUIRE=1 but cannot create cgroup: {err}"
            );
            eprintln!("skipping: needs root ({err})");
            return;
        }
        let outer = DeviceCgroup::adopt(outer);
        let dir = File::open(outer.path()).unwrap();
        let prog = load_program(&device_filter(&[]).unwrap()).unwrap();
        attach_program(&dir, &prog, BPF_F_ALLOW_OVERRIDE).unwrap();
        let err = DeviceCgroup::create(outer.path(), "inner", &[]).unwrap_err();
        assert!(err.to_string().contains("BPF_F_ALLOW_OVERRIDE"), "{err}");
        assert!(!outer.path().join("inner").exists());
    }
}
