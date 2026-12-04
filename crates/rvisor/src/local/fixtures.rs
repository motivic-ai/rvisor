use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore, hex_encode};
use rvisor_image::{ImageConfig, IngestOptions, ingest_rootfs_tar};
use rvisor_sdk::Digest;

use super::config::LocalUpOptions;
use super::health::{find_binary, find_workspace_root, write_file_atomic};

pub struct LocalGuest {
    pub name: String,
    pub spec_digest: Digest,
    pub image_digest: Digest,
    /// Tagged 33-byte (`66`-hex-digit) blob id for inline-spec `POST /v1/sandboxes` `image`.
    pub image_id: [u8; 33],
}

impl LocalGuest {
    pub(super) fn env_lines(&self) -> String {
        format!(
            "RVISOR_SPEC_DIGEST={}\nRVISOR_IMAGE_ID={}\nRVISOR_IMAGE_DIGEST={}\n",
            hex_encode(&self.spec_digest),
            hex_encode(&self.image_id),
            hex_encode(&self.image_digest)
        )
    }
}

/// Ubuntu root filesystem imported into the local worker's blob dir for `rvisor shell`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalShellGuest {
    pub spec_digest: Digest,
    /// Tagged 33-byte (`66`-hex-digit) RVIM image blob id (`rvisor-image` / API `--image-alias`).
    pub image_id: [u8; 33],
}

impl LocalShellGuest {
    pub(super) fn env_lines(&self) -> String {
        format!(
            "RVISOR_SHELL_SPEC_DIGEST={}\nRVISOR_UBUNTU_IMAGE_ID={}\n",
            hex_encode(&self.spec_digest),
            hex_encode(&self.image_id)
        )
    }
}

/// Format an endpoint URL as a client elsewhere sees it: an unspecified bind stays unspecified,
/// so a remote client must name the address it reaches instead of dialing its own loopback.
pub(super) fn client_endpoint_url(scheme: &str, bind_host: IpAddr, addr: SocketAddr) -> String {
    if bind_host.is_unspecified() {
        format!("{scheme}://{}", SocketAddr::new(bind_host, addr.port()))
    } else {
        format!("{scheme}://{addr}")
    }
}

/// The API's URL as a client elsewhere sees it: an unspecified bind stays unspecified, so a
/// client must name the address it reaches instead of dialing its own loopback.
pub(super) fn client_api_url(bind_host: IpAddr, api_addr: SocketAddr) -> String {
    client_endpoint_url("http", bind_host, api_addr)
}

/// The RVRP endpoint URL as a client elsewhere sees it: an unspecified bind stays unspecified,
/// so a client must name the address it reaches instead of dialing its own loopback.
pub(super) fn client_rpc_url(bind_host: IpAddr, rpc_addr: SocketAddr) -> String {
    client_endpoint_url("rvrp", bind_host, rpc_addr)
}

/// Write `path` (mode 0600) with a fresh random key unless it already exists.
pub fn create_api_key_file_if_missing(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if path.exists() {
        if fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
            eprintln!(
                "[rvisor local] WARNING: API key file {} is readable by other users; `chmod 600` it",
                path.display()
            );
        }
        return Ok(());
    }
    let fail = |e: io::Error| format!("cannot create API key file `{}`: {e}", path.display());
    let mut raw = [0u8; 24];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .map_err(fail)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| writeln!(f, "rvk_{}", hex_encode(&raw)))
        .map_err(fail)?;
    eprintln!("[rvisor local] wrote a new API key to {}", path.display());
    Ok(())
}

/// Generate a fresh 32-byte random key (64 hex chars, mode 0600).
pub(super) fn write_ephemeral_key_file(path: &Path) -> Result<(), String> {
    let mut raw = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .map_err(|e| format!("failed to generate ephemeral key: {e}"))?;
    write_file_atomic(path, &format!("{}\n", hex_encode(&raw)))
}

/// Fixture booted by `--worker real` creates (built by `cargo xtask fixtures`).
pub const DEFAULT_GUEST: &str = "spinloop";

#[cfg(target_arch = "aarch64")]
pub(super) const FIXTURE_ARCH: (&str, &str) = ("RVISOR_FIXTURES_DIR", "aarch64-linux-musl");
#[cfg(not(target_arch = "aarch64"))]
pub(super) const FIXTURE_ARCH: (&str, &str) = ("RVISOR_X86_64_FIXTURES_DIR", "x86_64-linux-musl");

pub(super) fn find_fixtures_dir(
    explicit: Option<&Path>,
    worker_bin: &Path,
) -> Result<PathBuf, String> {
    if let Some(dir) = explicit {
        return Ok(dir.to_path_buf());
    }
    let (env_var, subdir) = FIXTURE_ARCH;
    let candidates = env::var_os(env_var)
        .map(PathBuf::from)
        .into_iter()
        // `<target>/<profile>/rvisor-worker` -> `<target>/fixtures/<arch>`.
        .chain(
            worker_bin
                .parent()
                .and_then(Path::parent)
                .map(|t| t.join("fixtures").join(subdir)),
        )
        .chain(find_workspace_root().map(|r| r.join("target").join("fixtures").join(subdir)));
    let mut tried = Vec::new();
    for dir in candidates {
        if dir.join(DEFAULT_GUEST).is_file() {
            return Ok(dir);
        }
        tried.push(dir.display().to_string());
    }
    Err(format!(
        "missing musl gate fixture `{DEFAULT_GUEST}` (run `cargo xtask fixtures` or pass `--fixtures-dir`; tried {})",
        tried.join(", ")
    ))
}

/// Store every fixture in `fixtures_dir` plus its `ColdBootSpec` into `blob_dir`.
pub fn seed_fixture_blobs(blob_dir: &Path, fixtures_dir: &Path) -> Result<LocalGuest, String> {
    let store = LocalDirStore::open(blob_dir)
        .map_err(|e| format!("failed to open blob dir `{}`: {e}", blob_dir.display()))?;
    let mut paths: Vec<PathBuf> = fs::read_dir(fixtures_dir)
        .map_err(|e| format!("failed to read `{}`: {e}", fixtures_dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    paths.sort();
    let mut default = None;
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let bytes =
            fs::read(&path).map_err(|e| format!("failed to read `{}`: {e}", path.display()))?;
        let (image, _) = store
            .put_data(&bytes)
            .map_err(|e| format!("failed to store `{name}`: {e}"))?;
        let spec = ColdBootSpec {
            image,
            argv: vec![name.clone()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        };
        let (spec_id, _) = store
            .put_cold_boot_spec(&spec)
            .map_err(|e| format!("failed to store `{name}` cold-boot spec: {e}"))?;
        let guest = LocalGuest {
            name,
            spec_digest: spec_id.digest,
            image_digest: image.digest,
            image_id: image.to_bytes(),
        };
        eprintln!(
            "[rvisor local] seeded guest `{}` spec_digest={} image_digest={}",
            guest.name,
            hex_encode(&guest.spec_digest),
            hex_encode(&guest.image_digest)
        );
        if guest.name == DEFAULT_GUEST {
            default = Some(guest);
        }
    }
    default.ok_or_else(|| {
        format!(
            "fixture `{DEFAULT_GUEST}` missing from `{}`",
            fixtures_dir.display()
        )
    })
}

pub(super) const UBUNTU_TARBALL_NAME: &str = "ubuntu-base.tar.gz";

#[cfg(target_arch = "aarch64")]
pub(super) const UBUNTU_FIXTURE_SUBDIR: &str = "aarch64-linux-gnu";
#[cfg(not(target_arch = "aarch64"))]
pub(super) const UBUNTU_FIXTURE_SUBDIR: &str = "x86_64-linux-gnu";

#[cfg(target_arch = "aarch64")]
pub(super) const VIVID_FIXTURE_SUBDIR: &str = "arm64-vivid";
#[cfg(not(target_arch = "aarch64"))]
pub(super) const VIVID_FIXTURE_SUBDIR: &str = "x86_64-vivid";

#[cfg(target_arch = "aarch64")]
pub(super) const VIVID_KERNEL_NAME: &str = "Image";
#[cfg(not(target_arch = "aarch64"))]
pub(super) const VIVID_KERNEL_NAME: &str = "vmlinux";

/// Resolved Vivid monitor binary, guest kernel, and overlay image wiring for `rvisor-worker`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VividWorkerWiring {
    pub monitor_bin: PathBuf,
    pub kernel: PathBuf,
    pub cache_dir: PathBuf,
    pub initrd: PathBuf,
    pub upper_mib: Option<u64>,
}

impl VividWorkerWiring {
    pub fn env_lines(&self) -> String {
        "RVISOR_VIVID_ENABLED=1\nRVISOR_VIVID_MODE=overlay\n".to_owned()
    }

    /// Append `--vivid-*` arguments for this wiring onto a `rvisor-worker` command.
    ///
    /// Uses overlay image mode (`--vivid-cache-dir` + `--vivid-initrd`, never `--root-disk`,
    /// which `rvisor-worker` rejects because multiple jobs would share one writable disk).
    pub fn apply_worker_args(&self, cmd: &mut Command) {
        cmd.arg("--vivid-monitor-bin")
            .arg(&self.monitor_bin)
            .arg("--vivid-cache-dir")
            .arg(&self.cache_dir)
            .arg("--vivid-initrd")
            .arg(&self.initrd)
            .arg(format!(
                "--vivid-monitor-arg=--kernel={}",
                self.kernel.display()
            ));
        if let Some(mib) = self.upper_mib {
            cmd.arg("--vivid-upper-mib").arg(mib.to_string());
        }
    }
}

pub(super) fn find_vivid_fixture_dir(
    explicit: Option<&Path>,
    fixtures_dir: Option<&Path>,
    worker_bin: &Path,
) -> Result<PathBuf, String> {
    if let Some(dir) = explicit {
        if dir.is_dir() {
            return Ok(dir.to_path_buf());
        }
        return Err(format!(
            "Vivid fixture directory `{}` does not exist or is not a directory (run `cargo xtask fixtures --vivid --vivid-initrd --vivid-agent built`)",
            dir.display()
        ));
    }
    let candidates = env::var_os("RVISOR_VIVID_FIXTURE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain(
            fixtures_dir
                .and_then(Path::parent)
                .map(|p| p.join(VIVID_FIXTURE_SUBDIR)),
        )
        .chain(fixtures_dir.map(|d| d.join(VIVID_FIXTURE_SUBDIR)))
        .chain(
            worker_bin
                .parent()
                .and_then(Path::parent)
                .map(|t| t.join("fixtures").join(VIVID_FIXTURE_SUBDIR)),
        )
        .chain(
            find_workspace_root()
                .map(|r| r.join("target").join("fixtures").join(VIVID_FIXTURE_SUBDIR)),
        );
    let mut tried = Vec::new();
    for dir in candidates {
        if dir.join(VIVID_KERNEL_NAME).is_file() {
            return Ok(dir);
        }
        tried.push(dir.display().to_string());
    }
    Err(format!(
        "missing Vivid fixture directory (run `cargo xtask fixtures --vivid --vivid-initrd --vivid-agent built` or pass `--vivid-fixture <dir>`; tried {})",
        tried.join(", ")
    ))
}

/// Resolve `rvisor-vivid-monitor` and Vivid guest fixtures into [`VividWorkerWiring`].
pub fn resolve_vivid_wiring(
    opts: &LocalUpOptions,
    worker_bin: &Path,
    state_dir: &Path,
) -> Result<VividWorkerWiring, String> {
    if let Some(mib) = opts.vivid_upper_mib {
        LocalUpOptions::validate_vivid_upper_mib(mib)?;
    }
    let monitor_bin = match &opts.vivid_monitor_bin {
        Some(path) => {
            if !path.is_file() {
                return Err(format!(
                    "missing `rvisor-vivid-monitor` binary at `{}` (build `cargo build -p rvisor-vivid --bin rvisor-vivid-monitor`)",
                    path.display()
                ));
            }
            path.clone()
        }
        None => find_binary("rvisor-vivid-monitor", opts.bin_dir.as_deref()).ok_or_else(|| {
            "missing `rvisor-vivid-monitor` binary (build `cargo build -p rvisor-vivid --bin rvisor-vivid-monitor`)"
                .to_owned()
        })?,
    };

    let fixture_dir = find_vivid_fixture_dir(
        opts.vivid_fixture.as_deref(),
        opts.fixtures_dir.as_deref(),
        worker_bin,
    )?;

    let kernel = fixture_dir.join(VIVID_KERNEL_NAME);
    if !kernel.is_file() {
        return Err(format!(
            "missing Vivid kernel `{VIVID_KERNEL_NAME}` in `{}` (run `cargo xtask fixtures --vivid --vivid-initrd --vivid-agent built`)",
            fixture_dir.display()
        ));
    }

    let initrd = fixture_dir.join("initrd.cpio");
    if !initrd.is_file() {
        return Err(format!(
            "missing Vivid initrd `initrd.cpio` in `{}` (run `cargo xtask fixtures --vivid --vivid-initrd --vivid-agent built`)",
            fixture_dir.display()
        ));
    }
    let cache_dir = state_dir.join("vivid-cache");
    fs::create_dir_all(&cache_dir).map_err(|e| {
        format!(
            "failed to create Vivid cache directory `{}`: {e}",
            cache_dir.display()
        )
    })?;

    Ok(VividWorkerWiring {
        monitor_bin,
        kernel,
        cache_dir,
        initrd,
        upper_mib: opts.vivid_upper_mib,
    })
}

pub(super) fn find_ubuntu_tarball(
    explicit: Option<&Path>,
    worker_bin: &Path,
) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(format!(
            "Ubuntu rootfs tarball `{}` does not exist or is not a file",
            path.display()
        ));
    }
    let candidates = env::var_os("RVISOR_UBUNTU_FIXTURE_DIR")
        .map(|d| PathBuf::from(d).join(UBUNTU_TARBALL_NAME))
        .into_iter()
        .chain(worker_bin.parent().and_then(Path::parent).map(|t| {
            t.join("fixtures")
                .join(UBUNTU_FIXTURE_SUBDIR)
                .join(UBUNTU_TARBALL_NAME)
        }))
        .chain(find_workspace_root().map(|r| {
            r.join("target")
                .join("fixtures")
                .join(UBUNTU_FIXTURE_SUBDIR)
                .join(UBUNTU_TARBALL_NAME)
        }));
    let mut tried = Vec::new();
    for path in candidates {
        if path.is_file() {
            return Ok(path);
        }
        tried.push(path.display().to_string());
    }
    Err(format!(
        "missing Ubuntu fixture tarball `{UBUNTU_TARBALL_NAME}` (run `cargo xtask fixtures --ubuntu` or pass `--ubuntu-tarball <path>`; tried {})",
        tried.join(", ")
    ))
}

/// Import an Ubuntu rootfs tarball into `blob_dir` via `rvisor-image` and store a `/bin/bash`
/// `ColdBootSpec` for `rvisor shell`.
pub fn seed_ubuntu_shell_blob(
    blob_dir: &Path,
    tarball_path: &Path,
) -> Result<LocalShellGuest, String> {
    let store = LocalDirStore::open(blob_dir)
        .map_err(|e| format!("failed to open blob dir `{}`: {e}", blob_dir.display()))?;
    let file = fs::File::open(tarball_path)
        .map_err(|e| format!("failed to open `{}`: {e}", tarball_path.display()))?;
    let default_env = vec![
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
        "TERM=xterm-256color".to_owned(),
        "HOME=/root".to_owned(),
    ];
    let config = ImageConfig {
        entrypoint: Vec::new(),
        cmd: vec!["/bin/bash".to_owned()],
        env: default_env.clone(),
        working_dir: "/root".to_owned(),
        user: String::new(),
    };
    let ingested = ingest_rootfs_tar(&store, file, config, &IngestOptions::default())
        .map_err(|e| format!("failed to import `{}`: {e}", tarball_path.display()))?;
    let spec = ColdBootSpec {
        image: ingested.image_id,
        argv: vec!["/bin/bash".to_owned()],
        env: default_env,
        tty: true,
        options: Default::default(),
    };
    let (spec_id, _) = store
        .put_cold_boot_spec(&spec)
        .map_err(|e| format!("failed to store ubuntu shell cold-boot spec: {e}"))?;
    let shell_guest = LocalShellGuest {
        spec_digest: spec_id.digest,
        image_id: ingested.image_id.to_bytes(),
    };
    eprintln!(
        "[rvisor local] seeded ubuntu shell spec_digest={} image_id={}",
        hex_encode(&shell_guest.spec_digest),
        hex_encode(&shell_guest.image_id)
    );
    Ok(shell_guest)
}
