use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use rvisor_protocol::JobId;
use rvisor_warden_gpu::scrub::GpuSlotKey;
use rvisor_worker::{DeviceCgroupFactory, DeviceCgroupHandle, DeviceRule, GpuBrokerManager};

pub(crate) fn new_temp_dir(prefix: &str) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir");
    // Ensure non-root broker uid (e.g. nobody when CI runs as root) can traverse and execute.
    let _ = fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755));
    dir
}

/// Ensures any spawned fake brokers tracked by `manager` are cleaned up even if a test panics.
pub(crate) struct BrokerCleanupGuard {
    manager: Arc<GpuBrokerManager>,
    jobs: Vec<JobId>,
}

impl BrokerCleanupGuard {
    pub(crate) fn new(manager: Arc<GpuBrokerManager>) -> Self {
        Self {
            manager,
            jobs: Vec::new(),
        }
    }

    pub(crate) fn track(&mut self, job_id: JobId) {
        self.jobs.push(job_id);
    }
}

impl Drop for BrokerCleanupGuard {
    fn drop(&mut self) {
        for job_id in self.jobs.drain(..) {
            let _ = self.manager.cleanup_job(job_id);
        }
    }
}

pub(crate) fn non_root_uid_gid() -> (u32, u32) {
    let uid = Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(65534);
    let gid = Command::new("id")
        .arg("-g")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(65534);
    if uid == 0 { (65534, 65534) } else { (uid, gid) }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MockCgroupOp {
    Create {
        parent: PathBuf,
        name: String,
        rules: Vec<DeviceRule>,
    },
    Confine(PathBuf),
    Adopt(PathBuf),
    Kill(PathBuf),
    Remove(PathBuf),
}

#[derive(Debug, Default)]
struct MockCgroupState {
    ops: Vec<MockCgroupOp>,
    fail_create: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct MockCgroupFactory {
    state: Arc<Mutex<MockCgroupState>>,
}

impl MockCgroupFactory {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn failing_create(msg: &str) -> Self {
        let f = Self::new();
        f.state.lock().unwrap().fail_create = Some(msg.to_owned());
        f
    }

    pub(crate) fn ops(&self) -> Vec<MockCgroupOp> {
        self.state.lock().unwrap().ops.clone()
    }
}

#[derive(Debug)]
struct MockCgroupHandle {
    path: PathBuf,
    state: Arc<Mutex<MockCgroupState>>,
    released: bool,
}

impl DeviceCgroupHandle for MockCgroupHandle {
    fn path(&self) -> &Path {
        &self.path
    }

    fn confine(&self, _cmd: &mut Command) -> io::Result<()> {
        self.state
            .lock()
            .unwrap()
            .ops
            .push(MockCgroupOp::Confine(self.path.clone()));
        Ok(())
    }

    fn kill(&self) -> io::Result<()> {
        self.state
            .lock()
            .unwrap()
            .ops
            .push(MockCgroupOp::Kill(self.path.clone()));
        Ok(())
    }

    fn remove(mut self: Box<Self>) -> io::Result<()> {
        self.released = true;
        self.state
            .lock()
            .unwrap()
            .ops
            .push(MockCgroupOp::Remove(self.path.clone()));
        let _ = fs::remove_dir(&self.path);
        Ok(())
    }

    fn into_path(mut self: Box<Self>) -> PathBuf {
        self.released = true;
        self.path.clone()
    }
}

impl Drop for MockCgroupHandle {
    fn drop(&mut self) {
        if !self.released {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

impl DeviceCgroupFactory for MockCgroupFactory {
    fn create(
        &self,
        parent: &Path,
        name: &str,
        rules: &[DeviceRule],
    ) -> io::Result<Box<dyn DeviceCgroupHandle>> {
        let mut guard = self.state.lock().unwrap();
        if let Some(ref msg) = guard.fail_create {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg.clone()));
        }
        let path = parent.join(name);
        fs::create_dir_all(&path)?;
        guard.ops.push(MockCgroupOp::Create {
            parent: parent.to_path_buf(),
            name: name.to_owned(),
            rules: rules.to_vec(),
        });
        Ok(Box::new(MockCgroupHandle {
            path,
            state: Arc::clone(&self.state),
            released: false,
        }))
    }

    fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle> {
        self.state
            .lock()
            .unwrap()
            .ops
            .push(MockCgroupOp::Adopt(path.clone()));
        Box::new(MockCgroupHandle {
            path,
            state: Arc::clone(&self.state),
            released: true,
        })
    }
}

pub(crate) fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, contents).expect("write file");
}

pub(crate) fn write_fake_broker_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    assert!(
        Command::new("sh")
            .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
            .arg(&path)
            .arg(body)
            .status()
            .unwrap()
            .success()
    );
    path
}

pub(crate) fn setup_mock_nvidia_sysfs(
    root: &Path,
    include_errored_gpu: bool,
) -> (GpuSlotKey, GpuSlotKey) {
    write_file(
        &root.join("proc/devices"),
        "Character devices:\n195 nvidia\n236 nvidia-uvm\n510 nvidia-caps\n\nBlock devices:\n",
    );
    write_file(
        &root.join("proc/driver/nvidia/version"),
        "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.105.08  Release Build\n",
    );

    // Healthy GPU 0 (whole GPU)
    let uuid0_str = "GPU-11111111-2222-3333-4444-555555555555";
    write_file(
        &root.join("proc/driver/nvidia/gpus/0000:01:00.0/information"),
        &format!(
            "Model: \t\t NVIDIA H100 80GB HBM3\n\
             IRQ: \t\t 42\n\
             GPU UUID: \t {uuid0_str}\n\
             Video BIOS: \t 96.00.89.00.01\n\
             Bus Type: \t PCIe\n\
             DMA Size: \t 52 bits\n\
             DMA Mask: \t 0xfffffffffffff\n\
             Bus Location: \t 0000:01:00.0\n\
             Device Minor: \t 0\n\
             GPU Excluded: \t No\n"
        ),
    );
    write_file(
        &root.join("sys/bus/pci/devices/0000:01:00.0/vendor"),
        "0x10de\n",
    );
    write_file(
        &root.join("sys/bus/pci/devices/0000:01:00.0/device"),
        "0x2330\n",
    );

    // Healthy GPU 2 with MIG GI 1 / CI 0 capability nodes
    let uuid2_str = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    write_file(
        &root.join("proc/driver/nvidia/gpus/0000:02:00.0/information"),
        &format!(
            "Model: \t\t NVIDIA A100-SXM4-80GB\n\
             GPU UUID: \t {uuid2_str}\n\
             Bus Location: \t 0000:02:00.0\n\
             Device Minor: \t 2\n\
             GPU Excluded: \t No\n"
        ),
    );
    write_file(
        &root.join("sys/bus/pci/devices/0000:02:00.0/vendor"),
        "0x10de\n",
    );
    write_file(
        &root.join("sys/bus/pci/devices/0000:02:00.0/device"),
        "0x20b2\n",
    );
    write_file(
        &root.join("proc/driver/nvidia/capabilities/gpu2/mig/gi1/access"),
        "DeviceFileMinor: 12\nDeviceFileMode: 292\nDeviceFileModify: 0\n",
    );
    write_file(
        &root.join("proc/driver/nvidia/capabilities/gpu2/mig/gi1/ci0/access"),
        "DeviceFileMinor: 13\nDeviceFileMode: 292\nDeviceFileModify: 0\n",
    );

    if include_errored_gpu {
        // Directory with malformed/empty `information` -> lands in `inventory.gpu_errors`.
        write_file(
            &root.join("proc/driver/nvidia/gpus/0000:03:00.0/information"),
            "",
        );
    }

    let uuid0 = rvisor_warden_gpu::inventory::parse_gpu_uuid(uuid0_str).unwrap();
    let uuid2 = rvisor_warden_gpu::inventory::parse_gpu_uuid(uuid2_str).unwrap();
    (
        GpuSlotKey::whole_gpu(0, uuid0),
        GpuSlotKey::mig_slice(2, uuid2, 1, 0),
    )
}
