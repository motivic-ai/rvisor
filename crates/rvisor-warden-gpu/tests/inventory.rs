#![forbid(unsafe_code)]

//! Host GPU inventory parsed from fixture trees (formats from the NVIDIA open kernel module
//! 580.105.08 `nv-procfs.c` / `nv-caps.c` `seq_printf` calls) and, where present, the live host.

use std::fs;
use std::path::Path;

use rvisor_protocol::{
    GpuClass, GpuSlotClass, HostArch, HostProbe, JoinRequest, MAX_GPU_CLASS_STRING_LEN,
    MAX_GPU_SLOT_CLASSES, PROTOCOL_VERSION, WorkerMessage,
};
use rvisor_warden_gpu::inventory::{
    DeviceNode, GpuSlotDetail, MigSlot, NVIDIA_MAJOR, host_gpu_inventory, parse_char_majors,
    parse_driver_version, parse_gpu_uuid, parse_misc_minor,
};
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::scrub::GpuSlotKey;
#[cfg(target_os = "linux")]
use rvisor_warden_gpuio::nv_query::{MigMode, QueriedNvidiaGpu};

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("rvisor-gpu-inventory-")
            .tempdir()
            .unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn file(&self, rel: &str, text: &str) -> &Self {
        let path = self.0.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        self
    }
}

const VERSION: &str = "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.105.08  \
Release Build  (builder@build)  Thu Jan  1 00:00:00 UTC 2026\nGCC version:  gcc version 13.3.0 \
(Ubuntu 13.3.0-6ubuntu2~24.04) \n";

const PROC_DEVICES: &str = "Character devices:
  1 mem
  5 /dev/tty
 10 misc
195 nvidia
195 nvidiactl
234 nvidia-uvm
237 nvidia-caps
241 nvidia-caps-imex-channels

Block devices:
  7 loop
  8 sd
";

const UUID0: &str = "GPU-5c7b3e7a-0e9f-4c2d-8b51-3f0d6a1c2e94";
const UUID1: &str = "GPU-0123abcd-4567-89ef-0123-456789abcdef";

fn information(model: &str, uuid: &str, bus: &str, minor: u32, excluded: &str) -> String {
    format!(
        "Model: \t\t {model}\nIRQ:   \t\t 0\nGPU UUID: \t {uuid}\nVideo BIOS: \t 96.00.99.00.01\n\
         Bus Type: \t PCIe\nDMA Size: \t 52 bits\nDMA Mask: \t 0xfffffffffffff\n\
         Bus Location: \t {bus}\nDevice Minor: \t {minor}\nGPU Firmware: \t 580.105.08\n\
         GPU Excluded:\t {excluded}\n"
    )
}

fn cap(minor: u32) -> String {
    format!("DeviceFileMinor: {minor}\nDeviceFileMode: 292\nDeviceFileModify: 1\n")
}

fn two_gpu_host() -> Fixture {
    let fx = Fixture::new();
    let nv = "proc/driver/nvidia";
    fx.file("proc/devices", PROC_DEVICES)
        .file("proc/misc", "183 hw_random\n258 dxg\n")
        .file(&format!("{nv}/version"), VERSION)
        .file(
            &format!("{nv}/gpus/0000:3b:00.0/information"),
            &information("NVIDIA A100 80GB PCIe", UUID1, "0000:3b:00.0", 1, "No"),
        )
        .file(
            &format!("{nv}/gpus/0000:18:00.0/information"),
            &information("NVIDIA H100 80GB HBM3", UUID0, "0000:18:00.0", 0, "No"),
        )
        .file("sys/bus/pci/devices/0000:18:00.0/vendor", "0x10de\n")
        .file("sys/bus/pci/devices/0000:18:00.0/device", "0x2330\n")
        .file(
            "sys/bus/pci/devices/0000:18:00.0/subsystem_vendor",
            "0x10de\n",
        )
        .file(
            "sys/bus/pci/devices/0000:18:00.0/subsystem_device",
            "0x16c1\n",
        )
        .file(&format!("{nv}/capabilities/mig/config"), &cap(1))
        .file(&format!("{nv}/capabilities/mig/monitor"), &cap(2))
        .file(&format!("{nv}/capabilities/gpu0/mig/gi1/access"), &cap(12))
        .file(
            &format!("{nv}/capabilities/gpu0/mig/gi1/ci0/access"),
            &cap(13),
        )
        .file("dev/nvidiactl", "")
        .file("dev/nvidia0", "")
        .file("dev/nvidia-uvm", "")
        .file("dev/nvidia-caps/nvidia-cap12", "")
        .file("dev/nvidia-caps/nvidia-cap13", "");
    fx
}

fn dev(root: &Path, rel: &str, major: u32, minor: u32, present: bool) -> DeviceNode {
    DeviceNode {
        path: root.join(rel),
        major,
        minor,
        present,
    }
}

#[test]
fn parses_two_gpu_mig_host() {
    let fx = two_gpu_host();
    let root = fx.path();
    let inv = host_gpu_inventory(root).unwrap();
    let nv = inv.nvidia.expect("nvidia host");
    assert_eq!(nv.driver_version, "580.105.08");
    assert!(nv.gpu_errors.is_empty());
    assert_eq!(nv.control, dev(root, "dev/nvidiactl", 195, 255, true));
    assert_eq!(nv.uvm, Some(dev(root, "dev/nvidia-uvm", 234, 0, true)));
    assert_eq!(
        nv.uvm_tools,
        Some(dev(root, "dev/nvidia-uvm-tools", 234, 1, false))
    );

    assert_eq!(nv.gpus.len(), 2);
    let g0 = &nv.gpus[0];
    assert_eq!(g0.model, "NVIDIA H100 80GB HBM3");
    assert_eq!(g0.bus_location, "0000:18:00.0");
    assert_eq!(g0.uuid.map(|u| u.to_string()).as_deref(), Some(UUID0));
    assert_eq!(
        (g0.pci_vendor_id, g0.pci_device_id),
        (Some(0x10de), Some(0x2330))
    );
    assert_eq!(
        (g0.pci_subsystem_vendor_id, g0.pci_subsystem_device_id),
        (Some(0x10de), Some(0x16c1))
    );
    assert_eq!((g0.vram_bytes, g0.rm_gpu_id), (None, None));
    assert!(!g0.excluded);
    assert_eq!(g0.device, dev(root, "dev/nvidia0", NVIDIA_MAJOR, 0, true));
    let names: Vec<_> = g0.caps.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["gpu0/mig/gi1/access", "gpu0/mig/gi1/ci0/access"]);
    assert_eq!(
        g0.caps[1].device,
        dev(root, "dev/nvidia-caps/nvidia-cap13", 237, 13, true)
    );
    assert_eq!(
        g0.mig_slots,
        vec![MigSlot {
            gi_id: 1,
            ci_id: 0,
            gi_cap: dev(root, "dev/nvidia-caps/nvidia-cap12", 237, 12, true),
            ci_cap: dev(root, "dev/nvidia-caps/nvidia-cap13", 237, 13, true),
        }]
    );

    let g1 = &nv.gpus[1];
    assert_eq!(g1.model, "NVIDIA A100 80GB PCIe");
    assert_eq!((g1.pci_vendor_id, g1.pci_device_id), (None, None));
    assert_eq!(
        (g1.pci_subsystem_vendor_id, g1.pci_subsystem_device_id),
        (None, None)
    );
    assert_eq!(g1.device, dev(root, "dev/nvidia1", NVIDIA_MAJOR, 1, false));
    assert!(g1.caps.is_empty());
    assert!(g1.mig_slots.is_empty());

    let global: Vec<_> = nv
        .caps
        .iter()
        .map(|c| (c.name.as_str(), c.device.minor))
        .collect();
    assert_eq!(global, [("mig/config", 1), ("mig/monitor", 2)]);
    assert_eq!(inv.dxg, Some(dev(root, "dev/dxg", 10, 258, false)));
}

#[test]
fn broker_nodes_cover_slot_devices_only() {
    let fx = two_gpu_host();
    let nv = host_gpu_inventory(fx.path()).unwrap().nvidia.unwrap();
    let uuid0 = parse_gpu_uuid(UUID0).unwrap();
    let uuid1 = parse_gpu_uuid(UUID1).unwrap();

    let whole: Vec<_> = nv
        .broker_nodes(&[GpuSlotKey::whole_gpu(1, uuid1)])
        .unwrap()
        .into_iter()
        .map(|d| (d.major, d.minor))
        .collect();
    assert_eq!(whole, [(195, 255), (234, 0), (195, 1)]);

    let mig: Vec<_> = nv
        .broker_nodes(&[GpuSlotKey::mig_slice(0, uuid0, 1, 0)])
        .unwrap()
        .into_iter()
        .map(|d| (d.major, d.minor))
        .collect();
    assert_eq!(mig, [(195, 255), (234, 0), (195, 0), (237, 12), (237, 13)]);

    assert!(nv.broker_nodes(&[GpuSlotKey::whole_gpu(7, uuid0)]).is_err());
    assert!(
        nv.broker_nodes(&[GpuSlotKey::mig_slice(0, uuid0, 2, 0)])
            .is_err()
    );
}

#[test]
fn empty_root_has_no_gpus() {
    let fx = Fixture::new();
    assert_eq!(host_gpu_inventory(fx.path()).unwrap(), Default::default());
}

#[test]
fn unreadable_gpus_are_recorded_not_fatal() {
    let fx = two_gpu_host();
    let nv = "proc/driver/nvidia/gpus";
    fx.file(&format!("{nv}/0000:5e:00.0/information"), "")
        .file(&format!("{nv}/0000:86:00.0/information"), "Model: \t\t X\n");
    fs::create_dir_all(fx.path().join(format!("{nv}/0000:af:00.0"))).unwrap();
    let inv = host_gpu_inventory(fx.path()).unwrap();
    let nv = inv.nvidia.unwrap();
    assert_eq!(nv.gpus.len(), 2);
    let bad: Vec<_> = nv
        .gpu_errors
        .iter()
        .map(|e| e.bus_location.as_str())
        .collect();
    assert_eq!(bad, ["0000:5e:00.0", "0000:86:00.0", "0000:af:00.0"]);
    assert!(inv.dxg.is_some());
}

#[test]
fn excluded_gpu_is_not_assignable() {
    let fx = two_gpu_host();
    fx.file(
        "proc/driver/nvidia/gpus/0000:3b:00.0/information",
        &information("NVIDIA A100 80GB PCIe", UUID1, "0000:3b:00.0", 1, "Yes"),
    );
    let nv = host_gpu_inventory(fx.path()).unwrap().nvidia.unwrap();
    assert!(nv.gpus[1].excluded);
    let slot = GpuSlotKey::whole_gpu(1, parse_gpu_uuid(UUID1).unwrap());
    assert!(nv.broker_nodes(&[slot]).is_err());
}

fn gi_detail(host_minor: u32, gi: u32, mig_profile: &str, memory_mib: u32) -> GpuSlotDetail {
    GpuSlotDetail {
        host_minor,
        mig_gi_id: Some(gi),
        memory_mib,
        mig_profile: mig_profile.into(),
    }
}

fn join_round_trip(gpu_classes: Vec<GpuSlotClass>) {
    let msg = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: 1,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "w".into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0; 32],
            total_memory_mib: 0,
            total_cpu_millis: 0,
            has_kvm: false,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes,
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
    });
    let frame = msg.encode_frame_with_version(PROTOCOL_VERSION, 1).unwrap();
    assert_eq!(WorkerMessage::decode_frame(&frame).unwrap().1, msg);
}

fn whole(host_minor: u32, memory_mib: u32) -> GpuSlotDetail {
    GpuSlotDetail {
        host_minor,
        memory_mib,
        ..Default::default()
    }
}

fn pci_ids(fx: &Fixture, bus: &str, device: &str) {
    fx.file(&format!("sys/bus/pci/devices/{bus}/vendor"), "0x10de\n")
        .file(&format!("sys/bus/pci/devices/{bus}/device"), device);
}

fn refusal(fx: &Fixture, slots: &[GpuSlotDetail]) -> String {
    let inv = host_gpu_inventory(fx.path()).unwrap();
    inv.slot_classes(slots).unwrap_err().to_string()
}

#[test]
fn slot_classes_group_whole_cards_and_mig_slices() {
    let fx = two_gpu_host();
    let nv = "proc/driver/nvidia";
    pci_ids(&fx, "0000:3b:00.0", "0x20b5\n");
    pci_ids(&fx, "0000:5e:00.0", "0x20b5\n");
    fx.file(
        &format!("{nv}/gpus/0000:5e:00.0/information"),
        &information("NVIDIA A100-PCIE-80GB", UUID0, "0000:5e:00.0", 2, "No"),
    )
    .file(&format!("{nv}/capabilities/gpu0/mig/gi2/access"), &cap(21))
    .file(&format!("{nv}/capabilities/gpu0/mig/gi5/access"), &cap(48));
    let inv = host_gpu_inventory(fx.path()).unwrap();
    assert_eq!(inv.nvidia.as_ref().unwrap().gpus[0].mig_gi_ids(), [1, 2, 5]);

    // No slot is inferred: procfs shows a MIG-mode card with no GPU instance exactly as it
    // shows gpu1 and gpu2 here, so a card is a slot only when the caller names it.
    assert!(inv.slot_classes(&[]).unwrap().is_empty());
    assert_eq!(inv.slot_classes(&[whole(2, 81_920)]).unwrap().len(), 1);

    let named = [
        gi_detail(0, 5, "3g.40gb", 40_960),
        whole(2, 81_920),
        gi_detail(0, 1, "1g.10gb", 10_240),
        whole(1, 81_920),
        gi_detail(0, 2, "1g.10gb", 10_240),
    ];
    let classes = inv.slot_classes(&named).unwrap();
    let a100 = GpuClass {
        pci_vendor_id: 0x10de,
        pci_device_id: 0x20b5,
        memory_mib: 81_920,
        driver_version: "580.105.08".into(),
        mig_profile: String::new(),
    };
    let h100 = |mig_profile: &str, memory_mib| GpuClass {
        pci_vendor_id: 0x10de,
        pci_device_id: 0x2330,
        memory_mib,
        driver_version: "580.105.08".into(),
        mig_profile: mig_profile.into(),
    };
    let slots = |class, model: &str, count| GpuSlotClass {
        class,
        model: model.into(),
        count,
    };
    // gpu1 and gpu2 spell their model differently and are one class, shown under the model
    // of the slot named first.
    assert_eq!(
        classes,
        [
            slots(a100, "NVIDIA A100-PCIE-80GB", 2),
            slots(h100("1g.10gb", 10_240), "NVIDIA H100 80GB HBM3", 2),
            slots(h100("3g.40gb", 40_960), "NVIDIA H100 80GB HBM3", 1),
        ]
    );

    // Nothing that names this host goes on the wire.
    let wire = format!("{classes:?}");
    for private in ["0000:", "GPU-", &UUID0[4..12], &UUID1[4..12]] {
        assert!(!wire.contains(private), "{private} in {wire}");
    }
    join_round_trip(classes);
}

#[test]
fn slot_classes_refuse_a_slot_the_host_cannot_back() {
    // gpu0 (H100) has GPU instance 1; gpu1 (A100) has no PCI ids in sysfs.
    let fx = two_gpu_host();
    let slice = gi_detail(0, 1, "1g.10gb", 10_240);
    for (slots, why) in [
        (vec![whole(0, 81_920)], "card has MIG GPU instances"),
        (
            vec![gi_detail(0, 9, "1g.10gb", 10_240)],
            "no such GPU instance",
        ),
        (vec![gi_detail(0, 1, "", 10_240)], "no MIG profile"),
        (vec![whole(1, 81_920)], "PCI ids unknown"),
        (vec![whole(7, 81_920)], "no such GPU"),
        (vec![slice.clone(), slice.clone()], "named twice"),
        (
            vec![gi_detail(
                0,
                1,
                &"p".repeat(MAX_GPU_CLASS_STRING_LEN + 1),
                1,
            )],
            "string over",
        ),
    ] {
        let got = refusal(&fx, &slots);
        assert!(got.contains(why), "{got}");
    }

    pci_ids(&fx, "0000:3b:00.0", "0x20b5\n");
    let mut profiled = whole(1, 81_920);
    profiled.mig_profile = "1g.10gb".into();
    assert!(refusal(&fx, &[profiled]).contains("profile on a whole card"));
    let inv = host_gpu_inventory(fx.path()).unwrap();
    assert_eq!(
        inv.slot_classes(&[whole(1, 81_920), slice]).unwrap().len(),
        2
    );
    fx.file(
        "proc/driver/nvidia/gpus/0000:3b:00.0/information",
        &information("NVIDIA A100 80GB PCIe", UUID1, "0000:3b:00.0", 1, "Yes"),
    );
    assert!(refusal(&fx, &[whole(1, 81_920)]).contains("GPU is excluded"));

    let dxg_only = Fixture::new();
    dxg_only.file("proc/misc", "258 dxg\n");
    assert!(refusal(&dxg_only, &[whole(0, 1)]).contains("no NVIDIA driver"));
    let inv = host_gpu_inventory(dxg_only.path()).unwrap();
    assert!(inv.dxg.is_some());
    assert!(inv.slot_classes(&[]).unwrap().is_empty());
}

#[test]
fn slot_classes_refuse_more_classes_than_a_join_carries() {
    let fx = two_gpu_host();
    let slices: Vec<_> = (0..=MAX_GPU_SLOT_CLASSES as u32)
        .map(|i| {
            let gi = 100 + i;
            fx.file(
                &format!("proc/driver/nvidia/capabilities/gpu0/mig/gi{gi}/access"),
                &cap(1000 + i),
            );
            gi_detail(0, gi, &format!("profile-{i}"), 1)
        })
        .collect();
    let inv = host_gpu_inventory(fx.path()).unwrap();
    let most = inv.slot_classes(&slices[..MAX_GPU_SLOT_CLASSES]).unwrap();
    assert_eq!(most.len(), MAX_GPU_SLOT_CLASSES);
    join_round_trip(most);
    let got = inv.slot_classes(&slices).unwrap_err().to_string();
    assert!(got.contains("65 GPU slot classes"), "{got}");
}

#[test]
fn field_parsers() {
    let majors = parse_char_majors(PROC_DEVICES);
    assert_eq!(majors.get("nvidia-uvm"), Some(&234));
    assert_eq!(majors.get("nvidiactl"), Some(&195));
    assert_eq!(majors.get("loop"), None);
    assert_eq!(
        parse_misc_minor(" 58 network_throughput\n258 dxg\n", "dxg"),
        Some(258)
    );
    assert_eq!(parse_misc_minor("183 hw_random\n", "dxg"), None);
    let proprietary = "NVRM version: NVIDIA UNIX x86_64 Kernel Module  550.54.15  \
                       Tue Mar  5 22:23:56 UTC 2024\n";
    assert_eq!(
        parse_driver_version(proprietary).as_deref(),
        Some("550.54.15")
    );
    assert_eq!(parse_driver_version("GCC version: 13.3.0\n"), None);
    let uuid = parse_gpu_uuid(UUID1).unwrap();
    assert_eq!(uuid.as_bytes()[..4], [0x01, 0x23, 0xab, 0xcd]);
    assert_eq!(uuid.to_string(), UUID1);
    assert_eq!(parse_gpu_uuid("GPU-0123"), None);
    assert_eq!(
        parse_gpu_uuid("MIG-5c7b3e7a-0e9f-4c2d-8b51-3f0d6a1c2e94"),
        None::<GpuUuid>
    );
}

#[cfg(target_os = "linux")]
#[test]
fn live_host_dxg_matches_device_node() {
    use std::os::unix::fs::MetadataExt;

    let inv = host_gpu_inventory(Path::new("/")).unwrap();
    let Ok(meta) = fs::metadata("/dev/dxg") else {
        eprintln!("skipping: /dev/dxg absent on this host");
        return;
    };
    let rdev = meta.rdev();
    let major = (((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff)) as u32;
    let minor = ((rdev & 0xff) | ((rdev >> 12) & !0xff)) as u32;
    let dxg = inv.dxg.expect("/dev/dxg exists but /proc/misc has no dxg");
    assert!(dxg.present);
    assert_eq!((dxg.major, dxg.minor), (major, minor));
}

#[test]
fn mig_slots_assignable_slots_and_broker_nodes() {
    let fx = Fixture::new();
    let nv = "proc/driver/nvidia";
    const UUID2: &str = "GPU-deadbeef-0123-4567-89ab-cdef01234567";

    fx.file("proc/devices", PROC_DEVICES)
        .file(&format!("{nv}/version"), VERSION)
        // GPU 0: 2 GIs with 2 CIs each + an orphan CI (gi9/ci0 without gi9/access) + unrelated cap
        .file(
            &format!("{nv}/gpus/0000:18:00.0/information"),
            &information("NVIDIA H100 80GB HBM3", UUID0, "0000:18:00.0", 0, "No"),
        )
        // GPU 1: whole GPU (no MIG caps)
        .file(
            &format!("{nv}/gpus/0000:3b:00.0/information"),
            &information("NVIDIA A100 80GB PCIe", UUID1, "0000:3b:00.0", 1, "No"),
        )
        // GPU 2: excluded GPU (must be skipped by assignable_slots)
        .file(
            &format!("{nv}/gpus/0000:5e:00.0/information"),
            &information("NVIDIA A100 80GB PCIe", UUID2, "0000:5e:00.0", 2, "Yes"),
        )
        // Deliberately add gi10 and gi2 to test numeric (not lexicographic) sorting!
        .file(&format!("{nv}/capabilities/gpu0/mig/gi10/access"), &cap(20))
        .file(
            &format!("{nv}/capabilities/gpu0/mig/gi10/ci2/access"),
            &cap(22),
        )
        .file(
            &format!("{nv}/capabilities/gpu0/mig/gi10/ci0/access"),
            &cap(21),
        )
        .file(&format!("{nv}/capabilities/gpu0/mig/gi2/access"), &cap(10))
        .file(
            &format!("{nv}/capabilities/gpu0/mig/gi2/ci1/access"),
            &cap(12),
        )
        .file(
            &format!("{nv}/capabilities/gpu0/mig/gi2/ci0/access"),
            &cap(11),
        )
        // Orphan CI without GI access cap: must NOT produce a MigSlot.
        .file(
            &format!("{nv}/capabilities/gpu0/mig/gi9/ci0/access"),
            &cap(99),
        )
        // Unrelated cap file under gpu0/mig/: must be ignored.
        .file(&format!("{nv}/capabilities/gpu0/mig/config"), &cap(100))
        .file("dev/nvidiactl", "")
        .file("dev/nvidia0", "")
        .file("dev/nvidia1", "")
        .file("dev/nvidia-uvm", "");

    let host = host_gpu_inventory(fx.path()).unwrap().nvidia.unwrap();
    let g0 = &host.gpus[0];
    let mig_ids: Vec<(u32, u32, u32, u32)> = g0
        .mig_slots
        .iter()
        .map(|s| (s.gi_id, s.ci_id, s.gi_cap.minor, s.ci_cap.minor))
        .collect();
    assert_eq!(
        mig_ids,
        vec![
            (2, 0, 10, 11),
            (2, 1, 10, 12),
            (10, 0, 20, 21),
            (10, 2, 20, 22),
        ]
    );
    assert!(host.gpus[1].mig_slots.is_empty());

    let uuid0 = parse_gpu_uuid(UUID0).unwrap();
    let uuid1 = parse_gpu_uuid(UUID1).unwrap();
    let slots = host.assignable_slots();
    assert_eq!(
        slots,
        vec![
            GpuSlotKey::mig_slice(0, uuid0, 2, 0),
            GpuSlotKey::mig_slice(0, uuid0, 2, 1),
            GpuSlotKey::mig_slice(0, uuid0, 10, 0),
            GpuSlotKey::mig_slice(0, uuid0, 10, 2),
            GpuSlotKey::whole_gpu(1, uuid1),
        ]
    );

    // broker_nodes must succeed for every assignable slot (both MIG and whole-GPU).
    let nodes = host.broker_nodes(&slots).unwrap();
    let minors: Vec<(u32, u32)> = nodes.into_iter().map(|d| (d.major, d.minor)).collect();
    assert_eq!(
        minors,
        vec![
            (195, 255), // nvidiactl
            (234, 0),   // nvidia-uvm
            (195, 0),   // nvidia0
            (237, 10),  // gi2
            (237, 11),  // gi2/ci0
            (237, 12),  // gi2/ci1
            (237, 20),  // gi10
            (237, 21),  // gi10/ci0
            (237, 22),  // gi10/ci2
            (195, 1),   // nvidia1
        ]
    );
}

#[test]
fn populate_driver_details_missing_dev_returns_zero() {
    let fx = Fixture::new();
    let nv = "proc/driver/nvidia";
    fx.file("proc/devices", PROC_DEVICES)
        .file(&format!("{nv}/version"), VERSION)
        .file(
            &format!("{nv}/gpus/0000:18:00.0/information"),
            &information("NVIDIA H100 80GB HBM3", UUID0, "0000:18:00.0", 0, "No"),
        );

    let mut host = host_gpu_inventory(fx.path()).unwrap().nvidia.unwrap();
    assert_eq!(host.populate_driver_details().unwrap(), 0);
    assert_eq!(host.gpus[0].rm_gpu_id, None);
    assert_eq!(host.gpus[0].vram_bytes, None);
}

#[cfg(target_os = "linux")]
#[test]
fn populate_driver_details_with_takes_the_callers_query() {
    let fx = Fixture::new();
    let nv = "proc/driver/nvidia";
    fx.file("proc/devices", PROC_DEVICES)
        .file(&format!("{nv}/version"), VERSION)
        .file(
            &format!("{nv}/gpus/0000:18:00.0/information"),
            &information("NVIDIA H100 80GB HBM3", UUID0, "0000:18:00.0", 0, "No"),
        )
        .file("dev/nvidiactl", "")
        .file("dev/nvidia0", "");
    let mut host = host_gpu_inventory(fx.path()).unwrap().nvidia.unwrap();
    let whole = host.assignable_slots();
    assert_eq!(
        whole,
        [GpuSlotKey::whole_gpu(0, parse_gpu_uuid(UUID0).unwrap())]
    );
    let card = QueriedNvidiaGpu {
        minor_number: 0,
        gpu_id: 0x1800,
        pci_domain: 0,
        pci_bus: 0x18,
        pci_slot: 0,
        pci_function: 0,
        vram_bytes: Some(80 << 30),
        uuid_ascii: Some(UUID0.into()),
        uuid_binary: None,
        mig_mode: Some(MigMode::Disabled),
        nvlink_active_links: 0,
        fabric_probe: None,
    };

    let mut asked = None;
    let matched = host.populate_driver_details_with(|dir| {
        asked = Some(dir.to_path_buf());
        Ok(vec![card.clone()])
    });
    assert_eq!(matched.unwrap(), 1);
    assert_eq!(asked, Some(fx.path().join("dev")));
    assert_eq!(host.gpus[0].rm_gpu_id, Some(0x1800));
    assert_eq!(host.gpus[0].vram_bytes, Some(80 << 30));
    assert_eq!(host.assignable_slots(), whole);

    let vetoes = [
        QueriedNvidiaGpu {
            pci_bus: 0x19,
            ..card.clone()
        },
        QueriedNvidiaGpu {
            uuid_ascii: Some(UUID1.into()),
            ..card.clone()
        },
        QueriedNvidiaGpu {
            mig_mode: Some(MigMode::Enabled),
            ..card.clone()
        },
    ];
    for veto in vetoes {
        host.populate_driver_details_with(|_| Ok(vec![veto.clone()]))
            .unwrap();
        assert!(host.assignable_slots().is_empty(), "{veto:?}");

        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::PermissionDenied,
        ] {
            let absent = host.populate_driver_details_with(|_| Err(kind.into()));
            assert_eq!(absent.unwrap(), 0, "{kind:?}");
            assert!(host.assignable_slots().is_empty(), "{veto:?} {kind:?}");
        }
        let failed = host
            .populate_driver_details_with(|_| Err(std::io::Error::other("ioctl")))
            .unwrap_err();
        assert_eq!(failed.kind(), std::io::ErrorKind::Other);
        assert_eq!(failed.to_string(), "ioctl");
        assert!(host.assignable_slots().is_empty(), "{veto:?}");

        let cleared = host.populate_driver_details_with(|_| Ok(Vec::new()));
        assert_eq!(cleared.unwrap(), 0);
        assert_eq!(host.assignable_slots(), whole);
    }
}

#[test]
fn mig_incomplete_caps_zero_padded_ids_and_missing_uuid_fail_closed() {
    let fx = Fixture::new();
    let nv = "proc/driver/nvidia";
    const UUID2: &str = "GPU-deadbeef-0123-4567-89ab-cdef01234567";

    fx.file("proc/devices", PROC_DEVICES)
        .file(&format!("{nv}/version"), VERSION)
        // GPU 0: MIG GI without any CI -> must emit 0 slots (never whole-GPU fallback).
        .file(
            &format!("{nv}/gpus/0000:18:00.0/information"),
            &information("NVIDIA H100 80GB HBM3", UUID0, "0000:18:00.0", 0, "No"),
        )
        .file(&format!("{nv}/capabilities/gpu0/mig/gi3/access"), &cap(30))
        // GPU 1: orphan CI cap without GI cap -> must emit 0 slots (never whole-GPU fallback).
        .file(
            &format!("{nv}/gpus/0000:3b:00.0/information"),
            &information("NVIDIA H100 80GB HBM3", UUID1, "0000:3b:00.0", 1, "No"),
        )
        .file(
            &format!("{nv}/capabilities/gpu1/mig/gi4/ci0/access"),
            &cap(40),
        )
        // GPU 2: zero-padded gi01/ci00 -> rejected by strict decimal parser AND blocked from whole-GPU fallback.
        .file(
            &format!("{nv}/gpus/0000:5e:00.0/information"),
            &information("NVIDIA H100 80GB HBM3", UUID2, "0000:5e:00.0", 2, "No"),
        )
        .file(&format!("{nv}/capabilities/gpu2/mig/gi01/access"), &cap(50))
        .file(
            &format!("{nv}/capabilities/gpu2/mig/gi01/ci00/access"),
            &cap(51),
        )
        // GPU 3: unreadable / missing UUID -> must be skipped by assignable_slots().
        .file(
            &format!("{nv}/gpus/0000:86:00.0/information"),
            "Model: \t\t NVIDIA A100\n\
             IRQ: \t\t 42\n\
             GPU UUID: \t ???\n\
             Bus Location: \t 0000:86:00.0\n\
             Device Minor: \t 3\n\
             Excluded: \t No\n",
        );

    let host = host_gpu_inventory(fx.path()).unwrap().nvidia.unwrap();
    assert_eq!(host.gpus.len(), 4);
    assert!(host.gpus[0].has_mig_instance_caps());
    assert!(host.gpus[0].mig_slots.is_empty());
    assert!(host.gpus[1].has_mig_instance_caps());
    assert!(host.gpus[1].mig_slots.is_empty());
    assert!(host.gpus[2].has_mig_instance_caps());
    assert!(host.gpus[2].mig_slots.is_empty());
    assert_eq!(host.gpus[3].uuid, None);
    assert!(
        host.assignable_slots().is_empty(),
        "incomplete MIG caps, zero-padded MIG IDs, and missing-UUID GPUs must all fail closed"
    );
}

#[test]
fn live_nvidia_host_driver_details() {
    if std::env::var("RVISOR_REQUIRE_NVIDIA").as_deref() != Ok("1") {
        eprintln!("skipping: RVISOR_REQUIRE_NVIDIA != 1");
        return;
    }

    let inv = host_gpu_inventory(Path::new("/")).unwrap();
    let mut nv = inv
        .nvidia
        .expect("RVISOR_REQUIRE_NVIDIA=1 but no NVIDIA host discovered");
    let enriched = nv.populate_driver_details().unwrap();
    assert!(
        !nv.gpus.is_empty(),
        "RVISOR_REQUIRE_NVIDIA=1 but 0 GPUs discovered"
    );
    assert!(
        enriched >= 1,
        "expected at least 1 GPU enriched via RM ioctl, got {enriched}"
    );
    for gpu in &nv.gpus {
        assert!(!gpu.model.is_empty(), "GPU model must be non-empty");
        assert_eq!(gpu.pci_vendor_id, Some(0x10de));
        assert!(
            gpu.rm_gpu_id.is_some(),
            "rm_gpu_id missing for {}",
            gpu.bus_location
        );
        assert!(
            gpu.vram_bytes.unwrap_or(0) > 0,
            "vram_bytes must be > 0 for {}",
            gpu.bus_location
        );
    }
}
