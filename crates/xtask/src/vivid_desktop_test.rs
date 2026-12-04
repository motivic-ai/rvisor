use std::fs;
use std::os::unix::fs::symlink;

use super::{
    DESKTOP_ROOTFS_IMAGE, DesktopBuildStamp, VIVID_DESKTOP_BUILDER_VERSION, desktop_arch_spec,
    format_desktop_manifest, resolve_staging_sbin, should_reuse_desktop,
};
use crate::fixtures::{FixtureArch, FixtureArgs, parse_fixture_args};
use crate::vivid_fixture::VividArch;

#[test]
fn arch_spec_maps_x86_64_and_arm64() {
    let x86 = desktop_arch_spec(VividArch::X86_64);
    assert_eq!(x86.name, "x86_64");
    assert_eq!(x86.out_dir_name, "x86_64-vivid-desktop");
    assert_eq!(x86.docker_platform, "linux/amd64");
    assert_eq!(x86.image_tag, "rvisor-vivid-desktop:x86_64");

    let arm = desktop_arch_spec(VividArch::Arm64);
    assert_eq!(arm.name, "arm64");
    assert_eq!(arm.out_dir_name, "arm64-vivid-desktop");
    assert_eq!(arm.docker_platform, "linux/arm64");
    assert_eq!(arm.image_tag, "rvisor-vivid-desktop:arm64");
}

#[test]
fn stamp_roundtrip_and_invalid_parse() {
    let stamp = DesktopBuildStamp {
        inputs_sha256: "aaa".to_owned(),
        rootfs_sha256: "bbb".to_owned(),
        manifest_sha256: "ccc".to_owned(),
    };
    let text = stamp.to_text();
    assert_eq!(DesktopBuildStamp::parse(&text), Some(stamp));

    assert_eq!(DesktopBuildStamp::parse(""), None);
    assert_eq!(
        DesktopBuildStamp::parse("inputs_sha256=aaa\nrootfs-desktop.ext4_sha256=bbb\n"),
        None
    );
    assert_eq!(
        DesktopBuildStamp::parse(
            "inputs_sha256=aaa\nrootfs-desktop.ext4_sha256=bbb\nMANIFEST_sha256=ccc\nextra=1\n"
        ),
        None
    );
    assert_eq!(
        DesktopBuildStamp::parse(
            "inputs_sha256=\nrootfs-desktop.ext4_sha256=bbb\nMANIFEST_sha256=ccc\n"
        ),
        None
    );
}

#[test]
fn should_reuse_desktop_checks_inputs_and_artifact_digests() {
    let stamp = DesktopBuildStamp {
        inputs_sha256: "in-1".to_owned(),
        rootfs_sha256: "img-1".to_owned(),
        manifest_sha256: "man-1".to_owned(),
    };

    assert!(!should_reuse_desktop(None, "in-1", |_| Ok(Some("x".to_owned()))).unwrap());

    assert!(!should_reuse_desktop(Some(&stamp), "in-2", |_| Ok(Some("img-1".to_owned()))).unwrap());

    let ok = should_reuse_desktop(Some(&stamp), "in-1", |name| match name {
        DESKTOP_ROOTFS_IMAGE => Ok(Some("img-1".to_owned())),
        "MANIFEST" => Ok(Some("man-1".to_owned())),
        _ => Ok(None),
    })
    .unwrap();
    assert!(ok);

    let stale_img = should_reuse_desktop(Some(&stamp), "in-1", |name| match name {
        DESKTOP_ROOTFS_IMAGE => Ok(Some("img-other".to_owned())),
        "MANIFEST" => Ok(Some("man-1".to_owned())),
        _ => Ok(None),
    })
    .unwrap();
    assert!(!stale_img);

    let missing_manifest = should_reuse_desktop(Some(&stamp), "in-1", |name| match name {
        DESKTOP_ROOTFS_IMAGE => Ok(Some("img-1".to_owned())),
        _ => Ok(None),
    })
    .unwrap();
    assert!(!missing_manifest);
}

#[test]
fn format_desktop_manifest_contains_expected_fields() {
    let manifest =
        format_desktop_manifest("x86_64", "linux/amd64", "df-sha", "agent-sha", "img-sha");
    assert!(manifest.contains("arch=x86_64\n"));
    assert!(manifest.contains("docker_platform=linux/amd64\n"));
    assert!(manifest.contains(&format!(
        "builder_version={VIVID_DESKTOP_BUILDER_VERSION}\n"
    )));
    assert!(manifest.contains("dockerfile_sha256=df-sha\n"));
    assert!(manifest.contains("vivid_agent_sha256=agent-sha\n"));
    assert!(manifest.contains("rootfs-desktop.ext4_sha256=img-sha\n"));
}

#[test]
fn resolve_staging_sbin_avoids_escaping_absolute_symlink() {
    let tmp = tempfile::Builder::new()
        .prefix("xtask-vivid-desktop-sbin-")
        .tempdir()
        .unwrap();
    let merged = tmp.path().join("merged");
    fs::create_dir_all(&merged).unwrap();
    symlink("/usr/sbin", merged.join("sbin")).unwrap();
    let resolved = resolve_staging_sbin(&merged).unwrap();
    assert_eq!(resolved, merged.join("usr").join("sbin"));
    assert!(resolved.is_dir());

    let plain = tmp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    let resolved_plain = resolve_staging_sbin(&plain).unwrap();
    assert_eq!(resolved_plain, plain.join("sbin"));
    assert!(resolved_plain.is_dir());
}

#[test]
fn parse_fixture_args_handles_vivid_desktop_flag() {
    let parse = |args: &[&str]| {
        parse_fixture_args(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    };
    assert_eq!(
        parse(&["--vivid", "--vivid-desktop", "--arch", "x86_64"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::X86_64,
            ubuntu: false,
            vivid: true,
            vivid_agent: None,
            vivid_initrd: false,
            vivid_desktop: true,
        }
    );
    assert_eq!(
        parse(&["--vivid-desktop", "--arch", "x86_64"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::X86_64,
            ubuntu: false,
            vivid: false,
            vivid_agent: None,
            vivid_initrd: false,
            vivid_desktop: true,
        }
    );
    assert_eq!(
        parse(&["--vivid-desktop", "--vivid-agent", "built"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::Auto,
            ubuntu: false,
            vivid: false,
            vivid_agent: Some(std::path::PathBuf::from("built")),
            vivid_initrd: false,
            vivid_desktop: true,
        }
    );
}
