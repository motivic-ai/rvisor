use rvisor_warden_gpu::driver_layer::DriverLayerArch;
use rvisor_warden_gpu::driver_layer::DriverLayerConfig;
use rvisor_warden_gpu::driver_layer::DriverLayerEntry;
use rvisor_warden_gpu::driver_layer::DriverLayerManifest;
use rvisor_warden_gpu::driver_layer::MaterializeMode;
use rvisor_warden_gpu::passthrough::CapabilityMask;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::exec::run_cmd_capture_both;
use super::*;

pub(super) struct SignalStopGuard {
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    ids: Vec<signal_hook::SigId>,
}

impl SignalStopGuard {
    pub(super) fn install() -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let mut ids = Vec::with_capacity(2);
        #[cfg(unix)]
        {
            for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
                let id = signal_hook::flag::register(sig, Arc::clone(&stop))
                    .map_err(|e| format!("failed to register signal handler for {sig}: {e}"))?;
                ids.push(id);
            }
        }
        Ok(Self {
            stop,
            #[cfg(unix)]
            ids,
        })
    }

    pub(super) fn flag(&self) -> &AtomicBool {
        &self.stop
    }
}

impl Drop for SignalStopGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

pub(super) struct TempDirGuard(PathBuf);

impl TempDirGuard {
    pub(super) fn new(prefix: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let base = env::temp_dir();
        for _ in 0..64 {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("{prefix}-{}-{id}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    let meta = fs::symlink_metadata(&dir).map_err(|e| {
                        format!("failed to stat created temp dir `{}`: {e}", dir.display())
                    })?;
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return Err(format!("`{}` is not a real directory", dir.display()));
                    }
                    set_dir_mode_0755(&dir)?;
                    return Ok(Self(dir));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "failed to create temp dir `{}`: {e}",
                        dir.display()
                    ));
                }
            }
        }
        Err(format!(
            "failed to exclusively create temp dir under `{}` after 64 attempts",
            base.display()
        ))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

pub(crate) fn validate_confined_dir(
    base_temp: &Path,
    dir: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    if !base_temp.is_absolute() {
        return Err(format!(
            "temp dir `{}` is not absolute",
            base_temp.display()
        ));
    }
    let canon_base = fs::canonicalize(base_temp).map_err(|e| {
        format!(
            "failed to canonicalize temp dir `{}`: {e}",
            base_temp.display()
        )
    })?;
    if !canon_base.is_absolute() || canon_base == Path::new("/") {
        return Err(format!(
            "canonical temp dir `{}` must not be `/`",
            canon_base.display()
        ));
    }
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("failed to stat `{}`: {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!("`{}` is not a real directory", dir.display()));
    }
    let canon_dir = fs::canonicalize(dir)
        .map_err(|e| format!("failed to canonicalize `{}`: {e}", dir.display()))?;
    if !canon_dir.starts_with(&canon_base) || canon_dir == canon_base || canon_dir == Path::new("/")
    {
        return Err(format!(
            "`{}` resolves to `{}` outside canonical temp dir `{}`",
            dir.display(),
            canon_dir.display(),
            canon_base.display()
        ));
    }
    Ok((canon_base, canon_dir))
}

pub(super) fn unescape_mountinfo_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && matches!(bytes[i + 1], b'0'..=b'3')
            && matches!(bytes[i + 2], b'0'..=b'7')
            && matches!(bytes[i + 3], b'0'..=b'7')
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn mountinfo_has_mount_under(mountinfo: &str, path: &Path) -> bool {
    mountinfo.lines().any(|line| {
        line.split(' ')
            .nth(4)
            .is_some_and(|mp| Path::new(&unescape_mountinfo_field(mp)).starts_with(path))
    })
}

pub(crate) fn set_dir_mode_0755(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("failed to set 0755 permissions on `{}`: {e}", dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "rvisor-bench gpu cleanup: failed to remove `{}`: {e}",
                self.0.display()
            );
        }
    }
}

pub(super) fn parse_ldd_output(
    stdout: &str,
    require_resolved: bool,
) -> Result<Vec<PathBuf>, String> {
    fn strip_addr(s: &str) -> &str {
        match s.rsplit_once(" (0x") {
            Some((path, rest)) if rest.ends_with(')') => path.trim(),
            _ => s.trim(),
        }
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line == "statically linked"
            || line.starts_with("not a dynamic executable")
        {
            continue;
        }
        let candidate = if let Some((_, rhs)) = line.split_once("=>") {
            let rhs = rhs.trim();
            if rhs.starts_with("not found") {
                if require_resolved {
                    return Err(format!("unresolved shared library: {line}"));
                }
                continue;
            }
            strip_addr(rhs)
        } else {
            strip_addr(line)
        };
        if candidate.starts_with('/') {
            let p = PathBuf::from(candidate);
            if seen.insert(p.clone()) {
                out.push(p);
            }
        }
    }
    Ok(out)
}

pub(super) const GUEST_CKPT_HELPER_PATH: &str = "/bench/rvisor-gpu-checkpoint";
pub(super) const CKPT_CYCLE_DEFAULT_MIB: &str = "64";

pub(super) fn guest_workload_path(workload: GpuWorkload) -> Option<&'static str> {
    match workload {
        GpuWorkload::NvidiaSmi => Some("/bench/nvidia-smi"),
        GpuWorkload::CudaPlain => Some("/bench/cuda_plain"),
        GpuWorkload::CudaUvm => Some("/bench/cuda_uvm"),
        GpuWorkload::Torch => None,
        GpuWorkload::CkptCycle => Some("/bench/ckpt"),
    }
}

pub(super) fn map_host_argv_to_guest(
    workload: GpuWorkload,
    host_argv: &[String],
) -> Option<Vec<String>> {
    let exe = guest_workload_path(workload)?;
    if host_argv.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(host_argv.len());
    out.push(exe.to_owned());
    out.extend_from_slice(&host_argv[1..]);
    if workload == GpuWorkload::CkptCycle && out.len() >= 3 {
        out[2] = GUEST_CKPT_HELPER_PATH.to_owned();
    }
    Some(out)
}

pub(super) fn guest_lib_dest_path(
    host_lib: &Path,
    guest_lib_dir: &Path,
) -> Result<PathBuf, String> {
    let lib_multiarch = guest_lib_dir
        .strip_prefix("/usr")
        .ok()
        .map(|rel| Path::new("/").join(rel));
    let is_default_dir = host_lib.parent().is_some_and(|parent| {
        matches!(
            parent.to_str(),
            Some("/lib" | "/lib64" | "/usr/lib" | "/usr/lib64")
        ) || parent == guest_lib_dir
            || lib_multiarch.as_deref() == Some(parent)
    });
    if is_default_dir {
        Ok(host_lib.to_path_buf())
    } else if let Some(name) = host_lib.file_name() {
        Ok(guest_lib_dir.join(name))
    } else {
        Err(format!(
            "cannot determine guest destination for library `{}`",
            host_lib.display()
        ))
    }
}

pub(super) fn record_lib_dest(
    placed: &mut BTreeMap<PathBuf, PathBuf>,
    dest: &Path,
    src: &Path,
) -> Result<bool, String> {
    let src_canon = fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    if let Some(existing) = placed.get(dest) {
        let existing_canon = fs::canonicalize(existing).unwrap_or_else(|_| existing.clone());
        if existing_canon == src_canon {
            return Ok(false);
        }
        return Err(format!(
            "shared library basename collision at `{}`: `{}` vs `{}`",
            dest.display(),
            existing.display(),
            src.display()
        ));
    }
    placed.insert(dest.to_path_buf(), src.to_path_buf());
    Ok(true)
}

pub(super) fn parse_rvisor_image_id(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        if let Some(val) = line.trim().strip_prefix("image_id=") {
            let hex = val.trim();
            if hex.len() == 66 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(hex.to_owned());
            }
        }
    }
    None
}

pub(super) fn parse_ldconfig_lib_dir(stdout: &str, soname: &str) -> Option<PathBuf> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        let Some((lhs, rhs)) = trimmed.split_once("=>") else {
            continue;
        };
        if lhs.split_whitespace().next() == Some(soname) {
            let path = Path::new(rhs.trim());
            if path.is_absolute()
                && let Some(parent) = path.parent()
            {
                return Some(parent.to_path_buf());
            }
        }
    }
    None
}

pub(crate) fn privileged_cmd(use_sudo: bool, program: impl AsRef<OsStr>) -> Command {
    if use_sudo {
        let mut cmd = Command::new("sudo");
        cmd.arg("-n").arg("--").arg(program);
        cmd
    } else {
        Command::new(program)
    }
}

pub(crate) fn runsc_root_arg(root: &Path) -> OsString {
    let mut arg = OsString::from("--root=");
    arg.push(root.as_os_str());
    arg
}

pub(crate) fn is_effective_root() -> bool {
    #[cfg(unix)]
    {
        rustix::process::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

pub(crate) fn sudo_noninteractive_ok() -> bool {
    Command::new("sudo")
        .args(["-n", "--", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub(crate) struct RunscContainerGuard {
    runsc_bin: PathBuf,
    runsc_root: PathBuf,
    container_id: String,
    use_sudo: bool,
    pub(super) active: bool,
}

impl RunscContainerGuard {
    pub(crate) fn new(
        runsc_bin: PathBuf,
        runsc_root: PathBuf,
        container_id: String,
        use_sudo: bool,
    ) -> Self {
        Self {
            runsc_bin,
            runsc_root,
            container_id,
            use_sudo,
            active: true,
        }
    }

    pub(super) fn delete_container(&self) {
        let out = privileged_cmd(self.use_sudo, &self.runsc_bin)
            .arg(runsc_root_arg(&self.runsc_root))
            .args(["delete", "-force", &self.container_id])
            .stdin(Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let msg = String::from_utf8_lossy(&o.stderr);
                if !msg.to_ascii_lowercase().contains("does not exist") {
                    eprintln!(
                        "rvisor-bench gpu cleanup: runsc delete -force {} under `{}` failed ({}): {}",
                        self.container_id,
                        self.runsc_root.display(),
                        o.status,
                        msg.trim()
                    );
                }
            }
            Err(e) => {
                eprintln!(
                    "rvisor-bench gpu cleanup: failed to spawn runsc delete -force {} under `{}`: {e}",
                    self.container_id,
                    self.runsc_root.display()
                );
            }
        }
    }

    pub(crate) fn cleanup(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.delete_container();
    }
}

impl Drop for RunscContainerGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

pub(super) fn run_cleanup_cmd(cmd: &mut Command, label: &str, path: &Path) -> bool {
    match cmd.stdin(Stdio::null()).output() {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            eprintln!(
                "rvisor-bench gpu cleanup: {label} `{}` failed ({}): {}",
                path.display(),
                o.status,
                String::from_utf8_lossy(&o.stderr).trim()
            );
            false
        }
        Err(e) => {
            eprintln!(
                "rvisor-bench gpu cleanup: failed to spawn {label} `{}`: {e}",
                path.display()
            );
            false
        }
    }
}

pub(crate) struct RunscRootGuard {
    pub(crate) canon_base: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) use_sudo: bool,
}

impl Drop for RunscRootGuard {
    fn drop(&mut self) {
        if let Err(e) = validate_confined_dir(&self.canon_base, &self.root) {
            eprintln!(
                "rvisor-bench gpu cleanup: refusing to clean `{}`: {e}",
                self.root.display()
            );
            return;
        }
        let null_netns = self.root.join("null-netns");
        let mut umount = privileged_cmd(self.use_sudo, "umount");
        umount.arg("--").arg(&null_netns);
        match fs::read_to_string("/proc/self/mountinfo") {
            Ok(mi) => {
                if mountinfo_has_mount_under(&mi, &null_netns) {
                    run_cleanup_cmd(&mut umount, "umount", &null_netns);
                }
                match fs::read_to_string("/proc/self/mountinfo") {
                    Ok(mi2) if !mountinfo_has_mount_under(&mi2, &self.root) => {}
                    Ok(_) => {
                        eprintln!(
                            "rvisor-bench gpu cleanup: mount still active under `{}`; skipping rm",
                            self.root.display()
                        );
                        return;
                    }
                    Err(e) => {
                        eprintln!(
                            "rvisor-bench gpu cleanup: cannot verify mounts under `{}` ({e}); skipping rm",
                            self.root.display()
                        );
                        return;
                    }
                }
            }
            Err(_) if null_netns.symlink_metadata().is_ok() => {
                if !run_cleanup_cmd(&mut umount, "umount", &null_netns) {
                    return;
                }
            }
            Err(_) => {}
        }
        let mut rm = privileged_cmd(self.use_sudo, "rm");
        rm.args(["-rf", "--one-file-system", "--"]).arg(&self.root);
        run_cleanup_cmd(&mut rm, "rm", &self.root);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DiscoveredGpu {
    pub(crate) minor: u32,
    pub(crate) host_gpu_id: u32,
    pub(crate) host_uuid: String,
    pub(crate) pci: String,
    pub(crate) pci_vendor_id: Option<u16>,
    pub(crate) pci_device_id: Option<u16>,
    pub(crate) model: String,
}

impl DiscoveredGpu {
    pub(crate) fn to_warden_gpu_spec(&self) -> String {
        let mut spec = format!(
            "minor={},id={:#x},uuid={},pci={}",
            self.minor, self.host_gpu_id, self.host_uuid, self.pci
        );
        if let (Some(v), Some(d)) = (self.pci_vendor_id, self.pci_device_id)
            && d != 0
        {
            spec.push_str(&format!(",pci-id={v:04x}:{d:04x}"));
        }
        if !self.model.is_empty() {
            spec.push_str(&format!(",model={}", self.model.replace(',', " ")));
        }
        spec
    }
}

pub(super) fn read_kernel_release() -> String {
    if let Ok(s) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "unknown".to_owned()
}

pub(super) fn read_nvidia_driver_version() -> Option<String> {
    let raw = fs::read_to_string("/sys/module/nvidia/version").ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(crate) fn discover_host_gpus() -> Result<Vec<DiscoveredGpu>, String> {
    let gpus_dir = Path::new("/proc/driver/nvidia/gpus");
    let mut entries: Vec<PathBuf> = fs::read_dir(gpus_dir)
        .map_err(|e| format!("failed to read {}: {e}", gpus_dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();

    let mut found = Vec::new();
    for dir in entries {
        let info_path = dir.join("information");
        let Ok(info) = fs::read_to_string(&info_path) else {
            continue;
        };
        let minor = match proc_field(&info, "Device Minor").and_then(|v| v.parse::<u32>().ok()) {
            Some(m) => m,
            None => continue,
        };
        let pci = proc_field(&info, "Bus Location").unwrap_or_else(|| {
            dir.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        let host_uuid = proc_field(&info, "GPU UUID").unwrap_or_default();
        let model = proc_field(&info, "Model").unwrap_or_default();

        // Derive RM GPU ID from PCI bus/slot (NVIDIA's deterministic formula on PCIe:
        // `(bus << 8) | slot`, or fallback to `0` if unparseable; `nvidia-smi` / broker
        // validation will catch any mismatch).
        let host_gpu_id = parse_pci_rm_id(&pci).unwrap_or(0);
        let pci_dir = Path::new("/sys/bus/pci/devices").join(&pci);
        let pci_vendor_id = read_hex_u16(&pci_dir.join("vendor"));
        let pci_device_id = read_hex_u16(&pci_dir.join("device"));

        found.push(DiscoveredGpu {
            minor,
            host_gpu_id,
            host_uuid,
            pci,
            pci_vendor_id,
            pci_device_id,
            model,
        });
    }

    found.sort_by_key(|g| g.minor);
    if found.is_empty() {
        return Err("no readable GPU under /proc/driver/nvidia/gpus".to_owned());
    }
    Ok(found)
}

pub(crate) fn discover_host_gpu0() -> Result<DiscoveredGpu, String> {
    discover_host_gpus()?
        .into_iter()
        .next()
        .ok_or_else(|| "no readable GPU under /proc/driver/nvidia/gpus".to_owned())
}

pub(super) fn proc_field(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim() == key {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
    }
    None
}

/// Derive NVIDIA RM `gpu_id` from a PCI bus address `dddd:bb:ss.f`.
///
/// Matches NVIDIA's Linux RM encoding (`((domain & 0xffff) << 16) | ((bus & 0xff) << 8) | (slot & 0xff)`,
/// matching `rvisor-warden-gpuio/src/nv_query.rs` and `crates/rvisor-warden-gpu/BENCHMARKS.md`).
pub(super) fn parse_pci_rm_id(pci: &str) -> Option<u32> {
    let (domain_s, rest) = pci.trim().split_once(':')?;
    let (bus_s, rest) = rest.split_once(':')?;
    let (slot_s, func_s) = rest.split_once('.')?;
    let domain = u32::from_str_radix(domain_s, 16).ok()?;
    let bus = u32::from_str_radix(bus_s, 16).ok()?;
    let slot = u32::from_str_radix(slot_s, 16).ok()?;
    let func = u32::from_str_radix(func_s, 16).ok()?;
    if domain > 0xffff || bus > 0xff || slot > 0x1f || func > 0x7 {
        return None;
    }
    Some(((domain & 0xffff) << 16) | ((bus & 0xff) << 8) | (slot & 0xff))
}

pub(super) fn read_hex_u16(path: &Path) -> Option<u16> {
    let raw = fs::read_to_string(path).ok()?;
    let s = raw.trim().strip_prefix("0x").unwrap_or(raw.trim());
    u16::from_str_radix(s, 16).ok()
}

pub(crate) fn resolve_sibling_bin(explicit: Option<&Path>, name: &str) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub(super) fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub(super) fn find_cuda_root_with(rel: &str) -> Option<PathBuf> {
    let from_path =
        find_in_path("nvcc").and_then(|p| p.parent().and_then(Path::parent).map(Path::to_path_buf));
    [
        env::var_os("CUDA_HOME").map(PathBuf::from),
        from_path,
        Some(PathBuf::from("/usr/local/cuda")),
    ]
    .into_iter()
    .flatten()
    .find(|d| d.join(rel).is_file())
}

pub(super) fn find_nvcc() -> Option<PathBuf> {
    find_cuda_root_with("bin/nvcc")
        .map(|d| d.join("bin/nvcc"))
        .or_else(|| find_in_path("nvcc"))
}

pub(super) fn find_cuda_home() -> Option<PathBuf> {
    find_cuda_root_with("include/cuda.h")
}

pub(super) fn find_cc() -> Option<PathBuf> {
    if let Some(cc_env) = env::var_os("CC") {
        let p = PathBuf::from(&cc_env);
        if p.is_file() {
            return Some(p);
        }
        if let Some(s) = cc_env.to_str()
            && let Some(found) = find_in_path(s)
        {
            return Some(found);
        }
    }
    find_in_path("cc").or_else(|| find_in_path("gcc"))
}

pub(super) fn find_cuda_stubs_dir(cuda_home: &Path) -> Option<PathBuf> {
    for rel in ["lib64/stubs", "lib/stubs"] {
        let cand = cuda_home.join(rel);
        if cand.join("libcuda.so").is_file() {
            return Some(cand);
        }
    }
    None
}

pub(crate) fn build_ckpt_probe(
    probe_src_dir: &Path,
    out: &Path,
    stop: &AtomicBool,
) -> Result<PathBuf, String> {
    let src = probe_src_dir.join("ckpt.c");
    if !src.is_file() {
        return Err(format!("ckpt probe source not found at {}", src.display()));
    }
    let cc = find_cc().ok_or_else(|| "C compiler (cc/gcc) not found in PATH".to_owned())?;
    let cuda_home = find_cuda_home()
        .ok_or_else(|| "CUDA headers (include/cuda.h) not found in CUDA_HOME or PATH".to_owned())?;
    let stubs = find_cuda_stubs_dir(&cuda_home)
        .ok_or_else(|| format!("libcuda.so stub not found under {}", cuda_home.display()))?;
    let mut cmd = Command::new(&cc);
    cmd.arg("-O2")
        .arg("-DNO_CUSTOM_STORAGE")
        .arg("-I")
        .arg(cuda_home.join("include"))
        .arg("-L")
        .arg(&stubs)
        .arg("-o")
        .arg(out)
        .arg(&src)
        .args(["-lcuda", "-ldl", "-lpthread"]);
    match run_cmd_capture_both(cmd, Duration::from_secs(60), stop, false, || {}) {
        Ok(_) if out.is_file() => Ok(out.to_path_buf()),
        Ok(_) => Err(format!("cc did not produce {}", out.display())),
        Err(e) => Err(format!("cc ckpt.c failed: {e}")),
    }
}

pub(crate) fn build_ckpt_ptx(
    probe_src_dir: &Path,
    out: &Path,
    stop: &AtomicBool,
) -> Result<PathBuf, String> {
    let src = probe_src_dir.join("ckpt_kernel.cu");
    if !src.is_file() {
        return Err(format!("ckpt kernel source not found at {}", src.display()));
    }
    let nvcc = find_nvcc().ok_or_else(|| "nvcc not found in CUDA_HOME or PATH".to_owned())?;
    let mut cmd = Command::new(&nvcc);
    cmd.arg("-ptx").arg("-o").arg(out).arg(&src);
    match run_cmd_capture_both(cmd, Duration::from_secs(60), stop, false, || {}) {
        Ok(_) if out.is_file() => Ok(out.to_path_buf()),
        Ok(_) => Err(format!("nvcc did not produce {}", out.display())),
        Err(e) => Err(format!("nvcc -ptx ckpt_kernel.cu failed: {e}")),
    }
}

pub(super) fn resolve_ckpt_helper_bin(config: &GpuBenchConfig) -> Result<PathBuf, String> {
    if let Some(p) = resolve_sibling_bin(None, "rvisor-gpu-checkpoint") {
        return Ok(p);
    }
    if let Some(broker) = config.broker_bin.as_deref()
        && let Some(dir) = broker.parent()
    {
        let cand = dir.join("rvisor-gpu-checkpoint");
        if cand.is_file() {
            return Ok(cand);
        }
    }
    Err("rvisor-gpu-checkpoint binary not found beside rvisor-bench".to_owned())
}

pub(crate) fn resolve_probe_src_dir() -> PathBuf {
    const REL: &str = "crates/rvisor-warden-gpu/tools/native_gpu_probe";
    let direct = PathBuf::from(REL);
    if direct.is_dir() {
        return direct;
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(REL)
}

pub(crate) struct AssembledGuestImage {
    pub(crate) rootfs: PathBuf,
    pub(crate) blob_dir: PathBuf,
    pub(crate) image_id: String,
    pub(super) file_count: usize,
    pub(super) driver_entries: usize,
}

pub(super) fn discover_extra_nvidia_lib_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    if let Ok(output) = Command::new("ldconfig")
        .arg("-p")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        && output.status.success()
        && let Some(dir) =
            parse_ldconfig_lib_dir(&String::from_utf8_lossy(&output.stdout), "libcuda.so.1")
        && seen.insert(dir.clone())
    {
        out.push(dir);
    }
    if let Some(ld) = env::var_os("LD_LIBRARY_PATH") {
        for dir in env::split_paths(&ld) {
            if dir.is_absolute()
                && dir.is_dir()
                && !dir
                    .components()
                    .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
                && seen.insert(dir.clone())
            {
                out.push(dir);
            }
        }
    }
    out
}

pub(super) fn parse_ldd_for_lib(
    path: &Path,
    stdout: &str,
    require_resolved: bool,
) -> Result<Vec<PathBuf>, String> {
    parse_ldd_output(stdout, require_resolved).map_err(|e| format!("`{}`: {e}", path.display()))
}

pub(super) fn run_ldd(path: &Path, require_resolved: bool) -> Result<Vec<PathBuf>, String> {
    let output = Command::new("ldd")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run ldd on `{}`: {e}", path.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        if stdout.contains("not a dynamic executable")
            || stderr.contains("not a dynamic executable")
        {
            return Ok(Vec::new());
        }
        return Err(format!(
            "ldd `{}` failed ({}): {}",
            path.display(),
            output.status,
            stderr.trim()
        ));
    }
    parse_ldd_for_lib(path, &stdout, require_resolved)
}

pub(super) fn copy_deref_to_rootfs(
    host_src: &Path,
    rootfs: &Path,
    guest_abs: &Path,
    force_exec: bool,
) -> Result<(), String> {
    let rel = guest_abs.strip_prefix("/").unwrap_or(guest_abs);
    let dst = rootfs.join(rel);
    if dst.symlink_metadata().is_ok() {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir `{}`: {e}", parent.display()))?;
    }
    fs::copy(host_src, &dst).map_err(|e| {
        format!(
            "failed to copy `{}` -> `{}`: {e}",
            host_src.display(),
            dst.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let src_mode = fs::metadata(host_src)
            .map(|m| m.permissions().mode())
            .unwrap_or(0o644);
        let mode = if force_exec || (src_mode & 0o111) != 0 {
            0o755
        } else {
            0o644
        };
        fs::set_permissions(&dst, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("failed to chmod `{}`: {e}", dst.display()))?;
    }
    #[cfg(not(unix))]
    let _ = force_exec;
    Ok(())
}

pub(super) fn normalize_rootfs_dirs_and_count_files(rootfs: &Path) -> Result<usize, String> {
    let mut stack = vec![rootfs.to_path_buf()];
    let mut files = 0usize;
    while let Some(dir) = stack.pop() {
        set_dir_mode_0755(&dir)?;
        let rd =
            fs::read_dir(&dir).map_err(|e| format!("failed to read `{}`: {e}", dir.display()))?;
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if meta.file_type().is_file() {
                files += 1;
            }
        }
    }
    Ok(files)
}

pub(super) fn register_driver_layer_entries(
    entries: &[DriverLayerEntry],
    placed_libs: &mut BTreeMap<PathBuf, PathBuf>,
    ldd_inputs: &mut Vec<(PathBuf, bool)>,
) -> Result<(), String> {
    for entry in entries {
        record_lib_dest(placed_libs, &entry.guest_path, &entry.host_path)?;
        for link in &entry.symlinks {
            record_lib_dest(placed_libs, &link.guest_path, &entry.host_path)?;
        }
        ldd_inputs.push((entry.host_path.clone(), entry.required));
    }
    Ok(())
}

pub(super) fn resolve_ldd_closure<F>(
    ldd_inputs: &[(PathBuf, bool)],
    guest_lib_dir: &Path,
    placed_libs: &mut BTreeMap<PathBuf, PathBuf>,
    stop: &AtomicBool,
    mut run_ldd_fn: F,
) -> Result<Vec<(PathBuf, PathBuf)>, String>
where
    F: FnMut(&Path, bool) -> Result<Vec<PathBuf>, String>,
{
    let mut to_copy = Vec::new();
    for (input, require_resolved) in ldd_inputs {
        if stop.load(Ordering::Acquire) {
            return Err("interrupted by signal".to_owned());
        }
        for lib in run_ldd_fn(input, *require_resolved)? {
            let dest = guest_lib_dest_path(&lib, guest_lib_dir)?;
            if record_lib_dest(placed_libs, &dest, &lib)? {
                to_copy.push((lib, dest));
            }
        }
    }
    Ok(to_copy)
}

pub(super) fn assemble_guest_image(
    tmp_dir: &Path,
    driver: &str,
    workloads: &[GpuWorkload],
    host_argvs: &BTreeMap<GpuWorkload, Result<Vec<String>, String>>,
    stop: &AtomicBool,
) -> Result<AssembledGuestImage, String> {
    assemble_guest_image_with_extras(tmp_dir, driver, workloads, host_argvs, &[], stop)
}

pub(crate) fn assemble_ckpt_guest_image(
    tmp_dir: &Path,
    driver: &str,
    ckpt_bin: &Path,
    helper_bin: &Path,
    ptx_file: Option<&Path>,
    stop: &AtomicBool,
) -> Result<AssembledGuestImage, String> {
    let mut host_argvs = BTreeMap::new();
    host_argvs.insert(
        GpuWorkload::CkptCycle,
        Ok(vec![
            ckpt_bin.display().to_string(),
            "cycle".to_owned(),
            helper_bin.display().to_string(),
        ]),
    );
    let mut extras = Vec::new();
    if let Some(ptx) = ptx_file {
        extras.push((ptx, "/bench/ckpt_kernel.ptx"));
    }
    assemble_guest_image_with_extras(
        tmp_dir,
        driver,
        &[GpuWorkload::CkptCycle],
        &host_argvs,
        &extras,
        stop,
    )
}

pub(super) fn assemble_guest_image_with_extras(
    tmp_dir: &Path,
    driver: &str,
    workloads: &[GpuWorkload],
    host_argvs: &BTreeMap<GpuWorkload, Result<Vec<String>, String>>,
    extra_data_files: &[(&Path, &str)],
    stop: &AtomicBool,
) -> Result<AssembledGuestImage, String> {
    let image_bin = resolve_sibling_bin(None, "rvisor-image")
        .ok_or_else(|| "rvisor-image binary not found beside rvisor-bench".to_owned())?;
    let arch = DriverLayerArch::host_default()
        .ok_or_else(|| "unsupported host architecture for guest GPU image".to_owned())?;
    let guest_lib_dir = PathBuf::from(arch.default_guest_lib_dir());

    let rootfs = tmp_dir.join("guest-rootfs");
    let blob_dir = tmp_dir.join("blobs");
    fs::create_dir_all(&rootfs)
        .map_err(|e| format!("failed to create `{}`: {e}", rootfs.display()))?;
    fs::create_dir_all(&blob_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", blob_dir.display()))?;
    set_dir_mode_0755(&blob_dir)?;

    for sub in ["bench", "tmp", "proc", "dev", "sys", "etc"] {
        let p = rootfs.join(sub);
        fs::create_dir_all(&p).map_err(|e| format!("failed to create `{}`: {e}", p.display()))?;
    }

    let mut ldd_inputs: Vec<(PathBuf, bool)> = Vec::new();
    let mut first_guest_exe: Option<&'static str> = None;
    for &w in workloads {
        let Some(guest_exe) = guest_workload_path(w) else {
            continue;
        };
        if let Some(Ok(argv)) = host_argvs.get(&w)
            && let Some(host_exe) = argv.first()
        {
            let host_path = Path::new(host_exe);
            copy_deref_to_rootfs(host_path, &rootfs, Path::new(guest_exe), true)?;
            ldd_inputs.push((host_path.to_path_buf(), true));
            if w == GpuWorkload::CkptCycle
                && let Some(host_helper) = argv.get(2)
            {
                let helper_path = Path::new(host_helper);
                copy_deref_to_rootfs(
                    helper_path,
                    &rootfs,
                    Path::new(GUEST_CKPT_HELPER_PATH),
                    true,
                )?;
                ldd_inputs.push((helper_path.to_path_buf(), true));
            }
            if first_guest_exe.is_none() {
                first_guest_exe = Some(guest_exe);
            }
        }
    }
    let first_guest_exe = first_guest_exe
        .ok_or_else(|| "no supported ELF workload available to assemble guest image".to_owned())?;

    for &(host_path, guest_path) in extra_data_files {
        copy_deref_to_rootfs(host_path, &rootfs, Path::new(guest_path), false)?;
    }

    let mut dl_cfg = DriverLayerConfig::new("/", driver, arch, CapabilityMask::DEFAULT_COMPUTE);
    dl_cfg.extra_host_lib_dirs = discover_extra_nvidia_lib_dirs();
    let manifest = DriverLayerManifest::discover(&dl_cfg)
        .map_err(|e| format!("failed to discover host NVIDIA userspace for {driver}: {e}"))?;
    manifest
        .materialize(&rootfs, MaterializeMode::HardlinkOrCopy)
        .map_err(|e| format!("failed to materialize NVIDIA userspace layer: {e}"))?;

    let mut placed_libs: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    register_driver_layer_entries(&manifest.entries, &mut placed_libs, &mut ldd_inputs)?;

    for (lib, dest) in
        resolve_ldd_closure(&ldd_inputs, &guest_lib_dir, &mut placed_libs, stop, run_ldd)?
    {
        copy_deref_to_rootfs(&lib, &rootfs, &dest, false)?;
    }

    let file_count = normalize_rootfs_dirs_and_count_files(&rootfs)?;

    let mut import_cmd = Command::new(&image_bin);
    import_cmd
        .arg("import")
        .arg(&rootfs)
        .args(["--format", "dir", "--blob-dir"])
        .arg(&blob_dir)
        .args(["--", first_guest_exe]);
    let (stdout, stderr, _) =
        run_cmd_capture_both(import_cmd, Duration::from_secs(180), stop, false, || {})
            .map_err(|e| format!("rvisor-image import failed: {e}"))?;
    let image_id = parse_rvisor_image_id(&stdout).ok_or_else(|| {
        format!(
            "rvisor-image import did not print image_id (stdout={:?}, stderr={:?})",
            stdout.trim(),
            stderr.trim()
        )
    })?;

    Ok(AssembledGuestImage {
        rootfs,
        blob_dir,
        image_id,
        file_count,
        driver_entries: manifest.entries.len(),
    })
}
