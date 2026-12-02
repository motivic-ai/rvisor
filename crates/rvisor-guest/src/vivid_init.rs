//! PID 1 for a Vivid guest booted from a disk or an external initramfs.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::path::Path;
use std::thread;
use std::time::Duration;

use rustix::fs::{FileType, Mode, OFlags, fstat, makedev, open};
use rustix::io::Errno;
use rustix::mount::{MountFlags, mount, mount_move};
use rustix::process::{WaitOptions, chroot, wait};
use rustix::system::{RebootCommand, reboot};

use crate::agent::{AgentConfig, serve_channel};

#[derive(Debug, PartialEq)]
struct Boot<'a> {
    disks: Option<(&'a str, &'a str)>,
    lower_opts: &'a str,
    overlay_opts: &'a str,
    agent: &'a str,
}

/// The kernel's own rule for its command line: a space inside double quotes does not end a
/// word, and the quotes around a word or its value are not part of it.
fn words(cmdline: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut quoted = false;
    cmdline
        .strip_suffix('\n')
        .unwrap_or(cmdline)
        .split(move |c: char| {
            quoted ^= c == '"';
            !quoted && (c.is_ascii_whitespace() || c == '\x0b')
        })
        .filter(|word| !word.is_empty())
        .map(|word| {
            let quoted_word = word.starts_with('"');
            let word = word.strip_prefix('"').unwrap_or(word);
            let equals = word.match_indices('=').find(|&(i, _)| i != 0);
            let word = if quoted_word || equals.is_some_and(|(i, _)| word[i + 1..].starts_with('"'))
            {
                word.strip_suffix('"').unwrap_or(word)
            } else {
                word
            };
            match equals {
                Some((i, _)) => {
                    let value = &word[i + 1..];
                    (&word[..i], value.strip_prefix('"').unwrap_or(value))
                }
                None => (word, ""),
            }
        })
}

fn parse(cmdline: &str) -> Result<Boot<'_>, String> {
    let mut lower = None;
    let mut upper = None;
    let mut boot = Boot {
        disks: None,
        lower_opts: "",
        overlay_opts: "",
        agent: "/dev/hvc1",
    };
    for (key, value) in words(cmdline) {
        match key {
            "rvisor.lower" | "rvisor.upper" | "rvisor.agent" if value.is_empty() => {
                return Err(format!("{key} needs a device"));
            }
            "rvisor.lower" => lower = Some(value),
            "rvisor.upper" => upper = Some(value),
            "rvisor.agent" => boot.agent = value,
            "rvisor.lower_opts" => boot.lower_opts = value,
            "rvisor.overlay_opts" => boot.overlay_opts = value,
            _ => {}
        }
    }
    boot.disks = match (lower, upper) {
        (None, None) => None,
        (Some(l), Some(u)) => Some((l, u)),
        _ => return Err("rvisor.lower and rvisor.upper must be given together".into()),
    };
    Ok(boot)
}

fn step<T, E: std::fmt::Display>(
    name: &str,
    path: &str,
    result: Result<T, E>,
) -> Result<T, String> {
    result.map_err(|err| format!("{name}: {path}: {err}"))
}

fn require_directory(path: &str) -> Result<(), String> {
    if step("mountpoint", path, fs::symlink_metadata(path))?.is_dir() {
        Ok(())
    } else {
        Err(format!("mountpoint: {path}: expected a directory"))
    }
}

fn create_directory(path: &str) -> Result<(), String> {
    match fs::create_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => require_directory(path),
        result => step("mkdir", path, result),
    }
}

fn mount_if_missing(path: &str, kind: &str) -> Result<(), String> {
    let mounted = if path == "/proc" {
        step("statfs", path, rustix::fs::statfs(path))?.f_type == rustix::fs::PROC_SUPER_MAGIC
    } else {
        let info = "/proc/self/mountinfo";
        step("read", info, fs::read_to_string(info))?
            .lines()
            .any(|line| line.split_ascii_whitespace().nth(4) == Some(path))
    };
    if !mounted {
        step(
            "mount",
            path,
            mount(kind, path, kind, MountFlags::empty(), None),
        )?;
    }
    Ok(())
}

fn mount_disks(lower: &str, upper: &str, lower_opts: &str) -> Result<(), String> {
    for path in ["/lower", "/upper", "/newroot"] {
        create_directory(path)?;
    }
    let opts = step("lower options", lower, CString::new(lower_opts))?;
    step(
        "mount lower",
        lower,
        mount(
            lower,
            "/lower",
            "erofs",
            MountFlags::RDONLY,
            opts.as_c_str(),
        ),
    )?;
    step(
        "mount upper",
        upper,
        mount(upper, "/upper", "ext4", MountFlags::empty(), None),
    )
}

fn mount_overlay(extra: &str) -> Result<(), String> {
    require_directory("/upper/upper")?;
    require_directory("/upper/work")?;
    let mut options = String::from("lowerdir=/lower,upperdir=/upper/upper,workdir=/upper/work");
    if !extra.is_empty() {
        options.push(',');
        options.push_str(extra);
    }
    let options = step("overlay options", "/newroot", CString::new(options))?;
    step(
        "mount overlay",
        "/newroot",
        mount(
            "overlay",
            "/newroot",
            "overlay",
            MountFlags::empty(),
            options.as_c_str(),
        ),
    )
}

fn switch_root() -> Result<(), String> {
    // Only discard files from our initramfs. A disk boot may also supply devices.
    const RAMFS_MAGIC: rustix::fs::FsWord = 0x8584_58f6;
    const TMPFS_MAGIC: rustix::fs::FsWord = 0x0102_1994;
    let root_type = step("statfs", "/", rustix::fs::statfs("/"))?.f_type;
    let unpacked = matches!(root_type, RAMFS_MAGIC | TMPFS_MAGIC)
        && step("readlink", "/proc/self/exe", std::env::current_exe())? == Path::new("/init");
    for path in ["/dev", "/proc", "/sys"] {
        let dest = format!("/newroot{path}");
        require_directory(&dest)?;
        step("move mount", &dest, mount_move(path, dest.as_str()))?;
    }
    if unpacked {
        for path in ["/init", "/dev/console"] {
            step("unlink", path, fs::remove_file(path))?;
        }
        for path in ["/dev", "/proc", "/sys", "/run"] {
            step("rmdir", path, fs::remove_dir(path))?;
        }
    }
    step("chdir", "/newroot", std::env::set_current_dir("/newroot"))?;
    step("move root", "/", mount_move(".", "/"))?;
    step("chroot", ".", chroot("."))?;
    step("chdir", "/", std::env::set_current_dir("/"))
}

fn start(config: AgentConfig) -> Result<(), String> {
    for (path, kind) in [("/proc", "proc"), ("/sys", "sysfs"), ("/dev", "devtmpfs")] {
        create_directory(path)?;
        mount_if_missing(path, kind)?;
    }
    let path = "/proc/cmdline";
    let cmdline = step("read", path, fs::read_to_string(path))?;
    let boot = step("parse", path, parse(&cmdline))?;
    if let Some((lower, upper)) = boot.disks {
        mount_disks(lower, upper, boot.lower_opts)?;
        mount_overlay(boot.overlay_opts)?;
        switch_root()?;
        require_directory("/run")?;
    } else {
        create_directory("/run")?;
    }
    mount_if_missing("/run", "tmpfs")?;
    let device = boot.agent.to_owned();
    step(
        "start agent",
        boot.agent,
        thread::Builder::new().spawn(move || {
            let result = step("serve", &device, serve_channel(Path::new(&device), config));
            power_off(result.err().as_deref());
        }),
    )?;

    // Linux reparents orphans to the thread group leader. __WNOTHREAD leaves
    // children spawned by exec worker threads for their ChildGuard to wait on.
    const WNOTHREAD: WaitOptions = WaitOptions::from_bits_retain(0x2000_0000);
    loop {
        match wait(WNOTHREAD) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(Errno::CHILD) => thread::sleep(Duration::from_millis(250)),
            Err(e) => return step("wait", "/proc/1", Err(e)),
        }
    }
}

fn is_console(fd: impl AsFd) -> bool {
    fstat(fd).is_ok_and(|s| {
        FileType::from_raw_mode(s.st_mode) == FileType::CharacterDevice
            && s.st_rdev == makedev(5, 1)
    })
}

fn open_console(path: &Path) -> Option<File> {
    let fd = open(
        path,
        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    is_console(&fd).then(|| File::from(fd))
}

fn power_off(error: Option<&str>) -> ! {
    if let Some(error) = error {
        let line = format!("rvisor-init: {error}");
        let logged = writeln!(io::stderr(), "{line}").is_ok();
        if !(logged && is_console(io::stderr()))
            && let Some(mut console) = open_console(Path::new("/dev/console"))
        {
            let _ = writeln!(console, "{line}");
        }
    }
    rustix::fs::sync();
    let _ = reboot(RebootCommand::PowerOff);
    loop {
        thread::park();
    }
}

/// Assemble the root, serve and reap for the life of the machine.
pub fn run(config: AgentConfig) -> ! {
    assert_eq!(std::process::id(), 1, "Vivid init requires PID 1");
    power_off(start(config).err().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("rvisor-init-{label}-{}", std::process::id()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cmdline_disks_options_and_override() {
        let expected = Boot {
            disks: Some(("/dev/a", "/dev/b")),
            lower_opts: "dax=always",
            overlay_opts: "index=off",
            agent: "/dev/new",
        };
        for words in [
            "rvisor.agent=/dev/old unknown=x rvisor.lower=/dev/a rvisor.upper=/dev/b rvisor.lower_opts=dax=always rvisor.overlay_opts=index=off rvisor.agent=/dev/new",
            "rvisor.overlay_opts=index=off rvisor.upper=/dev/b rvisor.agent=/dev/new rvisor.lower_opts=dax=always rvisor.lower=/dev/a",
        ] {
            assert_eq!(parse(words).unwrap(), expected);
        }
    }

    #[test]
    fn cmdline_without_disks_and_empty_options() {
        let boot =
            parse("root=/dev/vda rvisor.unknown= rvisor.lower_opts= rvisor.overlay_opts=").unwrap();
        assert_eq!(
            boot,
            Boot {
                disks: None,
                lower_opts: "",
                overlay_opts: "",
                agent: "/dev/hvc1"
            }
        );
    }

    #[test]
    fn cmdline_quotes_join_a_word_and_are_dropped() {
        let boot = parse(
            "other=\"x rvisor.agent=/dev/wrong y\" rvisor.lower_opts=\"dax=always\" \"rvisor.agent=/dev/hvc2\"\n",
        )
        .unwrap();
        assert_eq!((boot.agent, boot.lower_opts), ("/dev/hvc2", "dax=always"));
        assert_eq!(
            parse("other=\"rvisor.agent=/dev/wrong\"").unwrap().agent,
            "/dev/hvc1"
        );
    }

    #[test]
    fn cmdline_keeps_quotes_embedded_in_a_value() {
        for value in [r#"/dev/a"b""#, r#"/dev/a"b c""#] {
            let cmdline = format!("rvisor.agent={value} quiet");
            assert_eq!(parse(&cmdline).unwrap().agent, value);
        }
        assert_eq!(parse(r#""rvisor.agent="ab"""#).unwrap().agent, "ab\"");
    }

    #[test]
    fn cmdline_whole_quoted_key_needs_a_device() {
        assert_eq!(
            parse(r#""rvisor.agent""#).unwrap_err(),
            "rvisor.agent needs a device"
        );
    }

    #[test]
    fn cmdline_equals_at_the_start_is_part_of_the_key() {
        assert_eq!(
            words("=a=b\x0b=x").collect::<Vec<_>>(),
            [("=a", "b"), ("=x", "")]
        );
    }

    #[test]
    fn cmdline_unclosed_quote_excludes_the_record_newline() {
        assert_eq!(
            parse("rvisor.agent=\"/dev/a b \n").unwrap().agent,
            "/dev/a b "
        );
    }

    #[test]
    fn cmdline_rejects_partial_disks_and_empty_devices() {
        for words in [
            "rvisor.lower=/dev/a",
            "rvisor.upper=/dev/b",
            "rvisor.lower= rvisor.upper=/dev/b",
            "rvisor.upper= rvisor.lower=/dev/a",
            "rvisor.agent=",
        ] {
            assert!(parse(words).is_err(), "{words}");
        }
    }

    #[test]
    fn mountpoint_requires_an_existing_directory() {
        let tmp = TempDir::new("mountpoint");
        let path = tmp.0.join("upper");
        let path = path.to_str().unwrap();
        assert_eq!(
            require_directory(path),
            Err(format!("mountpoint: {path}: {}", Errno::NOENT))
        );
        fs::write(path, "").unwrap();
        let expected = Err(format!("mountpoint: {path}: expected a directory"));
        assert_eq!(require_directory(path), expected);
        fs::remove_file(path).unwrap();
        std::os::unix::fs::symlink(&tmp.0, path).unwrap();
        assert_eq!(require_directory(path), expected);
        fs::remove_file(path).unwrap();
        fs::create_dir(path).unwrap();
        assert_eq!(require_directory(path), Ok(()));
    }

    #[test]
    fn console_skips_a_file_and_a_fifo_without_a_reader() {
        let tmp = TempDir::new("console");
        let path = tmp.0.join("console");
        fs::write(&path, "").unwrap();
        assert!(open_console(&path).is_none());
        assert!(open_console(Path::new("/dev/null")).is_none());
        fs::remove_file(&path).unwrap();
        rustix::fs::mkfifoat(rustix::fs::CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            let writer = scope.spawn(|| tx.send(open_console(&path).is_none()).unwrap());
            let result = rx.recv_timeout(Duration::from_secs(2));
            // Release a blocking open before joining the thread on a regression.
            let _reader = open(&path, OFlags::RDONLY | OFlags::NONBLOCK, Mode::empty()).unwrap();
            writer.join().unwrap();
            assert_eq!(result, Ok(true));
        });
    }
}
