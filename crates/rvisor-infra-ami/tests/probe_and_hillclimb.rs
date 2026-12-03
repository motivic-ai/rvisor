#![forbid(unsafe_code)]

//! Integration tests for `rvisor_infra_ami::probe` and `rvisor_infra_ami::hillclimb`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_infra_ami::{
    ARCH_AARCH64, ARCH_X86_64, AmiManifest, BinaryVersion, BootStage, BootStageBudget, BootSummary,
    BootTrace, HelloVerifyError, HillclimbError, HillclimbPolicy, HillclimbVerdict,
    MachineRegistry, ProbeError, SysfsProbePaths, VerifyTolerances, collect_host_hardware_facts,
    cpu_caps, evaluate_ami_candidate, parse_cpu_list_count, parse_meminfo_total_mib,
    probe_ephemeral_disk_mib, probe_pci_gpus,
};

#[cfg(target_os = "linux")]
use rvisor_infra_ami::collect_linux_host_facts;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempProbeRoot {
    root: PathBuf,
}

impl TempProbeRoot {
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "rvisor-ami-probe-{}-{}-{}",
            label,
            std::process::id(),
            id
        ));
        fs::create_dir_all(root.join("proc")).expect("create proc root");
        fs::create_dir_all(root.join("sys")).expect("create sys root");
        Self { root }
    }

    fn proc_root(&self) -> PathBuf {
        self.root.join("proc")
    }

    fn sys_root(&self) -> PathBuf {
        self.root.join("sys")
    }

    fn write_proc(&self, rel: &str, contents: &str) {
        write_file(&self.proc_root().join(rel), contents);
    }

    fn write_sys(&self, rel: &str, contents: &str) {
        write_file(&self.sys_root().join(rel), contents);
    }

    fn add_pci_device(&self, slot: &str, vendor: &str, device: &str, class: &str) {
        let base = format!("bus/pci/devices/{slot}");
        self.write_sys(&format!("{base}/vendor"), vendor);
        self.write_sys(&format!("{base}/device"), device);
        self.write_sys(&format!("{base}/class"), class);
    }

    fn add_block_device(&self, name: &str, sectors: u64, removable: bool) {
        let base = format!("block/{name}");
        self.write_sys(&format!("{base}/size"), &format!("{sectors}\n"));
        self.write_sys(
            &format!("{base}/removable"),
            if removable { "1\n" } else { "0\n" },
        );
    }
}

impl Drop for TempProbeRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, contents).expect("write synthetic sysfs/procfs file");
}

fn sample_manifest(ami_id: &str, region: &str, arch: &str, reg: &MachineRegistry) -> AmiManifest {
    AmiManifest {
        ami_id: ami_id.to_owned(),
        region: region.to_owned(),
        arch: arch.to_owned(),
        kernel_version: "6.12.18-rvisor".to_owned(),
        worker_version: BinaryVersion(12),
        warden_version: BinaryVersion(12),
        rootfs_sha256: [0x11; 32],
        kernel_cmdline: vec![
            "console=ttyS0".to_owned(),
            "quiet".to_owned(),
            "init=/sbin/rvisor-init".to_owned(),
        ],
        sysctl_profile: vec![("vm.max_map_count".to_owned(), "1048576".to_owned())],
        registry_digest: reg.registry_digest(),
        host_features: Default::default(),
    }
}

fn uniform_summary(trace: BootTrace, count: usize) -> BootSummary {
    let samples = vec![trace; count];
    BootTrace::summarize(&samples).expect("non-empty trace slice")
}

// ---------------------------------------------------------------------------
// 1. Synthetic x86-64 AVX-512 + GPU sysfs/procfs -> verify_hello_facts
// ---------------------------------------------------------------------------

#[test]
fn probe_x86_64_avx512_and_gpu_verifies_against_builtin_registry() {
    let reg = MachineRegistry::builtin();
    let tmp = TempProbeRoot::new("x86-gpu");

    // Populate a synthetic g6e.12xlarge host: 48 vCPUs, 393216 MiB RAM, 4x NVIDIA L40S,
    // AVX-512 AI flags (superset of X86_BASELINE), 1 NUMA node, 3623936 MiB ephemeral NVMe.
    tmp.write_sys("devices/system/cpu/online", "0-23,24-47\n");
    tmp.write_sys("devices/system/node/online", "0\n");
    tmp.write_proc(
        "meminfo",
        &format!(
            "MemTotal:       {} kB\nMemFree:        1048576 kB\n",
            393_216u64 * 1024
        ),
    );
    tmp.write_proc(
        "cpuinfo",
        "\
processor\t: 0
flags\t\t: fpu sse4_2 aes pclmulqdq avx2 avx512f avx512_vnni avx512_bf16

processor\t: 1
flags\t\t: fpu sse4_2 aes pclmulqdq avx2 avx512f avx512_vnni avx512_bf16
",
    );

    // 4x NVIDIA L40S (0x26b9) 3D controllers + non-GPU NIC + non-NVIDIA VGA device.
    for idx in 0..4 {
        tmp.add_pci_device(
            &format!("0000:00:1{idx}.0"),
            "0x10de\n",
            "0x26b9\n",
            "0x030200\n",
        );
    }
    tmp.add_pci_device("0000:00:05.0", "0x1d0f\n", "0xefa0\n", "0x020000\n");
    tmp.add_pci_device("0000:00:03.0", "0x1234\n", "0x1111\n", "0x030000\n");

    // Ephemeral NVMe volumes totaling 3_623_936 MiB + skipped pseudo/removable devices.
    tmp.add_block_device("nvme0n1", 1_811_968 * 2048, false);
    tmp.add_block_device("nvme1n1", 1_811_968 * 2048, false);
    tmp.add_block_device("loop0", 999_999 * 2048, false);
    tmp.add_block_device("dm-0", 999_999 * 2048, false);
    tmp.add_block_device("zram0", 999_999 * 2048, false);
    tmp.add_block_device("sda", 999_999 * 2048, true);

    let paths = SysfsProbePaths::from_roots(tmp.proc_root(), tmp.sys_root()).with_arch(ARCH_X86_64);
    let facts = collect_host_hardware_facts("g6e.12xlarge", BinaryVersion(12), &paths)
        .expect("probe g6e.12xlarge");

    assert_eq!(facts.observed_vcpus, 48);
    assert_eq!(facts.observed_ram_mib, 393_216);
    assert_eq!(facts.observed_disk_mib, 3_623_936);
    assert_eq!(facts.observed_cpu_caps_mask, cpu_caps::X86_AVX512_AI);
    assert_eq!(facts.observed_numa_nodes, 1);
    assert_eq!(facts.observed_gpu_kind.as_deref(), Some("nvidia-l40s"));
    assert_eq!(facts.observed_gpu_count, 4);

    let verified = reg
        .verify_hello_facts(&facts, &VerifyTolerances::default())
        .expect("g6e.12xlarge facts must verify against builtin registry");
    assert_eq!(verified.entry.machine_type(), "g6e.12xlarge");
    assert_eq!(verified.registry_digest, reg.registry_digest());
}

// ---------------------------------------------------------------------------
// 2. Synthetic aarch64 Graviton sysfs/procfs -> verify_hello_facts
// ---------------------------------------------------------------------------

#[test]
fn probe_aarch64_graviton_verifies_against_builtin_registry() {
    let reg = MachineRegistry::builtin();
    let tmp = TempProbeRoot::new("arm64-graviton4");

    // Synthetic c8g.16xlarge: 64 vCPUs, 131072 MiB RAM, Graviton4 Neoverse V2 features,
    // no PCI directory and no /sys/devices/system/node (defaults to 1 NUMA node).
    tmp.write_sys("devices/system/cpu/online", "0-63\n");
    tmp.write_proc(
        "meminfo",
        &format!("MemTotal:       {} kB\n", 131_072u64 * 1024),
    );
    tmp.write_proc(
        "cpuinfo",
        "\
processor\t: 0
Features\t: fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics asimddp bf16 sve sve2

processor\t: 1
Features\t: fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics asimddp bf16 sve sve2
",
    );

    let paths = SysfsProbePaths::from_roots(tmp.proc_root(), tmp.sys_root())
        .with_arch(ARCH_AARCH64)
        .with_ephemeral_disk_mib(409_600);
    let facts = collect_host_hardware_facts("c8g.16xlarge", BinaryVersion(12), &paths)
        .expect("probe c8g.16xlarge");

    assert_eq!(facts.arch, ARCH_AARCH64);
    assert_eq!(facts.observed_vcpus, 64);
    assert_eq!(facts.observed_ram_mib, 131_072);
    assert_eq!(facts.observed_disk_mib, 409_600);
    assert_eq!(
        facts.observed_cpu_caps_mask,
        cpu_caps::ARM64_NEOVERSE_V2_SET
    );
    assert_eq!(facts.observed_numa_nodes, 1);
    assert_eq!(facts.observed_gpu_kind, None);
    assert_eq!(facts.observed_gpu_count, 0);

    let verified = reg
        .verify_hello_facts(&facts, &VerifyTolerances::default())
        .expect("c8g.16xlarge facts must verify against builtin registry");
    assert_eq!(verified.entry.machine_type(), "c8g.16xlarge");
}

// ---------------------------------------------------------------------------
// 3. Fail-closed error paths
// ---------------------------------------------------------------------------

#[test]
fn probe_fail_closed_on_tampered_or_malformed_inputs() {
    let reg = MachineRegistry::builtin();

    // Missing CPU flags on one stanza causes intersection to drop the flag -> MissingCpuCaps.
    let tmp = TempProbeRoot::new("missing-caps");
    tmp.write_sys("devices/system/cpu/online", "0-63\n");
    tmp.write_sys("devices/system/node/online", "0-1\n");
    tmp.write_proc("meminfo", &format!("MemTotal: {} kB\n", 262_144u64 * 1024));
    tmp.write_proc(
        "cpuinfo",
        "\
processor\t: 0
flags\t\t: sse4_2 aes pclmulqdq avx2 avx512f avx512_vnni avx512_bf16

processor\t: 1
flags\t\t: sse4_2 aes pclmulqdq avx2 avx512f avx512_vnni
",
    );
    let paths = SysfsProbePaths::from_roots(tmp.proc_root(), tmp.sys_root())
        .with_arch(ARCH_X86_64)
        .with_ephemeral_disk_mib(409_600);
    let facts = collect_host_hardware_facts("m8a.16xlarge", BinaryVersion(12), &paths)
        .expect("collect facts");
    assert!(matches!(
        reg.verify_hello_facts(&facts, &VerifyTolerances::default()),
        Err(HelloVerifyError::MissingCpuCaps { missing_mask, .. })
            if missing_mask == cpu_caps::X86_AVX512_BF16
    ));

    // Reversed range list fails closed.
    assert!(matches!(
        parse_cpu_list_count("5-2"),
        Err(ProbeError::Parse {
            field: "cpu_list",
            ..
        })
    ));

    // Missing MemTotal fails closed.
    assert!(matches!(
        parse_meminfo_total_mib("MemFree: 65536 kB\nBuffers: 1024 kB\n"),
        Err(ProbeError::Parse {
            field: "meminfo.MemTotal",
            ..
        })
    ));

    // Heterogeneous GPUs on one host fail closed.
    let het = TempProbeRoot::new("het-gpu");
    het.add_pci_device("0000:00:10.0", "0x10de\n", "0x2330\n", "0x030200\n");
    het.add_pci_device("0000:00:11.0", "0x10de\n", "0x26b9\n", "0x030200\n");
    assert!(matches!(
        probe_pci_gpus(&het.sys_root()),
        Err(ProbeError::HeterogeneousGpus { first, other })
            if first == "nvidia-h100" && other == "nvidia-l40s"
    ));

    // Absent /sys/block returns 0 cleanly.
    let empty_block = TempProbeRoot::new("no-block");
    assert_eq!(
        probe_ephemeral_disk_mib(&empty_block.sys_root()).unwrap(),
        0
    );
}

// ---------------------------------------------------------------------------
// 4. Live Linux host smoke test
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
#[test]
fn collect_linux_host_facts_smoke() {
    let facts = collect_linux_host_facts("live-host", BinaryVersion(1))
        .expect("live Linux host probe should succeed");
    assert_eq!(facts.machine_type, "live-host");
    assert!(facts.arch == ARCH_X86_64 || facts.arch == ARCH_AARCH64);
    assert!(facts.observed_vcpus >= 1);
    assert!(facts.observed_ram_mib >= 1);
    assert!(facts.observed_numa_nodes >= 1);
}

// ---------------------------------------------------------------------------
// 5. Hillclimb evaluation (Promote, Hold, Reject, bottlenecks, Markdown)
// ---------------------------------------------------------------------------

#[test]
fn hillclimb_promote_hold_reject_and_reporting() {
    let reg = MachineRegistry::builtin();
    let budget = BootStageBudget::default();
    let policy = HillclimbPolicy::default();

    let base_manifest = sample_manifest("ami-base-001", "us-west", ARCH_X86_64, &reg);
    let cand_manifest = sample_manifest("ami-cand-002", "us-west", ARCH_X86_64, &reg);

    let baseline_trace = BootTrace {
        instance_launch_ms: 4_500,
        kernel_boot_ms: 1_100,
        init_to_worker_ms: 250,
        svid_attest_ms: 120,
        hello_join_ms: 80,
        first_job_ready_ms: 200,
    };
    let baseline_summary = uniform_summary(baseline_trace, 20);

    // 1. Promote: total p95 improves by 600 ms (>= 100 ms), no stage regresses, within budget.
    let faster_trace = BootTrace {
        instance_launch_ms: 4_200,
        kernel_boot_ms: 850,
        init_to_worker_ms: 200,
        svid_attest_ms: 120,
        hello_join_ms: 80,
        first_job_ready_ms: 200,
    };
    let faster_summary = uniform_summary(faster_trace, 20);
    let promote = evaluate_ami_candidate(
        &base_manifest,
        &baseline_summary,
        &cand_manifest,
        &faster_summary,
        &budget,
        &policy,
    )
    .expect("promote report");
    assert_eq!(promote.verdict, HillclimbVerdict::Promote);
    assert_eq!(promote.delta_total_p95_ms, -600);
    assert!(promote.budget_violations.is_empty());
    assert!(promote.stage_deltas.iter().all(|d| !d.regressed));

    // Verify top_bottlenecks ordering (descending by candidate_p95_ms, canonical tie-break).
    let top3 = promote.top_bottlenecks(3);
    assert_eq!(
        top3,
        vec![
            (BootStage::InstanceLaunch, 4_200),
            (BootStage::KernelBoot, 850),
            (BootStage::InitToWorker, 200),
        ]
    );

    // Verify Markdown rendering contains AMI IDs, verdict, stages, and total row.
    let md = promote.to_markdown_table();
    assert!(md.contains("ami-base-001"));
    assert!(md.contains("ami-cand-002"));
    assert!(md.contains("PROMOTE"));
    assert!(md.contains("`instance_launch`"));
    assert!(md.contains("`total`"));

    // 2. Hold: total p95 improves by 50 ms (< 100 ms min_total_p95_improvement_ms).
    let noisy_trace = BootTrace {
        kernel_boot_ms: 1_050,
        ..baseline_trace
    };
    let hold = evaluate_ami_candidate(
        &base_manifest,
        &baseline_summary,
        &cand_manifest,
        &uniform_summary(noisy_trace, 20),
        &budget,
        &policy,
    )
    .expect("hold report");
    assert_eq!(hold.verdict, HillclimbVerdict::Hold);
    assert_eq!(hold.delta_total_p95_ms, -50);

    // 3. Reject due to single-stage regression (> 250 ms) even though total improved.
    let stage_regressed_trace = BootTrace {
        instance_launch_ms: 3_500, // -1000 ms
        kernel_boot_ms: 1_400,     // +300 ms (> 250 ms stage limit, still under 1500 ms budget)
        ..baseline_trace
    };
    let stage_reject = evaluate_ami_candidate(
        &base_manifest,
        &baseline_summary,
        &cand_manifest,
        &uniform_summary(stage_regressed_trace, 20),
        &budget,
        &policy,
    )
    .expect("stage regression report");
    assert_eq!(stage_reject.verdict, HillclimbVerdict::Reject);
    let kb_delta = stage_reject
        .stage_deltas
        .iter()
        .find(|d| d.stage == BootStage::KernelBoot)
        .expect("kernel_boot delta");
    assert!(kb_delta.regressed);
    assert_eq!(kb_delta.delta_p95_ms, 300);

    // 4. Reject due to total regression (> 500 ms) while each individual stage <= 250 ms.
    let total_regressed_trace = BootTrace {
        instance_launch_ms: 4_700, // +200
        kernel_boot_ms: 1_300,     // +200
        init_to_worker_ms: 400,    // +150 -> total +550 (> 500)
        ..baseline_trace
    };
    let total_reject = evaluate_ami_candidate(
        &base_manifest,
        &baseline_summary,
        &cand_manifest,
        &uniform_summary(total_regressed_trace, 20),
        &budget,
        &policy,
    )
    .expect("total regression report");
    assert_eq!(total_reject.verdict, HillclimbVerdict::Reject);
    assert_eq!(total_reject.delta_total_p95_ms, 550);
    assert!(total_reject.stage_deltas.iter().all(|d| !d.regressed));

    // 5. Reject due to budget violation.
    let tight_budget = BootStageBudget {
        max_kernel_boot_ms: 1_000,
        ..budget
    };
    let budget_reject = evaluate_ami_candidate(
        &base_manifest,
        &baseline_summary,
        &cand_manifest,
        &uniform_summary(baseline_trace, 20),
        &tight_budget,
        &policy,
    )
    .expect("budget violation report");
    assert_eq!(budget_reject.verdict, HillclimbVerdict::Reject);
    assert_eq!(budget_reject.budget_violations.len(), 1);
    assert_eq!(
        budget_reject.budget_violations[0].stage,
        BootStage::KernelBoot
    );

    // 6. Precondition errors: arch mismatch, region mismatch, empty summary.
    let arm_manifest = sample_manifest("ami-arm-003", "us-west", ARCH_AARCH64, &reg);
    assert!(matches!(
        evaluate_ami_candidate(
            &base_manifest,
            &baseline_summary,
            &arm_manifest,
            &faster_summary,
            &budget,
            &policy,
        ),
        Err(HillclimbError::ArchMismatch { .. })
    ));

    let eu_manifest = sample_manifest("ami-eu-004", "eu-west", ARCH_X86_64, &reg);
    assert!(matches!(
        evaluate_ami_candidate(
            &base_manifest,
            &baseline_summary,
            &eu_manifest,
            &faster_summary,
            &budget,
            &policy,
        ),
        Err(HillclimbError::RegionMismatch { .. })
    ));

    let mut empty_summary = faster_summary;
    empty_summary.sample_count = 0;
    assert_eq!(
        evaluate_ami_candidate(
            &base_manifest,
            &baseline_summary,
            &cand_manifest,
            &empty_summary,
            &budget,
            &policy,
        ),
        Err(HillclimbError::EmptyCandidateSummary)
    );
}
