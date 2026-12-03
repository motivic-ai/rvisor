#![forbid(unsafe_code)]

//! The Vivid host files a deployment installs, and the manifest bit that says an image has them.

use rvisor_infra_ami::{
    ARCH_X86_64, AmiManifest, AmiManifestError, BinaryVersion, HostFeatures, MachineRegistry,
};

const RULE: &str = include_str!("../host/vivid/70-rvisor-userfaultfd.rules");
const SYSUSERS: &str = include_str!("../host/vivid/rvisor-vivid.sysusers.conf");
const SANDBOX: &str = include_str!("../host/vivid/rvisor-vivid-monitor.sandbox.conf");
const README: &str = include_str!("../host/vivid/README.md");

fn manifest(features: HostFeatures, sysctls: &[(&str, &str)]) -> AmiManifest {
    AmiManifest {
        ami_id: "ami-0123456789abcdef0".to_owned(),
        region: "us-west".to_owned(),
        arch: ARCH_X86_64.to_owned(),
        kernel_version: "6.12.18-rvisor".to_owned(),
        worker_version: BinaryVersion(12),
        warden_version: BinaryVersion(12),
        rootfs_sha256: [0xAB; 32],
        kernel_cmdline: vec!["console=ttyS0".to_owned()],
        sysctl_profile: sysctls
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        registry_digest: MachineRegistry::builtin().registry_digest(),
        host_features: features,
    }
}

#[test]
fn the_udev_rule_gives_the_device_to_the_monitor_group_and_nothing_else() {
    assert_eq!(
        RULE,
        "KERNEL==\"userfaultfd\", SUBSYSTEM==\"misc\", GROUP=\"rvisor-vivid\", MODE=\"0660\"\n"
    );
}

#[test]
fn the_sysusers_file_creates_the_account_in_its_group_and_in_kvm() {
    let lines: Vec<&str> = SYSUSERS.lines().collect();
    assert_eq!(
        lines,
        [
            "g rvisor-vivid -",
            "u rvisor-vivid - \"rvisor Vivid monitor\" - -",
            "m rvisor-vivid kvm",
        ]
    );
}

#[test]
fn the_sandbox_fragment_grants_two_devices_and_no_capability() {
    let mut lines = SANDBOX.lines();
    assert_eq!(lines.next(), Some("[Service]"));
    let props: Vec<(&str, &str)> = lines
        .map(|l| l.split_once('=').expect("a Key=Value line"))
        .collect();
    let get = |key: &str| -> Vec<&str> {
        props
            .iter()
            .filter(|(k, _)| *k == key)
            .map(|(_, v)| *v)
            .collect()
    };

    assert_eq!(get("User"), ["rvisor-vivid"]);
    assert_eq!(get("Group"), ["rvisor-vivid"]);
    assert_eq!(get("SupplementaryGroups"), ["kvm"]);
    assert_eq!(get("NoNewPrivileges"), ["yes"]);
    assert_eq!(get("CapabilityBoundingSet"), [""]);
    assert_eq!(get("AmbientCapabilities"), [""]);
    assert_eq!(get("DevicePolicy"), ["closed"]);
    assert_eq!(
        get("DeviceAllow"),
        ["/dev/kvm rw", "/dev/userfaultfd rw"],
        "the monitor's unit opens these two devices and no other"
    );
    for key in [
        "ProtectKernelTunables",
        "ProtectKernelModules",
        "ProtectControlGroups",
        "ProtectHome",
        "PrivateTmp",
        "RestrictSUIDSGID",
        "LockPersonality",
    ] {
        assert_eq!(get(key), ["yes"], "{key}");
    }
    assert_eq!(get("ProtectSystem"), ["strict"]);
    assert_eq!(get("RestrictAddressFamilies"), ["AF_UNIX"]);
    assert!(get("ExecStart").is_empty());
}

#[test]
fn no_host_file_adds_a_capability_or_loosens_the_sysctl() {
    for (name, text) in [("rule", RULE), ("sysusers", SYSUSERS), ("sandbox", SANDBOX)] {
        assert!(!text.contains("CAP_"), "{name} names a capability");
        assert!(
            !text.contains("unprivileged_userfaultfd"),
            "{name} touches the sysctl"
        );
    }
    assert!(!README.contains("unprivileged_userfaultfd=1"));
    assert!(!README.contains("unprivileged_userfaultfd = 1"));
}

#[test]
fn the_manifest_digest_covers_host_features() {
    let plain = manifest(HostFeatures::NONE, &[]);
    let vivid = manifest(HostFeatures::VIVID_USERFAULTFD, &[]);
    assert_eq!(plain.validate(), Ok(()));
    assert_eq!(vivid.validate(), Ok(()));
    assert_ne!(plain.manifest_digest(), vivid.manifest_digest());
    assert_eq!(
        vivid.manifest_digest(),
        manifest(HostFeatures::VIVID_USERFAULTFD, &[]).manifest_digest()
    );
    assert_eq!(HostFeatures::default(), HostFeatures::NONE);
    assert!(
        vivid
            .host_features
            .contains(HostFeatures::VIVID_USERFAULTFD)
    );
    assert!(
        !plain
            .host_features
            .contains(HostFeatures::VIVID_USERFAULTFD)
    );
}

#[test]
fn host_features_have_stable_names() {
    assert_eq!(
        HostFeatures::from_name("vivid-userfaultfd"),
        Some(HostFeatures::VIVID_USERFAULTFD)
    );
    assert_eq!(HostFeatures::from_name("Vivid-Userfaultfd"), None);
    assert_eq!(HostFeatures::from_name(""), None);
    assert_eq!(
        HostFeatures::NONE.with(HostFeatures::VIVID_USERFAULTFD),
        HostFeatures::VIVID_USERFAULTFD
    );
}

#[test]
fn an_image_with_the_rule_keeps_the_userfaultfd_sysctl_restrictive() {
    let key = "vm.unprivileged_userfaultfd";
    assert_eq!(
        manifest(HostFeatures::VIVID_USERFAULTFD, &[(key, "0")]).validate(),
        Ok(())
    );
    assert_eq!(
        manifest(HostFeatures::VIVID_USERFAULTFD, &[(key, "1")]).validate(),
        Err(AmiManifestError::UnrestrictedUserfaultfd("1".to_owned()))
    );
    // Without the feature the manifest makes no claim about the device, as before.
    assert_eq!(
        manifest(HostFeatures::NONE, &[(key, "1")]).validate(),
        Ok(())
    );
}
