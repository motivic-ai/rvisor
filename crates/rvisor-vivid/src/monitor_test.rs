use rvisor_kernel_core::PlatformError;
use tempfile::TempDir;

use crate::machine::FatalExit;

use super::*;

/// A directory this test made, removed with it.
pub(super) fn test_dir(tag: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-vivid-{tag}-"))
        .tempdir()
        .expect("create temp dir")
}

#[test]
fn overlay_words_precede_the_callers_cmdline() {
    let disks = "rvisor.lower=/dev/vda rvisor.upper=/dev/vdb";
    let caller = "rvisor.upper=/dev/other -- init-arg";
    assert_eq!(extra_cmdline(true, false, ""), disks);
    assert_eq!(
        extra_cmdline(true, false, caller),
        format!("{disks} {caller}")
    );
    assert_eq!(extra_cmdline(false, false, caller), caller);
}

#[test]
fn invalid_overlay_fails_before_opening_the_kernel() {
    for (root_disk, initrd, flag) in [
        (Some("root".into()), Some("initrd".into()), "--root-disk"),
        (None, None, "--initrd"),
    ] {
        let config = MonitorConfig {
            control_socket: PathBuf::new(),
            exit_journal: PathBuf::new(),
            kernel: PathBuf::new(),
            initrd,
            root_disk,
            overlay: Some(OverlayDisks {
                lower: "lower".into(),
                upper: "upper".into(),
            }),
            vcpus: DEFAULT_VCPUS,
            memory_mib: DEFAULT_MEMORY_MIB,
            cmdline: String::new(),
            agent_timeout: None,
            cpu_tag: None,
            blob_dir: None,
            base_image_id: None,
            pager_socket: None,
        };
        let Err(failure) = open_and_start_machine(&config) else {
            panic!("expected invalid overlay to fail");
        };
        assert_eq!(failure.code, error_codes::RUNTIME_INIT_FAILED);
        assert!(failure.message.contains(flag), "{}", failure.message);
    }
}

#[test]
fn one_file_as_lower_and_upper_fails_before_opening_the_kernel() {
    let tmp = test_dir("one-file");
    let dir = tmp.path();
    let lower = dir.join("lower");
    fs::write(&lower, [0u8; 512]).unwrap();
    fs::hard_link(&lower, dir.join("link")).unwrap();
    std::os::unix::fs::symlink(&lower, dir.join("symlink")).unwrap();
    for upper in ["lower", "link", "symlink"] {
        let Err(failure) = open_and_start_machine(&MonitorConfig {
            control_socket: PathBuf::new(),
            exit_journal: PathBuf::new(),
            kernel: PathBuf::new(),
            initrd: Some("initrd".into()),
            root_disk: None,
            overlay: Some(OverlayDisks {
                lower: lower.clone(),
                upper: dir.join(upper),
            }),
            vcpus: DEFAULT_VCPUS,
            memory_mib: DEFAULT_MEMORY_MIB,
            cmdline: String::new(),
            agent_timeout: None,
            cpu_tag: None,
            blob_dir: None,
            base_image_id: None,
            pager_socket: None,
        }) else {
            panic!("{upper} as both disks must fail the start");
        };
        assert_eq!(failure.code, error_codes::RUNTIME_INIT_FAILED);
        assert!(
            failure.message.contains("name one file"),
            "{}",
            failure.message
        );
    }
}

#[test]
fn an_initial_ram_disk_that_grew_past_its_limit_is_rejected() {
    let grown = [7u8; 65536];
    assert_eq!(read_at_most(&grown[..], 4096).unwrap(), None);
    assert_eq!(
        read_at_most(&grown[..4096], 4096).unwrap().as_deref(),
        Some(&[7u8; 4096][..])
    );
    assert_eq!(
        read_at_most(&grown[..1], 4096).unwrap().as_deref(),
        Some(&[7u8][..])
    );
}

#[test]
fn exit_outcome_mappings() {
    assert_eq!(
        map_exit_outcome(&MachineExit::PowerOff, false),
        (ExitReason::Exited, 0)
    );
    assert_eq!(
        map_exit_outcome(&MachineExit::Reset, false),
        (ExitReason::Exited, 0)
    );
    assert_eq!(
        map_exit_outcome(
            &MachineExit::Error {
                vcpu: 0,
                exit: FatalExit::Platform(PlatformError::Backend(-1)),
            },
            false,
        ),
        (ExitReason::Failed, -1)
    );
    assert_eq!(
        map_exit_outcome(
            &MachineExit::DeviceError {
                device: 0,
                error: PlatformError::Backend(14),
            },
            false,
        ),
        (ExitReason::Failed, -1)
    );
    assert_eq!(
        map_exit_outcome(&MachineExit::Stopped, false),
        (ExitReason::Killed, 9)
    );
    assert_eq!(
        map_exit_outcome(&MachineExit::Stopped, true),
        (ExitReason::Failed, -1)
    );
    assert_eq!(
        map_exit_outcome(&MachineExit::PowerOff, true),
        (ExitReason::Exited, 0)
    );
}

#[test]
fn vivid_error_code_classifications() {
    assert_eq!(
        classify_vivid_error(Error::Platform(PlatformError::Unsupported)).0,
        error_codes::UNSUPPORTED_PLATFORM
    );
    let outside_ram = Error::KernelOutsideRam {
        kernel_start: 0,
        kernel_end: 1,
    };
    for err in [Error::ElfBadMagic, Error::ImageBadMagic, outside_ram] {
        assert_eq!(classify_vivid_error(err).0, error_codes::ELF_LOAD_FAILED);
    }
    assert_eq!(
        classify_vivid_error(Error::InitrdTooLarge).0,
        error_codes::RUNTIME_INIT_FAILED
    );
    assert_eq!(
        classify_vivid_error(Error::CmdlineNotAscii).0,
        error_codes::ELF_LOAD_FAILED
    );
    assert_eq!(
        classify_vivid_error(Error::Device("disk size")).0,
        error_codes::RUNTIME_INIT_FAILED
    );
    assert_eq!(
        classify_vivid_error(Error::ThreadSpawn(io::ErrorKind::WouldBlock)).0,
        error_codes::INTERNAL_ERROR
    );
    assert_eq!(
        classify_vivid_error(Error::SnapshotBadMagic).0,
        error_codes::SNAPSHOT_FAILED
    );
}

#[test]
fn validate_start_cold_boot_checks_lease_and_spec_blob() {
    use rvisor_protocol::{Attempt, BlobId, JobId, PlacementEpoch};

    let base_config = MonitorConfig {
        control_socket: PathBuf::new(),
        exit_journal: PathBuf::new(),
        kernel: PathBuf::new(),
        initrd: None,
        root_disk: None,
        overlay: None,
        vcpus: DEFAULT_VCPUS,
        memory_mib: DEFAULT_MEMORY_MIB,
        cmdline: String::new(),
        agent_timeout: None,
        cpu_tag: None,
        blob_dir: None,
        base_image_id: None,
        pager_socket: None,
    };
    let req = RuntimeStartColdBoot {
        job_id: JobId::new(1, 1),
        worker_id: 7,
        attempt: Attempt(1),
        epoch: PlacementEpoch(2),
        spec_blob: BlobId::ZERO,
        lease_deadline_ms: 60_000,
    };

    assert!(validate_start_cold_boot(&base_config, &req).is_ok());

    let zero_lease = RuntimeStartColdBoot {
        lease_deadline_ms: 0,
        ..req
    };
    let Err(fail) = validate_start_cold_boot(&base_config, &zero_lease) else {
        panic!("expected zero lease_deadline_ms to fail");
    };
    assert_eq!(fail.code, error_codes::RUNTIME_INIT_FAILED);
    assert!(
        fail.message.contains("lease_deadline_ms"),
        "{}",
        fail.message
    );

    let nonzero_spec = RuntimeStartColdBoot {
        spec_blob: BlobId::new(rvisor_protocol::BlobTag(1), [0xab; 32]),
        ..req
    };
    let Err(fail) = validate_start_cold_boot(&base_config, &nonzero_spec) else {
        panic!("expected non-zero spec_blob without overlay disks to fail");
    };
    assert_eq!(fail.code, error_codes::EOPNOTSUPP);
    assert!(fail.message.contains("spec_blob"), "{}", fail.message);

    let overlay_config = MonitorConfig {
        overlay: Some(OverlayDisks {
            lower: PathBuf::from("lower.erofs"),
            upper: PathBuf::from("upper.ext4"),
        }),
        ..base_config
    };
    assert!(validate_start_cold_boot(&overlay_config, &nonzero_spec).is_ok());
}
