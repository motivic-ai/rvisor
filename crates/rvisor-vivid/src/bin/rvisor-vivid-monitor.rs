//! Vivid per-job virtual machine monitor binary.
//!
//! Speaks the `rvisor-warden-control` protocol on a listening Unix domain socket
//! so `rvisor-worker` can supervise a Vivid virtual machine like a warden.

#![forbid(unsafe_code)]

use std::process::ExitCode;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn main() -> ExitCode {
    linux::main_impl()
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() -> ExitCode {
    eprintln!("rvisor-vivid-monitor: unsupported target (requires x86_64 or aarch64 Linux)");
    ExitCode::from(1)
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux {
    use std::env::consts::ARCH;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::time::Duration;

    use rvisor_common::cli::lexopt::{Arg, Parser};
    use rvisor_kernel_platform::kvm::missing::probe_userfaultfd;
    use rvisor_protocol::{PROTOCOL_VERSION, RECORD_VERSION};
    use rvisor_vivid::monitor::{
        DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, MonitorConfig, OverlayDisks, ProbeReport,
        probe_kvm_report, run_monitor,
    };
    use rvisor_warden_control::{WARDEN_BINARY_VERSION_TAG, WardenJobDir};

    #[cfg(target_arch = "aarch64")]
    use rvisor_vivid::arm64::layout::{MAX_VCPUS, MIN_RAM_BYTES, RAM_ALIGN, ram_regions};
    #[cfg(target_arch = "x86_64")]
    use rvisor_vivid::x86_64::layout::{MIN_RAM_BYTES, RAM_ALIGN, ram_regions};
    #[cfg(target_arch = "x86_64")]
    const MAX_VCPUS: u32 = rvisor_vivid::x86_64::boot::MAX_VCPUS as u32;
    const MIN_MEMORY_MIB: u64 = MIN_RAM_BYTES / (1024 * 1024);
    const ALIGN_MIB: u64 = RAM_ALIGN / (1024 * 1024);

    enum Action {
        Help,
        Version,
        WireVersion,
        Probe,
        Run(Box<MonitorConfig>),
    }

    pub(super) fn main_impl() -> ExitCode {
        match parse_args(std::env::args_os().skip(1)) {
            Ok(Action::Help) => {
                print!("{}", usage_text());
                ExitCode::SUCCESS
            }
            Ok(Action::Version) => {
                println!(
                    "{}",
                    rvisor_common::cli::format_version(
                        "rvisor-vivid-monitor",
                        WARDEN_BINARY_VERSION_TAG
                    )
                );
                ExitCode::SUCCESS
            }
            Ok(Action::WireVersion) => {
                println!(
                    "protocol={PROTOCOL_VERSION} min_protocol={PROTOCOL_VERSION} record={RECORD_VERSION}"
                );
                ExitCode::SUCCESS
            }
            Ok(Action::Probe) => {
                let kvm = probe_kvm_report();
                let userfaultfd = probe_userfaultfd();
                if let Err(err) = &kvm {
                    eprintln!(
                        "rvisor-vivid-monitor: kvm: could not create machine: {}",
                        single_line(&err.to_string())
                    );
                }
                if let Err(err) = &userfaultfd {
                    eprintln!(
                        "rvisor-vivid-monitor: userfaultfd: could not open kernel-mode userfaultfd: {err}"
                    );
                }
                print!("{}", probe_line(kvm.ok().as_ref(), userfaultfd.is_ok()));
                ExitCode::SUCCESS
            }
            Ok(Action::Run(config)) => match run_monitor(&config) {
                Ok(_) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("rvisor-vivid-monitor: {}", single_line(&err.to_string()));
                    ExitCode::from(1)
                }
            },
            Err(msg) => {
                eprintln!("rvisor-vivid-monitor: {}", single_line(&msg));
                ExitCode::from(2)
            }
        }
    }

    fn probe_line(report: Option<&ProbeReport>, userfaultfd: bool) -> String {
        let mut line = format!(
            "kvm={} userfaultfd={} arch={ARCH} overlay=1 agent=1",
            u8::from(report.is_some()),
            u8::from(userfaultfd)
        );
        if let Some(report) = report {
            line.push_str(" view=");
            line.push_str(&rvisor_common::hex::encode_lower(&report.view));
            if !report.cpu_tags.is_empty() {
                line.push_str(" cpu_tags=");
                line.push_str(&report.cpu_tags.join(","));
            }
        }
        line.push('\n');
        line
    }

    fn usage_text() -> String {
        format!("\
Usage: rvisor-vivid-monitor [OPTIONS]

Required (unless --job-dir supplies socket and journal defaults):
  --control-socket <path>   Listening Unix domain control socket path
  --exit-journal <path>     Atomic exit-journal file path
  --kernel <path>           Uncompressed Linux kernel (ELF on x86-64, flat Image on arm64)

Optional:
  --job-dir <dir>           Default --control-socket to <dir>/warden.sock and
                            --exit-journal to <dir>/exit.journal
  --initrd <path>           Uncompressed cpio initial RAM disk
  --root-disk <path>        Writable root disk image (opened read-write, never created)
  --lower-disk <path>       Open and attach read-only as /dev/vda (requires --upper-disk and --initrd)
  --upper-disk <path>       Open read-write as /dev/vdb, never created (requires --lower-disk, conflicts with --root-disk)
  --vcpus <n>               Number of vCPUs (default: {DEFAULT_VCPUS}, range: 1..={MAX_VCPUS})
  --memory-mib <n>          Guest RAM in MiB (default: {DEFAULT_MEMORY_MIB}, min: {MIN_MEMORY_MIB}, multiple of {ALIGN_MIB})
  --agent                   Wait for the guest agent on /dev/hvc1 and serve Exec
  --agent-timeout-ms <n>    Time allowed for the agent to answer hello (default: 60000, requires --agent)
  --blob-dir <path>         Local blob store directory for live snapshots and manifest restores
  --base-image <hex>        Base RVIM image BlobId (66-hex) backing --lower-disk for FsDiff & image export
  --pager-socket <path>     Worker pager Unix socket for partial RAM restores
  --cmdline <str>           Extra kernel command-line arguments (ASCII, no NUL)
  --cpu-tag <tag>           Curated CPU generation tag (e.g. intel-sapphire-rapids, amd-zen4)
  -h, --help                Print this help and exit
  -V, --version             Print binary version and exit
  --wire-version            Print wire protocol versions and exit
  --probe                   Probe KVM and kernel-mode userfaultfd and exit
")
    }

    fn parse_args<I>(args: I) -> Result<Action, String>
    where
        I: IntoIterator<Item = OsString>,
    {
        let args: Vec<_> = args.into_iter().collect();
        if args.iter().any(|arg| arg == "--probe") {
            return if args.len() == 1 {
                Ok(Action::Probe)
            } else {
                Err(String::from("--probe must be used alone"))
            };
        }
        let mut parser = Parser::from_args(args);
        let mut job_dir: Option<PathBuf> = None;
        let mut control_socket: Option<PathBuf> = None;
        let mut exit_journal: Option<PathBuf> = None;
        let mut kernel: Option<PathBuf> = None;
        let mut initrd: Option<PathBuf> = None;
        let mut root_disk: Option<PathBuf> = None;
        let mut lower_disk: Option<PathBuf> = None;
        let mut upper_disk: Option<PathBuf> = None;
        let mut vcpus: Option<u8> = None;
        let mut memory_mib: Option<u64> = None;
        let mut agent = None;
        let mut agent_timeout = None;
        let mut blob_dir: Option<PathBuf> = None;
        let mut base_image_id: Option<rvisor_protocol::BlobId> = None;
        let mut pager_socket: Option<PathBuf> = None;
        let mut cmdline: Option<String> = None;
        let mut cpu_tag: Option<String> = None;

        while let Some(arg) = parser.next().map_err(|e| e.to_string())? {
            match arg {
                Arg::Short('h') | Arg::Long("help") => return Ok(Action::Help),
                Arg::Short('V') | Arg::Long("version") => return Ok(Action::Version),
                Arg::Long("wire-version") => return Ok(Action::WireVersion),
                Arg::Long("job-dir") => {
                    let val = take_path(&mut parser, "--job-dir")?;
                    set_once(&mut job_dir, val, "--job-dir")?;
                }
                Arg::Long("control-socket") => {
                    let val = take_path(&mut parser, "--control-socket")?;
                    set_once(&mut control_socket, val, "--control-socket")?;
                }
                Arg::Long("exit-journal") => {
                    let val = take_path(&mut parser, "--exit-journal")?;
                    set_once(&mut exit_journal, val, "--exit-journal")?;
                }
                Arg::Long("kernel") => {
                    let val = take_path(&mut parser, "--kernel")?;
                    set_once(&mut kernel, val, "--kernel")?;
                }
                Arg::Long("initrd") => {
                    let val = take_path(&mut parser, "--initrd")?;
                    set_once(&mut initrd, val, "--initrd")?;
                }
                Arg::Long("root-disk") => {
                    let val = take_path(&mut parser, "--root-disk")?;
                    set_once(&mut root_disk, val, "--root-disk")?;
                }
                Arg::Long("lower-disk") => {
                    let val = take_path(&mut parser, "--lower-disk")?;
                    set_once(&mut lower_disk, val, "--lower-disk")?;
                }
                Arg::Long("upper-disk") => {
                    let val = take_path(&mut parser, "--upper-disk")?;
                    set_once(&mut upper_disk, val, "--upper-disk")?;
                }
                Arg::Long("vcpus") => {
                    let raw_val = take_utf8(&mut parser, "--vcpus")?;
                    let parsed: u8 = raw_val
                        .parse()
                        .map_err(|_| format!("invalid value for --vcpus: {raw_val}"))?;
                    if parsed == 0 || u32::from(parsed) > MAX_VCPUS {
                        return Err(format!(
                            "invalid value for --vcpus: {parsed} (must be in 1..={MAX_VCPUS})"
                        ));
                    }
                    set_once(&mut vcpus, parsed, "--vcpus")?;
                }
                Arg::Long("memory-mib") => {
                    let raw_val = take_utf8(&mut parser, "--memory-mib")?;
                    let parsed: u64 = raw_val
                        .parse()
                        .map_err(|_| format!("invalid value for --memory-mib: {raw_val}"))?;
                    let ram_bytes = parsed
                        .checked_mul(1024 * 1024)
                        .ok_or_else(|| format!("invalid value for --memory-mib: {parsed}"))?;
                    match ram_regions(ram_bytes) {
                        Ok(_) => {}
                        Err(rvisor_vivid::Error::RamSizeOverflow { .. }) => {
                            return Err(format!(
                                "invalid value for --memory-mib: {parsed} (too large for the machine's physical addresses)"
                            ));
                        }
                        Err(_) => {
                            return Err(format!(
                                "invalid value for --memory-mib: {parsed} (must be >= {MIN_MEMORY_MIB} and a multiple of {ALIGN_MIB})"
                            ));
                        }
                    }
                    set_once(&mut memory_mib, parsed, "--memory-mib")?;
                }
                Arg::Long("agent") => set_once(&mut agent, (), "--agent")?,
                Arg::Long("agent-timeout-ms") => {
                    let ms = take_utf8(&mut parser, "--agent-timeout-ms")?
                        .parse::<u64>()
                        .ok()
                        .filter(|&ms| ms > 0)
                        .ok_or_else(|| {
                            String::from("--agent-timeout-ms needs a positive millisecond count")
                        })?;
                    set_once(
                        &mut agent_timeout,
                        Duration::from_millis(ms),
                        "--agent-timeout-ms",
                    )?;
                }
                Arg::Long("blob-dir") => {
                    let val = take_path(&mut parser, "--blob-dir")?;
                    set_once(&mut blob_dir, val, "--blob-dir")?;
                }
                Arg::Long("base-image") => {
                    let val = take_utf8(&mut parser, "--base-image")?;
                    let parsed = rvisor_blob::parse_blob_id_hex(&val)
                        .map_err(|e| format!("invalid value for --base-image: {e}"))?;
                    set_once(&mut base_image_id, parsed, "--base-image")?;
                }
                Arg::Long("pager-socket") => {
                    let val = take_path(&mut parser, "--pager-socket")?;
                    set_once(&mut pager_socket, val, "--pager-socket")?;
                }
                Arg::Long("cmdline") => {
                    let val = take_utf8(&mut parser, "--cmdline")?;
                    if !val.is_ascii() || val.as_bytes().contains(&0) {
                        return Err(String::from(
                            "invalid value for --cmdline: must be ASCII without NUL",
                        ));
                    }
                    set_once(&mut cmdline, val, "--cmdline")?;
                }
                Arg::Long("cpu-tag") => {
                    let val = take_utf8(&mut parser, "--cpu-tag")?;
                    if val.is_empty()
                        || !val
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
                    {
                        return Err(format!("invalid value for --cpu-tag: {val}"));
                    }
                    set_once(&mut cpu_tag, val, "--cpu-tag")?;
                }
                other => return Err(other.unexpected().to_string()),
            }
        }

        let overlay = match (lower_disk, upper_disk) {
            (None, None) => None,
            (Some(lower), Some(upper)) => {
                if root_disk.is_some() {
                    return Err("--lower-disk and --upper-disk conflict with --root-disk".into());
                }
                if initrd.is_none() {
                    return Err("--lower-disk and --upper-disk require --initrd".into());
                }
                Some(OverlayDisks { lower, upper })
            }
            _ => return Err("--lower-disk and --upper-disk must be given together".into()),
        };
        if overlay.is_some()
            && cmdline
                .as_deref()
                .is_some_and(|text| names_key(text, &["rvisor.lower", "rvisor.upper"]))
        {
            return Err(
                "--cmdline may not name rvisor.lower or rvisor.upper with --lower-disk and --upper-disk"
                    .into(),
            );
        }

        if let Some(dir) = job_dir {
            let layout = WardenJobDir::new(dir);
            if control_socket.is_none() {
                control_socket = Some(layout.control_socket_path());
            }
            if exit_journal.is_none() {
                exit_journal = Some(layout.exit_journal_path());
            }
        }

        let control_socket = control_socket
            .ok_or_else(|| String::from("missing required flag: --control-socket"))?;
        let exit_journal =
            exit_journal.ok_or_else(|| String::from("missing required flag: --exit-journal"))?;
        let kernel = kernel.ok_or_else(|| String::from("missing required flag: --kernel"))?;

        let cmdline = cmdline.unwrap_or_default();
        if agent.is_none() && agent_timeout.is_some() {
            return Err("--agent-timeout-ms requires --agent".into());
        }
        if agent.is_some() && names_key(&cmdline, &["rvisor.agent"]) {
            return Err("--agent conflicts with rvisor.agent in --cmdline".into());
        }
        Ok(Action::Run(Box::new(MonitorConfig {
            control_socket,
            exit_journal,
            kernel,
            initrd,
            root_disk,
            overlay,
            vcpus: vcpus.unwrap_or(DEFAULT_VCPUS),
            memory_mib: memory_mib.unwrap_or(DEFAULT_MEMORY_MIB),
            agent_timeout: agent.map(|()| agent_timeout.unwrap_or(Duration::from_secs(60))),
            cmdline,
            cpu_tag,
            blob_dir,
            base_image_id,
            pager_socket,
        })))
    }

    /// Whether any piece of the text could reach the runtime's init as one of `keys`. Wider
    /// than the init's own reading on purpose: quotes and a bare `--` change what the init
    /// reads, and this splits at every quote and looks past every `--`.
    fn names_key(cmdline: &str, keys: &[&str]) -> bool {
        cmdline
            .split(|c: char| c.is_ascii_whitespace() || c == '\x0b' || c == '"')
            .any(|piece| {
                piece
                    .split('=')
                    .next()
                    .is_some_and(|key| keys.contains(&key))
            })
    }

    fn take_path(parser: &mut Parser, flag: &str) -> Result<PathBuf, String> {
        let v = parser.value().map_err(|e| e.to_string())?;
        if v.is_empty() {
            return Err(format!("empty value for {flag}"));
        }
        Ok(PathBuf::from(v))
    }

    fn take_utf8(parser: &mut Parser, flag: &str) -> Result<String, String> {
        let v = parser.value().map_err(|e| e.to_string())?;
        v.into_string()
            .map_err(|_| format!("invalid UTF-8 value for {flag}"))
    }

    fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), String> {
        if slot.is_some() {
            return Err(format!("duplicate flag: {flag}"));
        }
        *slot = Some(value);
        Ok(())
    }

    fn single_line(s: &str) -> String {
        s.replace(['\r', '\n'], " ")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn args(items: &[&str]) -> Vec<OsString> {
            items.iter().map(OsString::from).collect()
        }

        #[test]
        fn probe_must_be_used_alone() {
            assert!(matches!(parse_args(args(&["--probe"])), Ok(Action::Probe)));
            assert!(parse_args(args(&["--help", "--probe"])).is_err());
            assert!(parse_args(args(&["--probe", "--help"])).is_err());
        }

        #[test]
        fn probe_formats_each_capability_independently() {
            let digest = std::array::from_fn(|i| i as u8);
            let hex = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
            let no_tags = ProbeReport {
                view: digest,
                cpu_tags: Vec::new(),
            };
            let with_tags = ProbeReport {
                view: digest,
                cpu_tags: vec!["intel-ice-lake", "intel-sapphire-rapids"],
            };
            for userfaultfd in [false, true] {
                let uffd = u8::from(userfaultfd);
                assert_eq!(
                    probe_line(None, userfaultfd),
                    format!("kvm=0 userfaultfd={uffd} arch={ARCH} overlay=1 agent=1\n")
                );
                assert_eq!(
                    probe_line(Some(&no_tags), userfaultfd),
                    format!("kvm=1 userfaultfd={uffd} arch={ARCH} overlay=1 agent=1 view={hex}\n")
                );
                assert_eq!(
                    probe_line(Some(&with_tags), userfaultfd),
                    format!(
                        "kvm=1 userfaultfd={uffd} arch={ARCH} overlay=1 agent=1 view={hex} cpu_tags=intel-ice-lake,intel-sapphire-rapids\n"
                    )
                );
            }
        }

        #[test]
        fn parses_and_validates_cpu_tag_flag() {
            let action = parse_args(args(&[
                "--job-dir",
                "/run/job1",
                "--kernel",
                "/vmlinux",
                "--cpu-tag",
                "intel-sapphire-rapids",
            ]))
            .expect("valid --cpu-tag");
            let Action::Run(cfg) = action else {
                panic!("expected Action::Run");
            };
            assert_eq!(cfg.cpu_tag.as_deref(), Some("intel-sapphire-rapids"));

            for bad in [
                &["--cpu-tag="][..],
                &["--cpu-tag", "bad tag"],
                &["--cpu-tag=amd-zen4", "--cpu-tag=amd-zen5"],
            ] {
                let mut argv = args(&["--job-dir", "/run/job1", "--kernel", "/vmlinux"]);
                argv.extend(args(bad));
                assert!(parse_args(argv).is_err(), "expected error for {bad:?}");
            }
        }

        #[test]
        fn parses_required_and_optional_flags() {
            let action = parse_args(args(&[
                "--control-socket",
                "/tmp/s.sock",
                "--exit-journal",
                "/tmp/s.exit",
                "--kernel",
                "/tmp/vmlinux",
                "--initrd",
                "boot.cpio",
                "--root-disk=/tmp/rootfs.ext4",
                "--vcpus",
                "2",
                "--memory-mib",
                "128",
                "--cmdline",
                "init=/sbin/vivid-init",
                "--blob-dir",
                "/tmp/blobs",
                "--pager-socket=/tmp/pager.sock",
            ]))
            .expect("valid args");

            let Action::Run(cfg) = action else {
                panic!("expected Action::Run");
            };
            assert_eq!(cfg.control_socket, PathBuf::from("/tmp/s.sock"));
            assert_eq!(cfg.exit_journal, PathBuf::from("/tmp/s.exit"));
            assert_eq!(cfg.kernel, PathBuf::from("/tmp/vmlinux"));
            assert_eq!(cfg.initrd, Some(PathBuf::from("boot.cpio")));
            assert_eq!(cfg.root_disk, Some(PathBuf::from("/tmp/rootfs.ext4")));
            assert_eq!(cfg.vcpus, 2);
            assert_eq!(cfg.memory_mib, 128);
            assert_eq!(cfg.cmdline, "init=/sbin/vivid-init");
            assert_eq!(cfg.blob_dir, Some(PathBuf::from("/tmp/blobs")));
            assert_eq!(cfg.pager_socket, Some(PathBuf::from("/tmp/pager.sock")));
        }

        #[test]
        fn parses_overlay_disks() {
            let action = parse_args(args(&[
                "--job-dir",
                "job",
                "--kernel",
                "kernel",
                "--initrd",
                "initrd",
                "--lower-disk",
                "lower",
                "--upper-disk=upper",
                "--cmdline",
                "rvisor.lower_opts=dax=always rvisor.overlay_opts=index=off -- arg",
            ]))
            .expect("valid overlay");
            let Action::Run(cfg) = action else {
                panic!("expected Action::Run")
            };
            assert_eq!(
                cfg.overlay,
                Some(OverlayDisks {
                    lower: "lower".into(),
                    upper: "upper".into(),
                })
            );
            assert_eq!(cfg.root_disk, None);
            assert_eq!(cfg.initrd, Some("initrd".into()));
            assert_eq!(
                cfg.cmdline,
                "rvisor.lower_opts=dax=always rvisor.overlay_opts=index=off -- arg"
            );
        }

        #[test]
        fn rejects_invalid_overlay_flags() {
            for (flags, reason) in [
                (&["--lower-disk=l", "--initrd=i"][..], "--upper-disk"),
                (&["--upper-disk=u", "--initrd=i"], "--lower-disk"),
                (
                    &[
                        "--lower-disk=l",
                        "--upper-disk=u",
                        "--initrd=i",
                        "--root-disk=r",
                    ],
                    "--root-disk",
                ),
                (&["--lower-disk=l", "--upper-disk=u"], "--initrd"),
                (
                    &[
                        "--lower-disk=l",
                        "--upper-disk=u",
                        "--initrd=i",
                        "--cmdline",
                        "quiet rvisor.upper=/dev/vdc",
                    ],
                    "--cmdline may not name",
                ),
                (
                    &["--lower-disk=l", "--lower-disk=m"],
                    "duplicate flag: --lower-disk",
                ),
                (
                    &["--upper-disk=u", "--upper-disk=v"],
                    "duplicate flag: --upper-disk",
                ),
            ] {
                let mut argv = args(&["--job-dir", "job", "--kernel", "kernel"]);
                argv.extend(args(flags));
                let err = parse_args(argv).err().unwrap();
                assert!(err.contains(reason), "{flags:?}: {err}");
            }
        }

        #[test]
        fn overlay_refuses_a_cmdline_that_names_its_disks() {
            for cmdline in [
                "rvisor.lower=/dev/vdc",
                "quiet rvisor.upper=/dev/vdc",
                "\"rvisor.lower=/dev/vdc\"",
                "rvisor.upper=\"/dev/vdc\"",
                "rvisor.lower",
                "\"rvisor.upper\"",
                "label=\"a -- b\" rvisor.upper=/dev/vda",
                "quiet\x0brvisor.lower=/dev/vdb",
                "quiet\trvisor.lower=/dev/vdb",
                "-- rvisor.lower=/dev/vdc",
            ] {
                let err = parse_args(args(&[
                    "--job-dir",
                    "job",
                    "--kernel",
                    "kernel",
                    "--initrd=i",
                    "--lower-disk=l",
                    "--upper-disk=u",
                    "--cmdline",
                    cmdline,
                ]))
                .err()
                .unwrap_or_else(|| panic!("accepted {cmdline:?}"));
                assert!(err.contains("--cmdline may not name"), "{cmdline:?}: {err}");
                assert!(
                    parse_args(args(&[
                        "--job-dir",
                        "job",
                        "--kernel",
                        "kernel",
                        "--cmdline",
                        cmdline
                    ]))
                    .is_ok(),
                    "refused {cmdline:?} without the pair"
                );
            }
        }

        #[test]
        fn job_dir_supplies_socket_and_journal_defaults() {
            let action =
                parse_args(args(&["--job-dir", "/run/job1", "--kernel", "/vmlinux"])).expect("ok");
            let Action::Run(cfg) = action else {
                panic!("expected Action::Run");
            };
            assert_eq!(cfg.control_socket, PathBuf::from("/run/job1/warden.sock"));
            assert_eq!(cfg.exit_journal, PathBuf::from("/run/job1/exit.journal"));
            assert_eq!(cfg.initrd, None);
            assert_eq!(cfg.vcpus, DEFAULT_VCPUS);
            assert_eq!(cfg.memory_mib, DEFAULT_MEMORY_MIB);
            assert_eq!(cfg.blob_dir, None);
            assert_eq!(cfg.pager_socket, None);
        }

        #[test]
        fn rejects_bad_flags() {
            for flags in [
                &["--initrd"][..],
                &["--initrd="],
                &["--initrd=a", "--initrd=b"],
            ] {
                let err = parse_args(args(flags)).err().unwrap();
                assert!(err.contains("--initrd"));
            }
            for flags in [
                &["--blob-dir"][..],
                &["--blob-dir="],
                &["--blob-dir=a", "--blob-dir=b"],
            ] {
                let err = parse_args(args(flags)).err().unwrap();
                assert!(err.contains("--blob-dir"), "{flags:?}: {err}");
            }
            for flags in [
                &["--pager-socket"][..],
                &["--pager-socket="],
                &["--pager-socket=a", "--pager-socket=b"],
            ] {
                let err = parse_args(args(flags)).err().unwrap();
                assert!(err.contains("--pager-socket"), "{flags:?}: {err}");
            }
            let err = parse_args(args(&["--unknown-flag", "/tmp"])).err().unwrap();
            assert!(err.contains("--unknown-flag"));

            let err = parse_args(args(&["--control-socket"])).err().unwrap();
            assert!(err.contains("--control-socket"));

            let mib = (u64::MAX >> 20) - 1;
            let err = parse_args(args(&["--memory-mib", &mib.to_string()]))
                .err()
                .unwrap();
            assert!(err.contains("too large"), "{err}");
            let err = parse_args(args(&["--memory-mib", "2"])).err().unwrap();
            assert!(err.contains("must be >= "), "{err}");

            let err = parse_args(args(&["--control-socket", "/s", "--exit-journal", "/j"]))
                .err()
                .unwrap();
            assert!(err.contains("--kernel"));

            let err = parse_args(args(&["--control-socket", "/s", "--kernel", "/k"]))
                .err()
                .unwrap();
            assert!(err.contains("--exit-journal"));

            let err = parse_args(args(&[
                "--control-socket",
                "/s",
                "--exit-journal",
                "/j",
                "--kernel",
                "/k",
                "--vcpus",
                "0",
            ]))
            .err()
            .unwrap();
            assert!(err.contains("--vcpus"));

            let err = parse_args(args(&[
                "--control-socket",
                "/s",
                "--exit-journal",
                "/j",
                "--kernel",
                "/k",
                "--memory-mib",
                "33",
            ]))
            .err()
            .unwrap();
            assert!(err.contains("--memory-mib"));
        }
    }
}
