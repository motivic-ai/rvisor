//! Cold-boot `ColdBootSpec` and ELF executable resolution.
//!
//! Seamlessly supports:
//! - Raw static ELF64 `BlobClass::Data` blobs referenced by `ColdBootSpec::image`
//!   (Gate G1 fast path).
//! - Full `RVIM` `IndexKind::ImageIndex` images referenced by `ColdBootSpec::image`
//!   via `rvisor_image::ImageReader`, resolving `argv[0]` / image `entrypoint` + `cmd`
//!   and merging image + spec environment variables.
//! - Direct local static ELF files for `--run <elf-path> [-- <guest-args...>]`.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use rvisor_blob::{BlobClass, BlobId, BlobStore, ColdBootOptions, VolumeMountSpec};
use rvisor_image::{ImageError, ImageInodeId, ImageReader, InodeKind};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{FdTable, OpenFlags, Vfs};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::NGROUPS_MAX;

use crate::error::WardenError;
use crate::rootfs::RvimExtentImageSource;

const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const DEFAULT_ARGV0: &[u8] = b"/init";

/// Resolved executable image bytes and process startup vectors ready for `load_static_elf64`.
#[derive(Clone, Debug)]
pub struct ResolvedColdBoot {
    /// Raw static ELF64 binary bytes; empty means "load `execfn` from the sandbox root".
    pub elf_bytes: Vec<u8>,
    /// Guest `argv` entries (never empty).
    pub argv: Vec<Vec<u8>>,
    /// Guest `envp` entries (`KEY=VALUE`).
    pub envp: Vec<Vec<u8>>,
    /// Path emitted as `AT_EXECFN`.
    pub execfn: Vec<u8>,
    /// `RVIM` image served as the guest's `/` (overrides the launch's `RootSource`).
    pub rootfs: Option<Arc<RvimExtentImageSource>>,
    /// Whether the sandbox console should be backed by a guest PTY (`ColdBootSpec::tty`).
    pub tty: bool,
}

/// The [`ColdBootOptions`] this warden applies; every other option that is set is refused.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SpecOptions {
    /// Working directory of the entry program, replacing the image's.
    pub cwd: Option<String>,
    /// Guest user specification (`<uid|user>[:<gid|group>]`), overriding the image's `USER`.
    pub user: Option<String>,
    /// Export the root as a new image when the guest exits with status 0.
    pub export_root: bool,
    /// Shared volumes to mount over the sandbox's pager session.
    pub volume_mounts: Vec<VolumeMountSpec>,
}

/// Resolved Linux credentials from a Dockerfile `USER` specification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedGuestUser {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
}

const MAX_PASSWD_GROUP_BYTES: usize = 1024 * 1024;

/// Resolve a Dockerfile `USER` specification (`<uid|user>[:<gid|group>]`) against
/// `/etc/passwd` and `/etc/group` in the mounted guest `vfs`.
pub fn resolve_guest_user(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs_ctx: Handle<FsContext>,
    user_spec: &str,
) -> Result<ResolvedGuestUser, WardenError> {
    let passwd = read_vfs_text_file(vfs, thread, fs_ctx, b"/etc/passwd")?;
    let group = read_vfs_text_file(vfs, thread, fs_ctx, b"/etc/group")?;
    resolve_guest_user_from_files(user_spec, passwd.as_deref(), group.as_deref())
}

fn read_vfs_text_file(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs_ctx: Handle<FsContext>,
    path: &[u8],
) -> Result<Option<String>, WardenError> {
    let fds = FdTable::new(4);
    let fd = match vfs.open(thread, fs_ctx, &fds, path, OpenFlags::RDONLY, 0) {
        Ok(fd) => fd,
        Err(Errno::ENOENT | Errno::ENOTDIR) => return Ok(None),
        Err(err) => {
            return Err(WardenError::ImageResolve(format!(
                "cannot open `{}` to resolve user: {err:?}",
                String::from_utf8_lossy(path)
            )));
        }
    };
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let res = loop {
        match vfs.read(thread, &fds, fd, &mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                if data.len().saturating_add(n) > MAX_PASSWD_GROUP_BYTES {
                    break Err(WardenError::ImageResolve(format!(
                        "`{}` exceeds {} byte limit",
                        String::from_utf8_lossy(path),
                        MAX_PASSWD_GROUP_BYTES
                    )));
                }
                data.extend_from_slice(&buf[..n]);
            }
            Err(err) => {
                break Err(WardenError::ImageResolve(format!(
                    "cannot read `{}` to resolve user: {err:?}",
                    String::from_utf8_lossy(path)
                )));
            }
        }
    };
    let _ = vfs.close(thread, &fds, fd);
    res?;
    Ok(Some(String::from_utf8_lossy(&data).into_owned()))
}

/// Pure Dockerfile `USER` parser and resolver against optional `/etc/passwd` and
/// `/etc/group` contents.
pub fn resolve_guest_user_from_files(
    user_spec: &str,
    passwd: Option<&str>,
    group: Option<&str>,
) -> Result<ResolvedGuestUser, WardenError> {
    if user_spec.is_empty() || user_spec.contains('\0') || user_spec.trim().is_empty() {
        return Err(WardenError::ImageResolve(
            "invalid user specification: empty or NUL byte".into(),
        ));
    }
    let (user_part, group_part) = match user_spec.split_once(':') {
        Some((u, g)) => {
            if u.is_empty() || g.is_empty() || g.contains(':') {
                return Err(WardenError::ImageResolve(format!(
                    "invalid user specification `{user_spec}`"
                )));
            }
            (u, Some(g))
        }
        None => (user_spec, None),
    };

    let parse_numeric = |s: &str, label: &str| -> Result<Option<u32>, WardenError> {
        if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
            let id = s.parse::<u32>().map_err(|_| {
                WardenError::ImageResolve(format!("numeric {label} `{s}` out of range"))
            })?;
            if id == u32::MAX {
                return Err(WardenError::ImageResolve(format!(
                    "numeric {label} `{s}` is reserved (u32::MAX)"
                )));
            }
            Ok(Some(id))
        } else {
            Ok(None)
        }
    };

    let (uid, passwd_gid, matched_username) = match parse_numeric(user_part, "uid")? {
        Some(uid) => {
            if group_part.is_none() {
                if let Some((name, gid)) = passwd.and_then(|p| find_passwd_by_uid(p, uid)) {
                    (uid, gid, Some(name))
                } else {
                    (uid, 0, None)
                }
            } else {
                (uid, 0, None)
            }
        }
        None => {
            let passwd_text = passwd.ok_or_else(|| {
                WardenError::ImageResolve(format!(
                    "cannot resolve username `{user_part}`: /etc/passwd is absent"
                ))
            })?;
            let (uid, gid) = find_passwd_by_name(passwd_text, user_part).ok_or_else(|| {
                WardenError::ImageResolve(format!("unknown username `{user_part}` in /etc/passwd"))
            })?;
            (uid, gid, Some(user_part))
        }
    };

    let (gid, groups) = match group_part {
        Some(g) => {
            let gid = match parse_numeric(g, "gid")? {
                Some(gid) => gid,
                None => {
                    let group_text = group.ok_or_else(|| {
                        WardenError::ImageResolve(format!(
                            "cannot resolve group `{g}`: /etc/group is absent"
                        ))
                    })?;
                    find_group_by_name(group_text, g).ok_or_else(|| {
                        WardenError::ImageResolve(format!("unknown group `{g}` in /etc/group"))
                    })?
                }
            };
            // Per Docker/OCI spec, an explicit `:group` clears supplementary groups.
            (gid, Vec::new())
        }
        None => {
            let groups = match (matched_username, group) {
                (Some(name), Some(group_text)) => collect_supplementary_groups(group_text, name),
                _ => Vec::new(),
            };
            (passwd_gid, groups)
        }
    };

    Ok(ResolvedGuestUser { uid, gid, groups })
}

fn iter_colon_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
}

fn parse_valid_id(field: &str) -> Option<u32> {
    if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id = field.parse::<u32>().ok()?;
    (id != u32::MAX).then_some(id)
}

fn find_passwd_by_name(passwd: &str, username: &str) -> Option<(u32, u32)> {
    for line in iter_colon_lines(passwd) {
        let mut fields = line.split(':');
        let Some(name) = fields.next() else {
            continue;
        };
        let Some(_pw) = fields.next() else {
            continue;
        };
        let Some(uid_str) = fields.next() else {
            continue;
        };
        let Some(gid_str) = fields.next() else {
            continue;
        };
        if name == username {
            let uid = parse_valid_id(uid_str)?;
            let gid = parse_valid_id(gid_str)?;
            return Some((uid, gid));
        }
    }
    None
}

fn find_passwd_by_uid(passwd: &str, target_uid: u32) -> Option<(&str, u32)> {
    for line in iter_colon_lines(passwd) {
        let mut fields = line.split(':');
        let Some(name) = fields.next() else {
            continue;
        };
        let Some(_pw) = fields.next() else {
            continue;
        };
        let Some(uid_str) = fields.next() else {
            continue;
        };
        let Some(gid_str) = fields.next() else {
            continue;
        };
        if let Some(uid) = parse_valid_id(uid_str)
            && uid == target_uid
            && let Some(gid) = parse_valid_id(gid_str)
        {
            return Some((name, gid));
        }
    }
    None
}

fn find_group_by_name(group: &str, groupname: &str) -> Option<u32> {
    for line in iter_colon_lines(group) {
        let mut fields = line.split(':');
        let Some(name) = fields.next() else {
            continue;
        };
        let Some(_pw) = fields.next() else {
            continue;
        };
        let Some(gid_str) = fields.next() else {
            continue;
        };
        if name == groupname {
            return parse_valid_id(gid_str);
        }
    }
    None
}

fn collect_supplementary_groups(group: &str, username: &str) -> Vec<u32> {
    let mut gids = Vec::new();
    for line in iter_colon_lines(group) {
        let mut fields = line.split(':');
        let Some(_name) = fields.next() else {
            continue;
        };
        let Some(_pw) = fields.next() else {
            continue;
        };
        let Some(gid_str) = fields.next() else {
            continue;
        };
        let Some(members) = fields.next() else {
            continue;
        };
        if let Some(gid) = parse_valid_id(gid_str)
            && members.split(',').any(|m| m == username)
        {
            gids.push(gid);
        }
    }
    gids.sort_unstable();
    gids.dedup();
    if gids.len() > NGROUPS_MAX {
        gids.truncate(NGROUPS_MAX);
    }
    gids
}

/// Load and hash-verify `spec_blob` from `store`, resolve `spec.image` (supporting both
/// raw ELF `BlobClass::Data` and `IndexKind::ImageIndex` `RVIM` images), and return the
/// executable ELF bytes, `argv`, `envp`, and `execfn`, with the options the launch applies.
pub fn resolve_cold_boot_from_store(
    store: &Arc<dyn BlobStore>,
    spec_blob: &BlobId,
    net_policy_enforced: bool,
) -> Result<(ResolvedColdBoot, SpecOptions), WardenError> {
    let spec = store.get_cold_boot_spec(spec_blob)?;
    let ColdBootOptions {
        cwd,
        user,
        export_root,
        net_policy,
        volume_mounts,
    } = spec.options;
    let refused: Vec<&str> = [(!net_policy_enforced && net_policy.is_some(), "net_policy")]
        .into_iter()
        .filter_map(|(set, name)| set.then_some(name))
        .collect();
    if !refused.is_empty() {
        return Err(WardenError::ImageResolve(format!(
            "cold-boot spec sets options this warden cannot apply: {}",
            refused.join(", ")
        )));
    }
    crate::volume::validate_volume_mount_specs(&volume_mounts).map_err(|msg| {
        WardenError::ImageResolve(format!("cold-boot spec has invalid volume_mounts: {msg}"))
    })?;

    let boot = match spec.image.tag.class() {
        BlobClass::Data => {
            let elf_bytes = store.get_verified(&spec.image)?;
            if elf_bytes.is_empty() {
                return Err(WardenError::ImageResolve(
                    "cold-boot image data blob is empty".into(),
                ));
            }
            let argv: Vec<Vec<u8>> = if spec.argv.is_empty() {
                vec![DEFAULT_ARGV0.to_vec()]
            } else {
                spec.argv.iter().map(|s| s.as_bytes().to_vec()).collect()
            };
            let envp: Vec<Vec<u8>> = spec.env.iter().map(|s| s.as_bytes().to_vec()).collect();
            let execfn = argv[0].clone();
            ResolvedColdBoot {
                elf_bytes,
                argv,
                envp,
                execfn,
                rootfs: None,
                tty: spec.tty,
            }
        }
        BlobClass::Index => {
            let mut resolved = resolve_image_boot_with_cwd(
                store,
                &spec.image,
                spec.argv,
                &spec.env,
                cwd.as_deref(),
            )?;
            resolved.tty = spec.tty;
            resolved
        }
    };
    let effective_user = user.or_else(|| {
        boot.rootfs
            .as_ref()
            .map(|r| r.reader().config().user.clone())
            .filter(|u| !u.is_empty())
    });
    Ok((
        boot,
        SpecOptions {
            cwd,
            user: effective_user,
            export_root,
            volume_mounts,
        },
    ))
}

/// Resolve the entry program of `RVIM` image `image_id` (`argv`, or the image `entrypoint` +
/// `cmd` when `argv` is empty) and keep the image to serve as the guest's `/`. The ELF is
/// loaded from that root at launch (empty `elf_bytes`).
pub fn resolve_image_boot(
    store: &Arc<dyn BlobStore>,
    image_id: &BlobId,
    argv: Vec<String>,
    env: &[String],
) -> Result<ResolvedColdBoot, WardenError> {
    resolve_image_boot_with_cwd(store, image_id, argv, env, None)
}

/// Like [`resolve_image_boot`], overriding the image config's `working_dir` for relative lookup.
pub fn resolve_image_boot_with_cwd(
    store: &Arc<dyn BlobStore>,
    image_id: &BlobId,
    argv: Vec<String>,
    env: &[String],
    cwd: Option<&str>,
) -> Result<ResolvedColdBoot, WardenError> {
    let source = RvimExtentImageSource::load(Arc::clone(store), image_id)?;
    let reader = source.reader();
    let cfg = reader.config();
    let merged_env = merge_env(&cfg.env, env);
    let working_dir = cwd.unwrap_or(&cfg.working_dir);

    let effective_argv: Vec<String> = if !argv.is_empty() {
        argv
    } else {
        let mut combined = Vec::with_capacity(cfg.entrypoint.len() + cfg.cmd.len());
        combined.extend(cfg.entrypoint.iter().cloned());
        combined.extend(cfg.cmd.iter().cloned());
        combined
    };

    let Some(prog) = effective_argv.first() else {
        return Err(WardenError::ImageResolve(
            "image defines no entrypoint or cmd and spec.argv is empty".into(),
        ));
    };

    let (_, resolved_path) = resolve_executable_in_image(reader, prog, working_dir, &merged_env)?;
    let argv = effective_argv.into_iter().map(String::into_bytes).collect();
    let envp = merged_env.into_iter().map(String::into_bytes).collect();
    Ok(ResolvedColdBoot {
        elf_bytes: Vec::new(),
        argv,
        envp,
        execfn: resolved_path.into_bytes(),
        rootfs: Some(Arc::new(source)),
        tty: false,
    })
}

/// Boot vectors for `--rootfs <dir> --run <guest-path>`: the ELF is loaded from the
/// sandbox root at launch (empty `elf_bytes`, see `SandboxFs::prepare_boot`).
pub fn resolve_rootfs_elf(guest_path: &Path, guest_args: &[OsString]) -> ResolvedColdBoot {
    let mut boot = direct_vectors(guest_path, guest_args);
    if boot.execfn.first() != Some(&b'/') {
        boot.execfn.insert(0, b'/');
    }
    boot
}

/// Load a static ELF binary directly from the host filesystem for `--run <elf-path>`.
pub fn resolve_direct_elf(
    elf_path: &Path,
    guest_args: &[OsString],
) -> Result<ResolvedColdBoot, WardenError> {
    let elf_bytes = fs::read(elf_path).map_err(|source| WardenError::Io {
        context: "failed to read ELF binary",
        source,
    })?;
    if elf_bytes.is_empty() {
        return Err(WardenError::ImageResolve(format!(
            "ELF binary `{}` is empty",
            elf_path.display()
        )));
    }

    Ok(ResolvedColdBoot {
        elf_bytes,
        ..direct_vectors(elf_path, guest_args)
    })
}

fn direct_vectors(elf_path: &Path, guest_args: &[OsString]) -> ResolvedColdBoot {
    let argv0 = os_str_to_bytes(elf_path.as_os_str());
    let mut argv = Vec::with_capacity(1 + guest_args.len());
    argv.push(argv0.clone());
    for arg in guest_args {
        argv.push(os_str_to_bytes(arg.as_os_str()));
    }

    let mut envp = Vec::new();
    for (k, v) in std::env::vars_os() {
        let kb = os_str_to_bytes(k.as_os_str());
        let vb = os_str_to_bytes(v.as_os_str());
        if kb.contains(&0) || vb.contains(&0) {
            continue;
        }
        let mut entry = Vec::with_capacity(kb.len() + 1 + vb.len());
        entry.extend_from_slice(&kb);
        entry.push(b'=');
        entry.extend_from_slice(&vb);
        envp.push(entry);
    }

    ResolvedColdBoot {
        elf_bytes: Vec::new(),
        argv,
        envp,
        execfn: argv0,
        rootfs: None,
        tty: false,
    }
}

fn resolve_executable_in_image(
    reader: &ImageReader,
    prog: &str,
    working_dir: &str,
    env: &[String],
) -> Result<(ImageInodeId, String), WardenError> {
    if prog.is_empty() {
        return Err(WardenError::ImageResolve(
            "executable argv[0] must not be empty".into(),
        ));
    }

    let cwd = if working_dir.is_empty() {
        "/"
    } else {
        working_dir
    };

    if prog.starts_with('/') {
        return resolve_regular_path(reader, prog);
    }

    if prog.contains('/') {
        let joined = join_posix_path(cwd, prog);
        return resolve_regular_path(reader, &joined);
    }

    // Bare binary name: search PATH from merged environment, then `/<prog>`.
    let path_env = env
        .iter()
        .rev()
        .find_map(|entry| entry.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH);

    for raw_dir in path_env.split(':') {
        let dir = if raw_dir.is_empty() || raw_dir == "." {
            cwd.to_owned()
        } else if raw_dir.starts_with('/') {
            raw_dir.to_owned()
        } else {
            join_posix_path(cwd, raw_dir)
        };
        let candidate = join_posix_path(&dir, prog);
        match reader.resolve_path_follow(&candidate, true) {
            Ok(Some(ino)) if reader.getattr(ino)?.kind == InodeKind::Regular => {
                return Ok((ino, candidate));
            }
            Ok(_) | Err(ImageError::NotADirectory(_) | ImageError::SymlinkLoop) => continue,
            Err(err) => return Err(err.into()),
        }
    }

    let root_candidate = format!("/{prog}");
    match reader.resolve_path_follow(&root_candidate, true) {
        Ok(Some(ino)) if reader.getattr(ino)?.kind == InodeKind::Regular => {
            return Ok((ino, root_candidate));
        }
        Ok(_) | Err(ImageError::NotADirectory(_) | ImageError::SymlinkLoop) => {}
        Err(err) => return Err(err.into()),
    }

    Err(WardenError::ImageResolve(format!(
        "executable `{prog}` not found in image (PATH={path_env})"
    )))
}

fn resolve_regular_path(
    reader: &ImageReader,
    path: &str,
) -> Result<(ImageInodeId, String), WardenError> {
    let Some(ino) = reader.resolve_path_follow(path, true)? else {
        return Err(WardenError::ImageResolve(format!(
            "executable path `{path}` not found in image"
        )));
    };
    let attr = reader.getattr(ino)?;
    if attr.kind != InodeKind::Regular {
        return Err(WardenError::ImageResolve(format!(
            "executable path `{path}` in image is {:?}, expected Regular file",
            attr.kind
        )));
    }
    Ok((ino, path.to_owned()))
}

fn join_posix_path(base: &str, rel: &str) -> String {
    let base_trimmed = base.trim_end_matches('/');
    if base_trimmed.is_empty() {
        format!("/{rel}")
    } else if base_trimmed.starts_with('/') {
        format!("{base_trimmed}/{rel}")
    } else {
        format!("/{base_trimmed}/{rel}")
    }
}

/// Merge base image environment variables with overriding `ColdBootSpec` variables.
fn merge_env(base: &[String], overrides: &[String]) -> Vec<String> {
    let mut merged: Vec<String> = base.to_vec();
    for entry in overrides {
        if let Some((key, _)) = entry.split_once('=') {
            let prefix = format!("{key}=");
            merged.retain(|item| !item.starts_with(&prefix));
        }
        merged.push(entry.clone());
    }
    merged
}

#[cfg(unix)]
fn os_str_to_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    s.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_str_to_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    s.to_string_lossy().into_owned().into_bytes()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rvisor_blob::{ColdBootOptions, ColdBootSpec, LocalDirStore, VolumeMountSpec};
    use rvisor_image::{ImageConfig, IngestOptions, ingest_single_binary};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rvisor-warden-img-{label}-{}-{n}",
                std::process::id()
            ));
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
    fn resolves_raw_elf_data_blob_spec() {
        let tmp = TempDir::new("raw");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

        let elf_payload = b"\x7fELF-raw-payload";
        let (elf_id, _) = store.put_data(elf_payload).unwrap();
        let spec = ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/spinloop".into(), "--flag".into()],
            env: vec!["A=1".into()],
            tty: true,
            options: Default::default(),
        };
        let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();

        let (resolved, _) = resolve_cold_boot_from_store(&store, &spec_id, false).unwrap();
        assert_eq!(resolved.elf_bytes, elf_payload);
        assert_eq!(
            resolved.argv,
            vec![b"/bin/spinloop".to_vec(), b"--flag".to_vec()]
        );
        assert_eq!(resolved.envp, vec![b"A=1".to_vec()]);
        assert_eq!(resolved.execfn, b"/bin/spinloop".to_vec());
        assert!(resolved.tty);
    }

    #[test]
    fn refuses_a_spec_that_sets_options() {
        let tmp = TempDir::new("options");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

        let (elf_id, _) = store.put_data(b"\x7fELF-raw-payload").unwrap();
        let spec = ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/spinloop".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                cwd: Some("/work".into()),
                user: Some("1000".into()),
                net_policy: Some(vec![1]),
                volume_mounts: vec![VolumeMountSpec {
                    volume_id: 7,
                    path: "/data".into(),
                    read_only: false,
                }],
                ..Default::default()
            },
        };
        let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();

        let Err(WardenError::ImageResolve(message)) =
            resolve_cold_boot_from_store(&store, &spec_id, false)
        else {
            panic!("a spec with options must be refused");
        };
        assert!(message.ends_with("cannot apply: net_policy"), "{message}");
    }

    #[test]
    fn refuses_net_policy_unless_enforced() {
        let tmp = TempDir::new("net-policy");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

        let (elf_id, _) = store.put_data(b"\x7fELF-raw-payload").unwrap();
        let spec = ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/spinloop".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                net_policy: Some(vec![1, 2, 3]),
                ..Default::default()
            },
        };
        let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();

        let Err(WardenError::ImageResolve(message)) =
            resolve_cold_boot_from_store(&store, &spec_id, false)
        else {
            panic!("net_policy must be refused without --net-policy-enforced");
        };
        assert!(message.ends_with("cannot apply: net_policy"), "{message}");

        let (resolved, _) = resolve_cold_boot_from_store(&store, &spec_id, true)
            .expect("net_policy must resolve when --net-policy-enforced is set");
        assert_eq!(resolved.argv, vec![b"/bin/spinloop".to_vec()]);
    }

    #[test]
    fn accepts_and_validates_spec_volume_mounts() {
        let tmp = TempDir::new("vol-mounts");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

        let (elf_id, _) = store.put_data(b"\x7fELF-raw-payload").unwrap();
        let mounts = vec![
            VolumeMountSpec {
                volume_id: 7,
                path: "/mnt/rw".into(),
                read_only: false,
            },
            VolumeMountSpec {
                volume_id: 8,
                path: "/mnt/ro".into(),
                read_only: true,
            },
        ];
        let spec = ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/spinloop".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                volume_mounts: mounts.clone(),
                ..Default::default()
            },
        };
        let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();
        let (_, options) = resolve_cold_boot_from_store(&store, &spec_id, false).unwrap();
        assert_eq!(options.volume_mounts, mounts);

        let invalid_cases: [(&str, Vec<VolumeMountSpec>, &str); 9] = [
            (
                "root",
                vec![VolumeMountSpec {
                    volume_id: 1,
                    path: "/".into(),
                    read_only: false,
                }],
                "must not be `/`",
            ),
            (
                "trailing-slash",
                vec![VolumeMountSpec {
                    volume_id: 1,
                    path: "/mnt/data/".into(),
                    read_only: false,
                }],
                "trailing `/`",
            ),
            (
                "double-slash",
                vec![VolumeMountSpec {
                    volume_id: 1,
                    path: "/mnt//data".into(),
                    read_only: false,
                }],
                "normalized",
            ),
            (
                "dot-segment",
                vec![VolumeMountSpec {
                    volume_id: 1,
                    path: "/mnt/./data".into(),
                    read_only: false,
                }],
                "normalized",
            ),
            (
                "dotdot-segment",
                vec![VolumeMountSpec {
                    volume_id: 1,
                    path: "/mnt/../data".into(),
                    read_only: false,
                }],
                "normalized",
            ),
            (
                "reserved-proc",
                vec![VolumeMountSpec {
                    volume_id: 1,
                    path: "/proc/foo".into(),
                    read_only: false,
                }],
                "reserved path `/proc`",
            ),
            (
                "reserved-run-rvisor",
                vec![VolumeMountSpec {
                    volume_id: 1,
                    path: "/run/rvisor/x".into(),
                    read_only: false,
                }],
                "reserved path `/run/rvisor`",
            ),
            (
                "overlap-parent-child",
                vec![
                    VolumeMountSpec {
                        volume_id: 1,
                        path: "/mnt/a".into(),
                        read_only: false,
                    },
                    VolumeMountSpec {
                        volume_id: 2,
                        path: "/mnt/a/b".into(),
                        read_only: false,
                    },
                ],
                "overlapping",
            ),
            (
                "overlap-child-parent",
                vec![
                    VolumeMountSpec {
                        volume_id: 1,
                        path: "/mnt/a/b".into(),
                        read_only: false,
                    },
                    VolumeMountSpec {
                        volume_id: 2,
                        path: "/mnt/a".into(),
                        read_only: false,
                    },
                ],
                "overlapping",
            ),
        ];

        for (label, bad_mounts, expected_substr) in invalid_cases {
            let bad_spec = ColdBootSpec {
                image: elf_id,
                argv: vec!["/bin/spinloop".into()],
                env: Vec::new(),
                tty: false,
                options: ColdBootOptions {
                    volume_mounts: bad_mounts,
                    ..Default::default()
                },
            };
            let (bad_id, _) = store.put_cold_boot_spec(&bad_spec).unwrap();
            let Err(WardenError::ImageResolve(msg)) =
                resolve_cold_boot_from_store(&store, &bad_id, false)
            else {
                panic!("case {label}: expected ImageResolve error");
            };
            assert!(
                msg.contains(expected_substr),
                "case {label}: expected {expected_substr:?} in {msg:?}"
            );
        }
    }

    #[test]
    fn resolves_rvim_image_index_entrypoint_and_path_lookup() {
        let tmp = TempDir::new("rvim");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

        let elf_payload = b"\x7fELF-rvim-payload";
        let cfg = ImageConfig {
            entrypoint: vec!["/usr/bin/app".into()],
            cmd: vec!["--default".into()],
            env: vec!["PATH=/usr/bin:/bin".into(), "FOO=from_image".into()],
            working_dir: "/".into(),
            user: "0:0".into(),
        };
        let ingested = ingest_single_binary(
            store.as_ref(),
            "/usr/bin/app",
            elf_payload,
            cfg,
            &IngestOptions::default(),
        )
        .unwrap();

        // 1. Empty spec.argv uses image entrypoint + cmd and merges env overrides.
        let spec_default = ColdBootSpec {
            image: ingested.image_id,
            argv: vec![],
            env: vec!["FOO=from_spec".into(), "BAR=2".into()],
            tty: true,
            options: Default::default(),
        };
        let (spec_default_id, _) = store.put_cold_boot_spec(&spec_default).unwrap();
        let (resolved_default, _) =
            resolve_cold_boot_from_store(&store, &spec_default_id, false).unwrap();
        assert!(resolved_default.elf_bytes.is_empty());
        assert!(resolved_default.rootfs.is_some());
        assert!(resolved_default.tty);
        assert_eq!(
            resolved_default.argv,
            vec![b"/usr/bin/app".to_vec(), b"--default".to_vec()]
        );
        assert_eq!(
            resolved_default.envp,
            vec![
                b"PATH=/usr/bin:/bin".to_vec(),
                b"FOO=from_spec".to_vec(),
                b"BAR=2".to_vec()
            ]
        );
        assert_eq!(resolved_default.execfn, b"/usr/bin/app".to_vec());

        // 2. Bare binary name in spec.argv resolves via PATH inside the image.
        let spec_bare = ColdBootSpec {
            image: ingested.image_id,
            argv: vec!["app".into(), "arg1".into()],
            env: vec![],
            tty: false,
            options: Default::default(),
        };
        let (spec_bare_id, _) = store.put_cold_boot_spec(&spec_bare).unwrap();
        let (resolved_bare, _) =
            resolve_cold_boot_from_store(&store, &spec_bare_id, false).unwrap();
        assert!(resolved_bare.rootfs.is_some());
        assert_eq!(resolved_bare.argv, vec![b"app".to_vec(), b"arg1".to_vec()]);
        assert_eq!(resolved_bare.execfn, b"/usr/bin/app".to_vec());

        // 2b. `cwd` and `export_root` are applied: a relative argv[0] resolves against `cwd`.
        let spec_cwd = |cwd: Option<&str>| ColdBootSpec {
            image: ingested.image_id,
            argv: vec!["./app".into()],
            env: vec![],
            tty: false,
            options: ColdBootOptions {
                cwd: cwd.map(str::to_owned),
                export_root: true,
                ..Default::default()
            },
        };
        let (spec_cwd_id, _) = store
            .put_cold_boot_spec(&spec_cwd(Some("/usr/bin")))
            .unwrap();
        let (resolved_cwd, options) =
            resolve_cold_boot_from_store(&store, &spec_cwd_id, false).unwrap();
        assert!(resolved_cwd.execfn.ends_with(b"app"));
        assert_eq!(
            options,
            SpecOptions {
                cwd: Some("/usr/bin".into()),
                user: Some("0:0".into()),
                export_root: true,
                volume_mounts: Vec::new(),
            }
        );
        let (spec_no_cwd_id, _) = store.put_cold_boot_spec(&spec_cwd(None)).unwrap();
        assert!(resolve_cold_boot_from_store(&store, &spec_no_cwd_id, false).is_err());

        // 3. Nonexistent path inside image returns ImageResolve error.
        let spec_missing = ColdBootSpec {
            image: ingested.image_id,
            argv: vec!["/bin/does-not-exist".into()],
            env: vec![],
            tty: false,
            options: Default::default(),
        };
        let (spec_missing_id, _) = store.put_cold_boot_spec(&spec_missing).unwrap();
        let err = resolve_cold_boot_from_store(&store, &spec_missing_id, false).unwrap_err();
        assert!(matches!(err, WardenError::ImageResolve(_)));

        // 4. PATH scan skips non-directory entries (regular file in PATH), resolves
        //    relative PATH entries against working_dir, and deduplicates duplicate keys.
        let cfg_rel = ImageConfig {
            entrypoint: vec![],
            cmd: vec![],
            env: vec![
                "PATH=/usr/bin/app:/nonexistent".into(),
                "PATH=/stale".into(),
                "DUP=one".into(),
                "DUP=two".into(),
            ],
            working_dir: "/usr".into(),
            user: "0:0".into(),
        };
        let ingested_rel = ingest_single_binary(
            store.as_ref(),
            "/usr/bin/app",
            elf_payload,
            cfg_rel,
            &IngestOptions::default(),
        )
        .unwrap();
        let spec_rel = ColdBootSpec {
            image: ingested_rel.image_id,
            argv: vec!["app".into()],
            env: vec!["PATH=/usr/bin/app:bin".into(), "DUP=override".into()],
            tty: false,
            options: Default::default(),
        };
        let (spec_rel_id, _) = store.put_cold_boot_spec(&spec_rel).unwrap();
        let (resolved_rel, opts_rel) =
            resolve_cold_boot_from_store(&store, &spec_rel_id, false).unwrap();
        assert_eq!(resolved_rel.execfn, b"/usr/bin/app".to_vec());
        assert_eq!(
            resolved_rel.envp,
            vec![b"PATH=/usr/bin/app:bin".to_vec(), b"DUP=override".to_vec()]
        );
        // ImageConfig::user fallback is carried into SpecOptions::user.
        assert_eq!(opts_rel.user.as_deref(), Some("0:0"));
    }

    #[test]
    fn resolve_guest_user_matrix() {
        let passwd = "\
# comment line
malformed_line_without_colons
root:x:0:0:root:/root:/bin/sh
alice:x:1000:1000:Alice:/home/alice:/bin/sh\r
bob:x:1001:2000:Bob:/home/bob:/bin/sh
";
        let group = "\
# groups
malformed_group
root:x:0:
wheel:x:10:alice,bob
staff:x:50:alice
dup:x:10:alice
empty:x:99:
";

        // 1. Numeric UID matching /etc/passwd gets primary gid + supplementary groups.
        assert_eq!(
            resolve_guest_user_from_files("1000", Some(passwd), Some(group)).unwrap(),
            ResolvedGuestUser {
                uid: 1000,
                gid: 1000,
                groups: vec![10, 50],
            }
        );

        // 2. Numeric UID:GID clears supplementary groups.
        assert_eq!(
            resolve_guest_user_from_files("1000:2000", Some(passwd), Some(group)).unwrap(),
            ResolvedGuestUser {
                uid: 1000,
                gid: 2000,
                groups: vec![],
            }
        );

        // 3. Named user gets primary gid + supplementary groups.
        assert_eq!(
            resolve_guest_user_from_files("alice", Some(passwd), Some(group)).unwrap(),
            ResolvedGuestUser {
                uid: 1000,
                gid: 1000,
                groups: vec![10, 50],
            }
        );

        // 4. Named user with explicit named group clears supplementary groups.
        assert_eq!(
            resolve_guest_user_from_files("alice:staff", Some(passwd), Some(group)).unwrap(),
            ResolvedGuestUser {
                uid: 1000,
                gid: 50,
                groups: vec![],
            }
        );

        // 5. Named user with explicit numeric gid clears supplementary groups.
        assert_eq!(
            resolve_guest_user_from_files("alice:2000", Some(passwd), Some(group)).unwrap(),
            ResolvedGuestUser {
                uid: 1000,
                gid: 2000,
                groups: vec![],
            }
        );

        // 6. Numeric uid with explicit named group.
        assert_eq!(
            resolve_guest_user_from_files("1000:staff", Some(passwd), Some(group)).unwrap(),
            ResolvedGuestUser {
                uid: 1000,
                gid: 50,
                groups: vec![],
            }
        );

        // 7. Numeric UID not in /etc/passwd defaults to gid=0, groups=[].
        assert_eq!(
            resolve_guest_user_from_files("4242", Some(passwd), Some(group)).unwrap(),
            ResolvedGuestUser {
                uid: 4242,
                gid: 0,
                groups: vec![],
            }
        );

        // 8. Numeric UID works even when /etc/passwd and /etc/group are absent.
        assert_eq!(
            resolve_guest_user_from_files("1000", None, None).unwrap(),
            ResolvedGuestUser {
                uid: 1000,
                gid: 0,
                groups: vec![],
            }
        );
        assert_eq!(
            resolve_guest_user_from_files("1000:2000", None, None).unwrap(),
            ResolvedGuestUser {
                uid: 1000,
                gid: 2000,
                groups: vec![],
            }
        );

        // 9. Named user with missing /etc/group still succeeds using primary gid from /etc/passwd.
        assert_eq!(
            resolve_guest_user_from_files("alice", Some(passwd), None).unwrap(),
            ResolvedGuestUser {
                uid: 1000,
                gid: 1000,
                groups: vec![],
            }
        );

        // 10. Error cases: unknown user, unknown group, missing /etc/passwd or /etc/group, malformed syntax, overflow/u32::MAX.
        for bad in [
            "",
            "   ",
            "alice\0",
            ":1000",
            "alice:",
            "alice:staff:extra",
            "nosuchuser",
            "alice:nosuchgroup",
            "1000:nosuchgroup",
            "4294967295",
            "1000:4294967295",
            "99999999999",
            "1000:99999999999",
        ] {
            assert!(
                resolve_guest_user_from_files(bad, Some(passwd), Some(group)).is_err(),
                "expected error for `{bad}`"
            );
        }
        assert!(resolve_guest_user_from_files("alice", None, Some(group)).is_err());
        assert!(resolve_guest_user_from_files("1000:staff", Some(passwd), None).is_err());
    }
}
