use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_warden_gpu::abi::{DriverAbi, DriverSupportStatus, DriverVersion};
use rvisor_warden_gpu::inventory::{DeviceNode, NvidiaGpu, NvidiaHost, host_gpu_inventory};
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::scrub::GpuSlotKey;

use super::GpuBrokerManager;
use super::reconcile::cgroup_name_for_job;
use super::types::{
    ACCESS_READ, ACCESS_WRITE, DeviceRule, GpuBrokerError, GpuBrokerHandle,
    PersistedGpuBrokerRecord, WardenGpuFlags,
};

/// Map a host NVIDIA driver version string (from `/proc/driver/nvidia/version`) to a
/// qualified ABI profile version string accepted by `rvisor-warden --nvidia-driver <version>`.
pub fn resolve_nvidia_driver_profile(host_version: &str) -> Result<String, GpuBrokerError> {
    let parsed = DriverVersion::parse(host_version).map_err(|err| {
        GpuBrokerError::UnsupportedDriverVersion {
            version: host_version.to_owned(),
            reason: err.to_string(),
        }
    })?;

    if let Ok(abi) = DriverAbi::for_version(parsed, false) {
        return Ok(abi.version().to_string());
    }

    if let Ok(abi) = DriverAbi::for_version(parsed, true) {
        let profile = abi.profile();
        if let Some(supported) = DriverAbi::version_nodes()
            .iter()
            .find(|n| n.profile == profile && n.status == DriverSupportStatus::Supported)
        {
            return Ok(supported.version.to_string());
        }
    }

    if let Some(supported) = DriverAbi::supported_versions()
        .iter()
        .find(|v| v.major == parsed.major)
    {
        return Ok(supported.to_string());
    }

    Err(GpuBrokerError::UnsupportedDriverVersion {
        version: host_version.to_owned(),
        reason: format!(
            "no qualified ABI profile matches major branch {}",
            parsed.major
        ),
    })
}

fn validate_pci_bus_location(bus: &str) -> bool {
    let Some((domain, rest)) = bus.split_once(':') else {
        return false;
    };
    let Some((bus_part, rest)) = rest.split_once(':') else {
        return false;
    };
    let Some((slot, func)) = rest.split_once('.') else {
        return false;
    };
    u32::from_str_radix(domain, 16).is_ok()
        && u8::from_str_radix(bus_part, 16).is_ok()
        && u8::from_str_radix(slot, 16).is_ok()
        && u8::from_str_radix(func, 16).is_ok()
}

/// Format one `--nvidia-gpu` flag value matching `rvisor-warden` / `SandboxGpus` syntax:
/// `minor=<n>,id=<id>,uuid=GPU-<uuid>,pci=<dddd:bb:ss.f>[,pci-id=...][,vram=...][,model=...][,guest-uuid=GPU-<uuid>][,guest-pci=<dddd:bb:ss.f>][,mig=<gi>:<ci>][,mig-caps=<gi_cap>:<ci_cap>]`.
pub fn format_nvidia_gpu_spec(
    gpu: &NvidiaGpu,
    slot: &GpuSlotKey,
    guest_uuid: Option<GpuUuid>,
    guest_pci: Option<&str>,
) -> Result<String, GpuBrokerError> {
    if gpu.device.minor >= 255 {
        return Err(GpuBrokerError::MissingGpuMetadata {
            minor: gpu.device.minor,
            field: "minor (< 255)",
        });
    }
    if gpu.bus_location.is_empty() || !validate_pci_bus_location(&gpu.bus_location) {
        return Err(GpuBrokerError::MissingGpuMetadata {
            minor: gpu.device.minor,
            field: "pci",
        });
    }
    if let Some(gp) = guest_pci
        && (gp.is_empty() || !validate_pci_bus_location(gp))
    {
        return Err(GpuBrokerError::MissingGpuMetadata {
            minor: gpu.device.minor,
            field: "guest-pci",
        });
    }
    let rm_gpu_id = gpu.rm_gpu_id.unwrap_or(gpu.device.minor);
    let uuid = gpu.uuid.unwrap_or(slot.uuid);
    let mut spec = format!(
        "minor={},id={},uuid={},pci={}",
        gpu.device.minor, rm_gpu_id, uuid, gpu.bus_location
    );
    if let (Some(vendor), Some(device)) = (gpu.pci_vendor_id, gpu.pci_device_id)
        && device != 0
    {
        spec.push_str(&format!(",pci-id={vendor:04x}:{device:04x}"));
    }
    if let Some(vram) = gpu.vram_bytes {
        spec.push_str(&format!(",vram={vram}"));
    }
    if !gpu.model.is_empty() {
        let sanitized = gpu.model.replace(',', " ");
        spec.push_str(&format!(",model={sanitized}"));
    }
    if let Some(gu) = guest_uuid {
        spec.push_str(&format!(",guest-uuid={gu}"));
    }
    if let Some(gp) = guest_pci {
        spec.push_str(&format!(",guest-pci={gp}"));
    }
    if let (Some(gi), Some(ci)) = (slot.mig_gi_id, slot.mig_ci_id) {
        spec.push_str(&format!(",mig={gi}:{ci}"));
        if let Some(mig_slot) = gpu
            .mig_slots
            .iter()
            .find(|m| m.gi_id == gi && m.ci_id == ci)
            && mig_slot.gi_cap.minor > 0
            && mig_slot.ci_cap.minor > 0
            && mig_slot.gi_cap.minor != mig_slot.ci_cap.minor
        {
            spec.push_str(&format!(
                ",mig-caps={}:{}",
                mig_slot.gi_cap.minor, mig_slot.ci_cap.minor
            ));
        }
    }
    Ok(spec)
}

fn format_nvidia_gpu_flag(gpu: &NvidiaGpu, slot: &GpuSlotKey) -> Result<String, GpuBrokerError> {
    format_nvidia_gpu_spec(gpu, slot, None, None)
}

fn device_rules_for_nodes(nodes: &[DeviceNode]) -> Vec<DeviceRule> {
    nodes
        .iter()
        .map(|node| DeviceRule::char(node.major, node.minor, ACCESS_READ | ACCESS_WRITE))
        .collect()
}

fn check_nvidia_gpu_errors(nv: &NvidiaHost, slots: &[GpuSlotKey]) -> Result<(), GpuBrokerError> {
    if nv.gpu_errors.is_empty() {
        return Ok(());
    }
    for slot in slots {
        match nv.gpus.iter().find(|g| g.device.minor == slot.host_minor) {
            Some(gpu) => {
                if let Some(err_entry) = nv
                    .gpu_errors
                    .iter()
                    .find(|e| e.bus_location.eq_ignore_ascii_case(&gpu.bus_location))
                {
                    return Err(GpuBrokerError::GpuInErrorState {
                        detail: format!(
                            "slot {slot:?} ({}) listed in gpu_errors: {}",
                            err_entry.bus_location, err_entry.error
                        ),
                    });
                }
            }
            None => {
                let summary: Vec<String> = nv
                    .gpu_errors
                    .iter()
                    .map(|e| format!("{}: {}", e.bus_location, e.error))
                    .collect();
                return Err(GpuBrokerError::GpuInErrorState {
                    detail: format!(
                        "slot {slot:?} unavailable; host gpu_errors: {}",
                        summary.join("; ")
                    ),
                });
            }
        }
    }
    Ok(())
}

impl GpuBrokerManager {
    /// Alias for [`Self::prepare_and_spawn`] matching the supervisor lifecycle naming.
    pub fn spawn_for_job(
        &self,
        job_id: JobId,
        slots: &[GpuSlotKey],
    ) -> Result<GpuBrokerHandle, GpuBrokerError> {
        self.prepare_and_spawn(job_id, slots)
    }

    /// Cleanly stop/clean up any previous confined broker for `job_id` (waiting for
    /// child exit and cgroup teardown) and spawn a fresh confined broker for `slots`.
    ///
    /// Used when a warden launch fails before `Ready` so a retry always attaches to a
    /// freshly initialized broker.
    pub fn restart_for_job(
        &self,
        job_id: JobId,
        slots: &[GpuSlotKey],
    ) -> Result<GpuBrokerHandle, GpuBrokerError> {
        let _ = self.cleanup_job(job_id)?;
        self.prepare_and_spawn(job_id, slots)
    }

    /// Resolve host GPU inventory, create a per-job device cgroup, spawn an unprivileged
    /// `gpuio` broker inside it, wait for `READY`, persist its state, and return the handle
    /// plus exact `#489` [`WardenGpuFlags`].
    pub fn prepare_and_spawn(
        &self,
        job_id: JobId,
        slots: &[GpuSlotKey],
    ) -> Result<GpuBrokerHandle, GpuBrokerError> {
        if slots.is_empty() {
            return Err(GpuBrokerError::EmptySlots);
        }
        if self.config.broker_uid == 0 {
            return Err(GpuBrokerError::RootUidRefused);
        }

        let mut inventory = host_gpu_inventory(&self.config.sysfs_root).map_err(|e| {
            GpuBrokerError::InventoryRead(io::Error::new(
                e.kind(),
                format!("leased slots {slots:?}: {e}"),
            ))
        })?;

        let socket_path = self.socket_path(job_id);
        let nv = inventory
            .nvidia
            .as_mut()
            .ok_or_else(|| GpuBrokerError::GpuInErrorState {
                detail: format!(
                    "leased NVIDIA slot {:?} missing: current backend is {}",
                    slots[0],
                    if inventory.dxg.is_some() {
                        "DXG"
                    } else {
                        "absent"
                    }
                ),
            })?;
        check_nvidia_gpu_errors(nv, slots)?;
        // Best-effort RM driver enrichment (silently returns Ok(0) when /dev/nvidiactl is absent).
        let _ = nv.populate_driver_details();
        let current = nv.assignable_slots();
        for slot in slots {
            if !current.contains(slot) {
                return Err(GpuBrokerError::GpuInErrorState {
                    detail: format!(
                        "leased NVIDIA slot {slot:?} missing from current slots {current:?}"
                    ),
                });
            }
        }

        let driver_profile = resolve_nvidia_driver_profile(&nv.driver_version)?;
        let nodes = nv
            .broker_nodes(slots)
            .map_err(GpuBrokerError::BrokerNodes)?;

        let mut seen_minors = HashSet::new();
        let mut nvidia_gpus = Vec::new();
        let mut total_gpu_vram_mib: u64 = 0;
        let mut all_vram_known = !slots.is_empty();
        for slot in slots {
            if !seen_minors.insert(slot.host_minor) {
                continue;
            }
            let gpu = nv
                .gpus
                .iter()
                .find(|g| g.device.minor == slot.host_minor)
                .ok_or_else(|| {
                    GpuBrokerError::BrokerNodes(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("no GPU with minor {}", slot.host_minor),
                    ))
                })?;
            match gpu.vram_bytes {
                Some(bytes) if bytes > 0 => {
                    total_gpu_vram_mib =
                        total_gpu_vram_mib.saturating_add(bytes.div_ceil(1024 * 1024));
                }
                _ => {
                    all_vram_known = false;
                }
            }
            nvidia_gpus.push(format_nvidia_gpu_flag(gpu, slot)?);
        }
        if !all_vram_known {
            total_gpu_vram_mib = 0;
        }

        let is_checkpointable = slots
            .iter()
            .all(|s| s.mig_gi_id.is_none() && s.mig_ci_id.is_none());

        let warden_flags = WardenGpuFlags {
            broker_socket: socket_path.clone(),
            nvidia_driver: Some(driver_profile),
            nvidia_gpus,
            nvidia_dev_dir: None,
            nvidia_driver_layer: self.config.nvidia_driver_layer.clone(),
            dxg_adapters: Vec::new(),
        };
        let rules = device_rules_for_nodes(&nodes);
        let cgroup_name = cgroup_name_for_job(job_id);
        let cg = self
            .cgroup_factory
            .create(&self.config.cgroup_parent, &cgroup_name, &rules)
            .map_err(|source| GpuBrokerError::DeviceCgroupCreate {
                cgroup_name: cgroup_name.clone(),
                source,
            })?;
        let cgroup_path = cg.path().to_path_buf();

        let mut record = PersistedGpuBrokerRecord {
            job_id,
            cgroup_path: cgroup_path.clone(),
            socket_path: socket_path.clone(),
            pid: None,
        };
        if let Err(err) = self.persist_record(&record) {
            let _ = cg.remove();
            return Err(GpuBrokerError::StatePersistence(err));
        }
        // Remove any stale socket left over from an earlier attempt with the same JobId.
        let _ = fs::remove_file(&socket_path);

        let mut cmd = Command::new(&self.config.broker_binary);
        cmd.arg("--personality")
            .arg("gpuio")
            .arg("--socket")
            .arg(&socket_path)
            .arg("--job-id")
            .arg(job_id.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            cmd.uid(self.config.broker_uid);
            cmd.gid(self.config.broker_gid);
        }

        if let Err(source) = cg.confine(&mut cmd) {
            self.remove_record_file(job_id)
                .map_err(GpuBrokerError::StatePersistence)?;
            let _ = cg.remove();
            return Err(GpuBrokerError::DeviceCgroupConfine {
                cgroup_path,
                source,
            });
        }

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = cg.remove();
                self.remove_record_file(job_id)
                    .map_err(GpuBrokerError::StatePersistence)?;
                return Err(GpuBrokerError::SpawnFailed(err));
            }
        };

        let persisted_cg_path = cg.into_path();
        let pid = child.id();
        let ready = wait_for_broker_ready(&mut child, self.config.ready_timeout).and_then(|()| {
            record.pid = Some(pid);
            self.persist_record(&record)
                .map_err(GpuBrokerError::StatePersistence)
        });
        if let Err(err) = ready {
            self.teardown(job_id, persisted_cg_path, socket_path, Some(child))?;
            return Err(err);
        }

        self.active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job_id, child);

        Ok(GpuBrokerHandle {
            job_id,
            pid,
            cgroup_path: persisted_cg_path,
            socket_path,
            device_rules: rules,
            warden_flags,
            is_checkpointable,
            initial_gpu_bytes: 0,
            total_gpu_vram_mib,
        })
    }
}

enum ReadyEvent {
    Ready,
    StdoutEof,
    StderrEof(String),
}

fn wait_for_broker_ready(child: &mut Child, timeout: Duration) -> Result<(), GpuBrokerError> {
    let (tx, rx) = mpsc::channel();

    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        let _ = thread::Builder::new()
            .name("gpuio-ready-stdout".into())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if line.trim_start().starts_with("READY") {
                        let _ = tx_out.send(ReadyEvent::Ready);
                        return;
                    }
                }
                let _ = tx_out.send(ReadyEvent::StdoutEof);
            });
    } else {
        let _ = tx.send(ReadyEvent::StdoutEof);
    }

    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx;
        let _ = thread::Builder::new()
            .name("gpuio-ready-stderr".into())
            .spawn(move || {
                let reader = BufReader::new(stderr);
                let mut collected = String::new();
                for line in reader.lines().map_while(Result::ok) {
                    if line.trim_start().starts_with("READY") {
                        let _ = tx_err.send(ReadyEvent::Ready);
                        return;
                    }
                    if collected.len() < 4096 {
                        if !collected.is_empty() {
                            collected.push('\n');
                        }
                        collected.push_str(&line);
                    }
                }
                let _ = tx_err.send(ReadyEvent::StderrEof(collected));
            });
    } else {
        let _ = tx.send(ReadyEvent::StderrEof(String::new()));
    }

    let deadline = Instant::now() + timeout;
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut stderr_buf = String::new();

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(GpuBrokerError::BrokerReadyTimeout {
                timeout,
                stderr: stderr_buf,
            });
        }
        let remaining = deadline.saturating_duration_since(now);
        match rx.recv_timeout(remaining) {
            Ok(ReadyEvent::Ready) => return Ok(()),
            Ok(ReadyEvent::StdoutEof) => {
                stdout_eof = true;
                if stdout_eof && stderr_eof {
                    let status = child.try_wait().ok().flatten().and_then(|s| s.code());
                    return Err(GpuBrokerError::BrokerExitedBeforeReady {
                        status,
                        stderr: stderr_buf,
                    });
                }
            }
            Ok(ReadyEvent::StderrEof(s)) => {
                stderr_eof = true;
                stderr_buf = s;
                if stdout_eof && stderr_eof {
                    let status = child.try_wait().ok().flatten().and_then(|s| s.code());
                    return Err(GpuBrokerError::BrokerExitedBeforeReady {
                        status,
                        stderr: stderr_buf,
                    });
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(GpuBrokerError::BrokerReadyTimeout {
                    timeout,
                    stderr: stderr_buf,
                });
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let status = child.try_wait().ok().flatten().and_then(|s| s.code());
                return Err(GpuBrokerError::BrokerExitedBeforeReady {
                    status,
                    stderr: stderr_buf,
                });
            }
        }
    }
}
