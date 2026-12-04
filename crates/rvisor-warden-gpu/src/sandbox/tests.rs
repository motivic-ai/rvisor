use std::fs;
use std::path::{Path, PathBuf};

use crate::driver_layer::{DriverLayerArch, MaterializeMode};
use crate::dxg::WinLuid;
use crate::inventory::parse_gpu_uuid;
use crate::nvidia::PciLocation;

use super::{GpuFlags, SandboxDevices, SandboxGpus};

fn flags(pairs: &[(&str, &str)]) -> Result<Option<SandboxGpus>, String> {
    let mut f = GpuFlags::default();
    for (k, v) in pairs {
        f.set(k, (*v).to_owned())?;
    }
    f.resolve()
}

const UUID: &str = "GPU-01020304-0506-0708-090a-0b0c0d0e0f10";
const UUID2: &str = "GPU-11121314-1516-1718-191a-1b1c1d1e1f20";
const GUEST_UUID: &str = "GPU-a1a2a3a4-a5a6-a7a8-a9aa-abacadaeafb0";
const GUEST_UUID2: &str = "GPU-b1b2b3b4-b5b6-b7b8-b9ba-bbbcbdbebfc0";
const MIG_UUID: &str = "MIG-c1c2c3c4-c5c6-c7c8-c9ca-cbcccdcecfd0";

#[test]
fn no_gpu_flags_means_no_gpus() {
    assert_eq!(flags(&[]), Ok(None));
}

#[test]
fn nvidia_gpu_spec_parses_every_field() {
    let spec = format!(
        "minor=3,id=0x300,uuid={UUID},pci=0000:03:00.0,pci-id=10de:2b85,vram=34359738368,model=RTX"
    );
    let got = flags(&[
        ("--gpu-broker", "/run/b.sock"),
        ("--nvidia-driver", "580.196.11"),
        ("--nvidia-gpu", &spec),
        ("--nvidia-dev-dir", "/host/dev/"),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(got.driver_layer(), None);
    let SandboxDevices::Nvidia {
        driver,
        dev_dir,
        driver_layer,
        gpus,
    } = got.devices
    else {
        panic!("expected NVIDIA devices");
    };
    assert_eq!(
        (driver.as_str(), dev_dir.as_str(), driver_layer),
        ("580.196.11", "/host/dev", None)
    );
    let g = &gpus[0];
    assert_eq!((g.host_minor, g.host_gpu_id, g.pci_bus), (3, 0x300, 3));
    assert_eq!((g.pci_vendor_id, g.pci_device_id), (0x10DE, 0x2B85));
    assert_eq!(g.uuid.0[0], 1);
    assert_eq!(
        (g.total_vram_bytes, g.model_name.as_str()),
        (32 << 30, "RTX")
    );
    assert_eq!(g.guest_uuid, None);
    assert_eq!(g.guest_pci, None);
    assert_eq!(g.mig_slice, None);
}

#[test]
fn nvidia_gpu_spec_parses_guest_uuid_guest_pci_mig_and_driver_layer() {
    let spec0 = format!(
        "minor=3,id=0x300,uuid={UUID},pci=0000:03:00.0,vram=10737418240,guest-uuid={GUEST_UUID},guest-pci=0000:00:01.0,mig=1:2"
    );
    let spec1 = format!(
        "minor=4,id=0x400,uuid={UUID2},pci=0000:04:00.0,guest-uuid={GUEST_UUID2},guest-pci=0000:00:02.1,mig=3:0:{MIG_UUID},mig-caps=21:22"
    );
    let got = flags(&[
        ("--gpu-broker", "/run/b.sock"),
        ("--nvidia-driver", "580.196.11"),
        ("--nvidia-driver-layer", "/var/lib/rvisor/driver-layer/"),
        ("--nvidia-gpu", &spec0),
        ("--nvidia-gpu", &spec1),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(
        got.driver_layer(),
        Some(Path::new("/var/lib/rvisor/driver-layer"))
    );
    let SandboxDevices::Nvidia {
        driver_layer, gpus, ..
    } = got.devices
    else {
        panic!("expected NVIDIA devices");
    };
    assert_eq!(
        driver_layer,
        Some(PathBuf::from("/var/lib/rvisor/driver-layer"))
    );
    assert_eq!(gpus.len(), 2);

    let g0 = &gpus[0];
    assert_eq!(g0.guest_uuid, parse_gpu_uuid(GUEST_UUID));
    assert_eq!(
        g0.guest_pci,
        Some(PciLocation {
            domain: 0,
            bus: 0,
            slot: 1,
            function: 0,
        })
    );
    let m0 = g0.mig_slice.as_ref().expect("mig slice 0");
    assert_eq!((m0.gi_id, m0.ci_id), (1, 2));
    assert_eq!((m0.gi_cap_minor, m0.ci_cap_minor), (0, 0));
    assert_eq!(m0.mig_uuid, parse_gpu_uuid(GUEST_UUID).unwrap());
    assert_eq!(m0.memory_bytes, 10 << 30);

    let g1 = &gpus[1];
    assert_eq!(g1.guest_uuid, parse_gpu_uuid(GUEST_UUID2));
    assert_eq!(
        g1.guest_pci,
        Some(PciLocation {
            domain: 0,
            bus: 0,
            slot: 2,
            function: 1,
        })
    );
    let m1 = g1.mig_slice.as_ref().expect("mig slice 1");
    assert_eq!((m1.gi_id, m1.ci_id), (3, 0));
    assert_eq!((m1.gi_cap_minor, m1.ci_cap_minor), (21, 22));
    assert_eq!(m1.mig_uuid.0[0], 0xc1);
}

#[test]
fn driver_layer_root_path_is_preserved() {
    let spec = format!("minor=0,id=1,uuid={UUID},pci=0000:01:00.0");
    let got = flags(&[
        ("--gpu-broker", "/b"),
        ("--nvidia-driver", "580.196.11"),
        ("--nvidia-driver-layer", "/"),
        ("--nvidia-gpu", &spec),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(got.driver_layer(), Some(Path::new("/")));
}

#[test]
fn dxg_adapter_parses_high_then_low() {
    let got = flags(&[("--gpu-broker", "/b"), ("--dxg-adapter", "1:abc")])
        .unwrap()
        .unwrap();
    assert_eq!(got.driver_layer(), None);
    assert_eq!(
        got.devices,
        SandboxDevices::Dxg {
            adapters: vec![WinLuid::new(0xABC, 1)]
        }
    );
}

#[test]
fn inconsistent_gpu_flags_are_refused() {
    let gpu = |minor: u32, id: u32, uuid_tail: u8| {
        format!(
            "minor={minor},id={id},uuid={}{uuid_tail:02x},pci=0000:01:00.0",
            &UUID[..UUID.len() - 2]
        )
    };
    let (g0, g1) = (gpu(0, 1, 0x10), gpu(1, 2, 0x11));
    let nv = |extra: &[(&str, &str)]| {
        let mut v = vec![("--gpu-broker", "/b"), ("--nvidia-driver", "580.196.11")];
        v.extend_from_slice(extra);
        flags(&v)
    };
    assert!(
        nv(&[("--nvidia-gpu", &g0), ("--nvidia-gpu", &g1)])
            .unwrap()
            .is_some()
    );

    let refused = |got: Result<Option<SandboxGpus>, String>, want: &str| {
        let err = got.expect_err(want);
        assert!(err.contains(want), "{err:?} does not say {want:?}");
    };
    refused(flags(&[("--nvidia-gpu", &g0)]), "need `--gpu-broker");
    refused(
        flags(&[("--nvidia-driver-layer", "/opt/nv")]),
        "need `--gpu-broker",
    );
    refused(flags(&[("--gpu-broker", "/b")]), "needs `--nvidia-gpu` or");
    refused(
        flags(&[("--gpu-broker", "/b"), ("--nvidia-gpu", &g0)]),
        "needs `--nvidia-driver",
    );
    refused(
        flags(&[
            ("--gpu-broker", "/b"),
            ("--nvidia-driver", "1.2.3"),
            ("--nvidia-gpu", &g0),
        ]),
        "--nvidia-driver",
    );
    refused(nv(&[]), "at least one");
    refused(
        nv(&[("--nvidia-gpu", &g0), ("--nvidia-gpu", &g0)]),
        "minor 0 given twice",
    );
    refused(
        nv(&[("--nvidia-gpu", &g0), ("--nvidia-gpu", &gpu(1, 1, 0x11))]),
        "id 0x1 given twice",
    );
    refused(
        nv(&[("--nvidia-gpu", &g0), ("--nvidia-gpu", &gpu(1, 2, 0x10))]),
        "a uuid given twice",
    );
    // Duplicate guest-uuid across entries.
    refused(
        nv(&[
            ("--nvidia-gpu", &format!("{g0},guest-uuid={GUEST_UUID}")),
            ("--nvidia-gpu", &format!("{g1},guest-uuid={GUEST_UUID}")),
        ]),
        "a guest-uuid given twice",
    );
    // guest-uuid colliding with another GPU's effective (host) UUID.
    refused(
        nv(&[
            ("--nvidia-gpu", &g0),
            ("--nvidia-gpu", &format!("{g1},guest-uuid={UUID}")),
        ]),
        "guest-visible UUID collides",
    );
    // Duplicate guest-pci across entries.
    refused(
        nv(&[
            ("--nvidia-gpu", &format!("{g0},guest-pci=0000:00:01.0")),
            ("--nvidia-gpu", &format!("{g1},guest-pci=0000:00:01.0")),
        ]),
        "a guest-pci given twice",
    );
    // Malformed guest-uuid, guest-pci, mig.
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},guest-uuid=not-a-uuid"))]),
        "bad guest-uuid",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},guest-pci=0000:zz:00.0"))]),
        "bad guest-pci",
    );
    refused(nv(&[("--nvidia-gpu", &format!("{g0},mig=1"))]), "bad mig");
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},mig=1:2:bad-uuid"))]),
        "bad mig",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},mig=1:2:{MIG_UUID}:extra"))]),
        "bad mig",
    );
    // mig-caps validation: requires mig, non-zero distinct minors, no cross-GPU reuse.
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},mig-caps=12:13"))]),
        "`mig-caps` requires `mig`",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=0:13"))]),
        "bad mig-caps",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=12:0"))]),
        "bad mig-caps",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=12:12"))]),
        "bad mig-caps",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=012:13"))]),
        "bad mig-caps",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=12:13:14"))]),
        "bad mig-caps",
    );
    refused(
        nv(&[
            ("--nvidia-gpu", &format!("{g0},mig=1:0,mig-caps=12:13")),
            ("--nvidia-gpu", &format!("{g1},mig=2:0,mig-caps=13:14")),
        ]),
        "mig-cap minor 13 given twice",
    );
    // Duplicate MIG UUID across two GPUs must be rejected.
    refused(
        nv(&[
            ("--nvidia-gpu", &format!("{g0},mig=1:0:{MIG_UUID}")),
            ("--nvidia-gpu", &format!("{g1},mig=2:0:{MIG_UUID}")),
        ]),
        "guest-visible UUID collides",
    );
    // MIG UUID colliding with another GPU's guest-uuid must be rejected.
    let mig_as_gpu_uuid = MIG_UUID.replacen("MIG-", "GPU-", 1);
    refused(
        nv(&[
            ("--nvidia-gpu", &format!("{g0},mig=1:0:{MIG_UUID}")),
            (
                "--nvidia-gpu",
                &format!("{g1},guest-uuid={mig_as_gpu_uuid}"),
            ),
        ]),
        "guest-visible UUID collides",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},minor=7"))]),
        "key `minor` given twice",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("minor=0,id=1,uuid={UUID}"))]),
        "needs minor=",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},pci-id=10de:0"))]),
        "bad pci-id",
    );
    refused(
        nv(&[("--nvidia-gpu", &format!("{g0},bogus=1"))]),
        "unknown key",
    );
    let many: Vec<String> = (0..33).map(|i| gpu(i, i + 1, i as u8)).collect();
    let many: Vec<(&str, &str)> = many.iter().map(|g| ("--nvidia-gpu", g.as_str())).collect();
    refused(nv(&many), "at most 32");
    assert!(nv(&many[..32]).unwrap().is_some());
    refused(
        nv(&[("--nvidia-gpu", &g0), ("--dxg-adapter", "0:1")]),
        "not both",
    );
    refused(
        flags(&[
            ("--gpu-broker", "/b"),
            ("--dxg-adapter", "0:1"),
            ("--nvidia-driver-layer", "/opt/nv"),
        ]),
        "not both",
    );
    refused(
        nv(&[("--nvidia-gpu", &g0), ("--nvidia-dev-dir", "dev")]),
        "absolute",
    );
    refused(
        nv(&[
            ("--nvidia-gpu", &g0),
            ("--nvidia-driver-layer", "rel/layer"),
        ]),
        "absolute",
    );
    refused(
        nv(&[
            ("--nvidia-gpu", &g0),
            ("--nvidia-driver-layer", "/a"),
            ("--nvidia-driver-layer", "/b"),
        ]),
        "duplicate flag",
    );
    refused(
        flags(&[("--gpu-broker", "/b"), ("--dxg-adapter", "zz")]),
        "expected <high>:<low>",
    );
    refused(
        flags(&[
            ("--gpu-broker", "/b"),
            ("--dxg-adapter", "0:1"),
            ("--dxg-adapter", "0:01"),
        ]),
        "given twice",
    );
    refused(
        flags(&[("--gpu-broker", "/b"), ("--gpu-broker", "/c")]),
        "duplicate flag",
    );
    refused(flags(&[("--gpu-broker", "")]), "needs a value");
}

#[test]
fn validate_and_stage_driver_layer_wrappers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    let Some(arch) = DriverLayerArch::host_default() else {
        return;
    };
    let src_root = root.join("host");
    let lib_dir = src_root.join(arch.default_host_lib_dirs()[0]);
    let bin_dir = src_root.join(DriverLayerArch::default_host_bin_dirs()[0]);
    fs::create_dir_all(&lib_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    // Minimal valid ELF64 ET_DYN header matching host arch.
    let mut elf = vec![0u8; 64];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2; // ELFCLASS64
    elf[5] = 1; // ELFDATA2LSB
    elf[6] = 1; // EV_CURRENT
    elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    elf[18..20].copy_from_slice(&arch.elf_machine().to_le_bytes());
    fs::write(lib_dir.join("libcuda.so.580.196.11"), &elf).unwrap();
    fs::write(lib_dir.join("libnvidia-ml.so.580.196.11"), &elf).unwrap();
    fs::write(bin_dir.join("nvidia-smi"), &elf).unwrap();

    let spec = format!("minor=0,id=1,uuid={UUID},pci=0000:01:00.0");
    let sandbox = flags(&[
        ("--gpu-broker", "/b"),
        ("--nvidia-driver", "580.196.11"),
        ("--nvidia-driver-layer", src_root.to_str().unwrap()),
        ("--nvidia-gpu", &spec),
    ])
    .unwrap()
    .unwrap();

    let manifest = sandbox
        .validate_driver_layer()
        .expect("validate driver layer")
        .expect("Some(manifest)");
    assert_eq!(manifest.driver_version, "580.196.11");
    assert!(manifest.entries.iter().any(|e| e.name == "libcuda.so"));

    let staged = root.join("staged");
    sandbox
        .stage_driver_layer(&staged, MaterializeMode::Copy)
        .expect("stage driver layer")
        .expect("Some(manifest)");
    let expected_lib = staged
        .join(arch.default_guest_lib_dir().trim_start_matches('/'))
        .join("libcuda.so.580.196.11");
    assert!(expected_lib.is_file());
}

#[cfg(target_os = "linux")]
#[test]
fn abandon_closes_installed_dxg_connection() {
    use std::sync::Arc;
    use std::thread;

    use rvisor_warden_gpuio::{BrokerConfig, BrokerError, BrokerServer};

    use super::InstalledSandboxGpus;
    use crate::broker_transport::GpuioBrokerTransport;
    use crate::dxg::DxgProxy;

    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("broker.sock");
    let server = BrokerServer::bind(BrokerConfig::new(&socket)).unwrap();
    let shutdown = server.shutdown_handle();
    let broker = thread::spawn(move || server.run());
    let replies = GpuioBrokerTransport::attach_active(&socket).map(|transport| {
        let installed =
            InstalledSandboxGpus::from_dxg_for_test(Arc::new(DxgProxy::new(transport, vec![])));
        let client = installed.dxg_proxy().unwrap().broker().client();
        let before = client.ping(1);
        installed.abandon_broker();
        (before, client.ping(2))
    });
    shutdown.shutdown();
    broker.join().unwrap().unwrap();
    assert_eq!(replies.unwrap(), (Ok(1), Err(BrokerError::Closed)));
}
