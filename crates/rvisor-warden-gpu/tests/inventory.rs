#![forbid(unsafe_code)]

//! Host GPU inventory parsed from fixture trees (formats from the NVIDIA open kernel module
//! 580.105.08 `nv-procfs.c` / `nv-caps.c` `seq_printf` calls) and, where present, the live host.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rvisor_protocol::{
    GpuClass, GpuSlotClass, HostArch, HostProbe, JOIN_GPU_CLASSES_VERSION, JoinRequest,
    MAX_GPU_CLASS_STRING_LEN, MAX_GPU_SLOT_CLASSES, PROTOCOL_VERSION, WorkerMessage,
};
use rvisor_warden_gpu::inventory::{
    DeviceNode, GpuSlotDetail, NVIDIA_MAJOR, host_gpu_inventory, parse_char_majors,
    parse_driver_version, parse_gpu_uuid, parse_misc_minor,
};
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::scrub::GpuSlotKey;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-gpu-inventory-{}-{n}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, rel: &str, text: &str) -> &Self {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        self
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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
    let root = &fx.0;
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
    assert!(!g0.excluded);
    assert_eq!(g0.device, dev(root, "dev/nvidia0", NVIDIA_MAJOR, 0, true));
    let names: Vec<_> = g0.caps.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["gpu0/mig/gi1/access", "gpu0/mig/gi1/ci0/access"]);
    assert_eq!(
        g0.caps[1].device,
        dev(root, "dev/nvidia-caps/nvidia-cap13", 237, 13, true)
    );

    let g1 = &nv.gpus[1];
    assert_eq!(g1.model, "NVIDIA A100 80GB PCIe");
    assert_eq!((g1.pci_vendor_id, g1.pci_device_id), (None, None));
    assert_eq!(g1.device, dev(root, "dev/nvidia1", NVIDIA_MAJOR, 1, false));
    assert!(g1.caps.is_empty());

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
    let nv = host_gpu_inventory(&fx.0).unwrap().nvidia.unwrap();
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
    assert_eq!(host_gpu_inventory(&fx.0).unwrap(), Default::default());
}

#[test]
fn unreadable_gpus_are_recorded_not_fatal() {
    let fx = two_gpu_host();
    let nv = "proc/driver/nvidia/gpus";
    fx.file(&format!("{nv}/0000:5e:00.0/information"), "")
        .file(&format!("{nv}/0000:86:00.0/information"), "Model: \t\t X\n");
    fs::create_dir_all(fx.0.join(format!("{nv}/0000:af:00.0"))).unwrap();
    let inv = host_gpu_inventory(&fx.0).unwrap();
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
    let nv = host_gpu_inventory(&fx.0).unwrap().nvidia.unwrap();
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
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0; 32],
            total_memory_mib: 0,
            total_cpu_millis: 0,
            has_kvm: false,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0; 32],
            gpu_classes,
        },
    });
    let frame = msg
        .encode_frame_with_version(JOIN_GPU_CLASSES_VERSION, 1)
        .unwrap();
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
    let inv = host_gpu_inventory(&fx.0).unwrap();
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
    let inv = host_gpu_inventory(&fx.0).unwrap();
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
    let inv = host_gpu_inventory(&fx.0).unwrap();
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
    let inv = host_gpu_inventory(&dxg_only.0).unwrap();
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
    let inv = host_gpu_inventory(&fx.0).unwrap();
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
