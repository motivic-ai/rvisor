use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use rvisor_protocol::JobId;
use rvisor_warden_gpu::inventory::{DeviceNode, MigSlot, NvidiaGpu, parse_gpu_uuid};
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::sandbox::{GpuFlags, SandboxDevices};
use rvisor_warden_gpu::scrub::GpuSlotKey;

use super::reconcile::cgroup_name_for_job;
use super::*;

fn sample_gpu(minor: u32, uuid: GpuUuid) -> NvidiaGpu {
    NvidiaGpu {
        bus_location: "0000:01:00.0".into(),
        model: "NVIDIA H100 80GB HBM3".into(),
        uuid: Some(uuid),
        pci_vendor_id: Some(0x10de),
        pci_device_id: Some(0x2330),
        pci_subsystem_vendor_id: None,
        pci_subsystem_device_id: None,
        vram_bytes: Some(80 * 1024 * 1024 * 1024),
        rm_gpu_id: Some(0x100),
        numa_node: None,
        local_cpulist: None,
        pci_root_complex: None,
        pci_switch_path: Vec::new(),
        nvlink_active_links: 0,
        fabric_probe: None,
        excluded: false,
        device: DeviceNode {
            path: PathBuf::from(format!("/dev/nvidia{minor}")),
            major: 195,
            minor,
            present: true,
        },
        caps: Vec::new(),
        mig_slots: Vec::new(),
    }
}

#[test]
fn warden_gpu_flags_format_mig_guest_identity_and_driver_layer() {
    let host_uuid = parse_gpu_uuid("GPU-11111111-2222-3333-4444-555555555555").unwrap();
    let guest_uuid = parse_gpu_uuid("GPU-a1a2a3a4-a5a6-a7a8-a9aa-abacadaeafb0").unwrap();
    let gpu = sample_gpu(0, host_uuid);
    let mig_slot = GpuSlotKey::mig_slice(0, host_uuid, 2, 1);

    let spec = format_nvidia_gpu_spec(&gpu, &mig_slot, Some(guest_uuid), Some("0000:00:04.0"))
        .expect("format mig spec");
    assert!(spec.contains("pci=0000:01:00.0"), "{spec}");
    assert!(
        spec.contains("guest-uuid=GPU-a1a2a3a4-a5a6-a7a8-a9aa-abacadaeafb0"),
        "{spec}"
    );
    assert!(spec.contains("guest-pci=0000:00:04.0"), "{spec}");
    assert!(spec.contains("mig=2:1"), "{spec}");

    let warden_flags = WardenGpuFlags {
        broker_socket: PathBuf::from("/run/rvisor/gpuio.sock"),
        nvidia_driver: Some("580.196.11".into()),
        nvidia_gpus: vec![spec],
        nvidia_dev_dir: None,
        nvidia_driver_layer: Some(PathBuf::from("/var/lib/rvisor/nvidia-580")),
        dxg_adapters: Vec::new(),
    };
    let args = warden_flags.to_args();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--nvidia-driver-layer" && w[1] == "/var/lib/rvisor/nvidia-580"),
        "missing --nvidia-driver-layer in {args:?}"
    );

    let mut parsed = GpuFlags::default();
    for pair in args.as_chunks::<2>().0 {
        parsed.set(&pair[0], pair[1].clone()).unwrap();
    }
    let resolved = parsed.resolve().unwrap().unwrap();
    assert_eq!(
        resolved.driver_layer(),
        Some(Path::new("/var/lib/rvisor/nvidia-580"))
    );
    let SandboxDevices::Nvidia { gpus, .. } = resolved.devices else {
        panic!("expected NVIDIA devices");
    };
    assert_eq!(gpus.len(), 1);
    assert_eq!(gpus[0].guest_uuid, Some(guest_uuid));
    let gp = gpus[0].guest_pci.expect("guest_pci");
    assert_eq!((gp.domain, gp.bus, gp.slot, gp.function), (0, 0, 4, 0));
    let mig = gpus[0].mig_slice.as_ref().expect("mig_slice");
    assert_eq!((mig.gi_id, mig.ci_id), (2, 1));
}

#[test]
fn format_nvidia_gpu_spec_emits_mig_caps_when_valid_and_omits_when_invalid() {
    let host_uuid = parse_gpu_uuid("GPU-11111111-2222-3333-4444-555555555555").unwrap();
    let mut gpu = sample_gpu(0, host_uuid);
    gpu.mig_slots = vec![
        MigSlot {
            gi_id: 2,
            ci_id: 1,
            gi_cap: DeviceNode {
                path: PathBuf::from("/dev/nvidia-caps/nvidia-cap12"),
                major: 235,
                minor: 12,
                present: true,
            },
            ci_cap: DeviceNode {
                path: PathBuf::from("/dev/nvidia-caps/nvidia-cap13"),
                major: 235,
                minor: 13,
                present: true,
            },
        },
        // Invalid: zero minor
        MigSlot {
            gi_id: 3,
            ci_id: 0,
            gi_cap: DeviceNode {
                path: PathBuf::from("/dev/nvidia-caps/nvidia-cap0"),
                major: 235,
                minor: 0,
                present: true,
            },
            ci_cap: DeviceNode {
                path: PathBuf::from("/dev/nvidia-caps/nvidia-cap14"),
                major: 235,
                minor: 14,
                present: true,
            },
        },
        // Invalid: equal gi_cap and ci_cap minors
        MigSlot {
            gi_id: 4,
            ci_id: 0,
            gi_cap: DeviceNode {
                path: PathBuf::from("/dev/nvidia-caps/nvidia-cap15"),
                major: 235,
                minor: 15,
                present: true,
            },
            ci_cap: DeviceNode {
                path: PathBuf::from("/dev/nvidia-caps/nvidia-cap15"),
                major: 235,
                minor: 15,
                present: true,
            },
        },
    ];

    let valid_slot = GpuSlotKey::mig_slice(0, host_uuid, 2, 1);
    let spec = format_nvidia_gpu_spec(&gpu, &valid_slot, None, None).unwrap();
    assert!(spec.contains(",mig=2:1,mig-caps=12:13"), "{spec}");

    // Verify `rvisor-warden-gpu`'s `GpuFlags` parser accepts and populates `gi_cap_minor`/`ci_cap_minor`.
    let mut parsed = GpuFlags::default();
    parsed
        .set("--gpu-broker", "/run/rvisor/gpuio.sock".into())
        .unwrap();
    parsed.set("--nvidia-driver", "580.196.11".into()).unwrap();
    parsed.set("--nvidia-gpu", spec).unwrap();
    let resolved = parsed.resolve().unwrap().unwrap();
    let SandboxDevices::Nvidia { gpus, .. } = resolved.devices else {
        panic!("expected NVIDIA devices");
    };
    let mig = gpus[0].mig_slice.as_ref().expect("mig_slice");
    assert_eq!((mig.gi_id, mig.ci_id), (2, 1));
    assert_eq!((mig.gi_cap_minor, mig.ci_cap_minor), (12, 13));

    // Zero minor -> omit mig-caps
    let zero_slot = GpuSlotKey::mig_slice(0, host_uuid, 3, 0);
    let spec_zero = format_nvidia_gpu_spec(&gpu, &zero_slot, None, None).unwrap();
    assert!(spec_zero.contains(",mig=3:0"), "{spec_zero}");
    assert!(!spec_zero.contains("mig-caps="), "{spec_zero}");

    // Identical minors -> omit mig-caps
    let dup_slot = GpuSlotKey::mig_slice(0, host_uuid, 4, 0);
    let spec_dup = format_nvidia_gpu_spec(&gpu, &dup_slot, None, None).unwrap();
    assert!(spec_dup.contains(",mig=4:0"), "{spec_dup}");
    assert!(!spec_dup.contains("mig-caps="), "{spec_dup}");

    // Unmatched MIG slice -> omit mig-caps
    let missing_slot = GpuSlotKey::mig_slice(0, host_uuid, 9, 9);
    let spec_missing = format_nvidia_gpu_spec(&gpu, &missing_slot, None, None).unwrap();
    assert!(spec_missing.contains(",mig=9:9"), "{spec_missing}");
    assert!(!spec_missing.contains("mig-caps="), "{spec_missing}");
}

#[test]
fn format_nvidia_gpu_spec_rejects_malformed_guest_pci() {
    let host_uuid = parse_gpu_uuid("GPU-11111111-2222-3333-4444-555555555555").unwrap();
    let gpu = sample_gpu(0, host_uuid);
    let slot = GpuSlotKey::whole_gpu(0, host_uuid);
    let err = format_nvidia_gpu_spec(&gpu, &slot, None, Some("not-a-pci")).unwrap_err();
    assert!(matches!(
        err,
        GpuBrokerError::MissingGpuMetadata {
            field: "guest-pci",
            ..
        }
    ));
}

#[test]
fn cleanup_job_with_corrupt_record_revokes_canonical_cgroup_and_keeps_error_and_record() {
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "rvisor-2480-corrupt-rec-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let cg_parent = root.join("cg");
    let state_dir = root.join("state");
    fs::create_dir_all(&cg_parent).unwrap();
    fs::create_dir_all(&state_dir).unwrap();

    let killed = Arc::new(StdMutex::new(Vec::<PathBuf>::new()));
    let removed = Arc::new(StdMutex::new(Vec::<PathBuf>::new()));

    #[derive(Debug)]
    struct RecordingCg {
        path: PathBuf,
        killed: Arc<StdMutex<Vec<PathBuf>>>,
        removed: Arc<StdMutex<Vec<PathBuf>>>,
    }
    impl DeviceCgroupHandle for RecordingCg {
        fn path(&self) -> &Path {
            &self.path
        }
        fn confine(&self, _: &mut Command) -> io::Result<()> {
            Ok(())
        }
        fn kill(&self) -> io::Result<()> {
            self.killed.lock().unwrap().push(self.path.clone());
            Ok(())
        }
        fn remove(self: Box<Self>) -> io::Result<()> {
            self.removed.lock().unwrap().push(self.path.clone());
            let _ = fs::remove_dir_all(&self.path);
            Ok(())
        }
        fn into_path(self: Box<Self>) -> PathBuf {
            self.path
        }
    }
    #[derive(Debug)]
    struct RecordingFactory {
        killed: Arc<StdMutex<Vec<PathBuf>>>,
        removed: Arc<StdMutex<Vec<PathBuf>>>,
    }
    impl DeviceCgroupFactory for RecordingFactory {
        fn create(
            &self,
            parent: &Path,
            name: &str,
            _: &[DeviceRule],
        ) -> io::Result<Box<dyn DeviceCgroupHandle>> {
            let p = parent.join(name);
            fs::create_dir_all(&p)?;
            Ok(Box::new(RecordingCg {
                path: p,
                killed: Arc::clone(&self.killed),
                removed: Arc::clone(&self.removed),
            }))
        }
        fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle> {
            Box::new(RecordingCg {
                path,
                killed: Arc::clone(&self.killed),
                removed: Arc::clone(&self.removed),
            })
        }
    }

    let cfg = GpuBrokerConfig::new(
        &cg_parent,
        &state_dir,
        PathBuf::from("/nonexistent/broker"),
        1000,
        1000,
    );
    let mgr = GpuBrokerManager::with_cgroup_factory(
        cfg,
        Arc::new(RecordingFactory {
            killed: Arc::clone(&killed),
            removed: Arc::clone(&removed),
        }),
    );

    let job_id = JobId::new(2, 55);
    let canonical_cg = cg_parent.join(cgroup_name_for_job(job_id));
    fs::create_dir_all(&canonical_cg).unwrap();
    let corrupt_record = mgr.record_path(job_id);
    fs::write(&corrupt_record, b"NOT A VALID RECORD\n").unwrap();
    let sock = mgr.socket_path(job_id);
    fs::write(&sock, b"stale").unwrap();

    let err = mgr.cleanup_job(job_id).unwrap_err();
    assert!(
        matches!(err, GpuBrokerError::StatePersistence(_)),
        "expected StatePersistence error, got {err:?}"
    );
    assert_eq!(
        *killed.lock().unwrap(),
        vec![canonical_cg.clone()],
        "canonical cgroup must be killed even when broker record is corrupt"
    );
    assert_eq!(
        *removed.lock().unwrap(),
        vec![canonical_cg.clone()],
        "canonical cgroup must be removed even when broker record is corrupt"
    );
    assert!(
        !canonical_cg.exists(),
        "canonical cgroup dir should be gone"
    );
    assert!(!sock.exists(), "canonical socket should be removed");
    assert!(
        corrupt_record.exists(),
        "corrupt broker record must stay on disk so recovery keeps the hold"
    );

    let _ = fs::remove_dir_all(&root);
}
