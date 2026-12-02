//! Uncompressed SVR4 newc archives for the Linux initramfs loader.

use std::io::Write;

pub(super) enum Entry<'a> {
    Directory,
    File { mode: u32, data: &'a [u8] },
    CharDevice { major: u32, minor: u32 },
}

pub(super) fn archive(entries: &[(&str, Entry<'_>)]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for (i, (name, entry)) in entries.iter().enumerate() {
        let ino = u32::try_from(i + 1).map_err(|_| "too many cpio entries")?;
        let (mode, links, major, minor, data): (_, _, _, _, &[u8]) = match entry {
            Entry::Directory => (0o040755, 2, 0, 0, &[]),
            Entry::File { mode, data } => (0o100000 | mode, 1, 0, 0, data),
            Entry::CharDevice { major, minor } => (0o020600, 1, *major, *minor, &[]),
        };
        let size = u32::try_from(data.len()).map_err(|_| "cpio file too large")?;
        let namesize = u32::try_from(name.len() + 1).map_err(|_| "cpio name too long")?;
        record(
            &mut out,
            name,
            data,
            [
                ino, mode, 0, 0, links, 0, size, 0, 0, major, minor, namesize, 0,
            ],
        );
    }
    record(
        &mut out,
        "TRAILER!!!",
        &[],
        [0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 11, 0],
    );
    out.resize(out.len().next_multiple_of(512), 0);
    Ok(out)
}

fn record(out: &mut Vec<u8>, name: &str, data: &[u8], fields: [u32; 13]) {
    out.extend_from_slice(b"070701");
    for field in fields {
        write!(out, "{field:08x}").unwrap();
    }
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{ErrorKind, Read};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    fn sample() -> Vec<u8> {
        archive(&[
            ("dev", Entry::Directory),
            ("dev/console", Entry::CharDevice { major: 5, minor: 1 }),
            (
                "init",
                Entry::File {
                    mode: 0o751,
                    data: b"abcde",
                },
            ),
        ])
        .unwrap()
    }

    #[test]
    fn headers_names_payload_and_padding() {
        let bytes = sample();
        let mut offset = 0;
        for (name, fields, data) in [
            (
                "dev",
                [1, 0o040755, 0, 0, 2, 0, 0, 0, 0, 0, 0, 4, 0],
                &[][..],
            ),
            (
                "dev/console",
                [2, 0o020600, 0, 0, 1, 0, 0, 0, 0, 5, 1, 12, 0],
                &[][..],
            ),
            (
                "init",
                [3, 0o100751, 0, 0, 1, 0, 5, 0, 0, 0, 0, 5, 0],
                &b"abcde"[..],
            ),
            (
                "TRAILER!!!",
                [0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 11, 0],
                &[][..],
            ),
        ] {
            assert_eq!(&bytes[offset..offset + 6], b"070701");
            offset += 6;
            let header: Vec<_> = bytes[offset..offset + 104]
                .as_chunks::<8>()
                .0
                .iter()
                .map(|hex| u32::from_str_radix(std::str::from_utf8(hex).unwrap(), 16).unwrap())
                .collect();
            assert_eq!(header, fields, "{name}");
            offset += 104;
            let end = offset + header[11] as usize;
            assert_eq!(&bytes[offset..end - 1], name.as_bytes());
            assert_eq!(bytes[end - 1], 0);
            offset = end.next_multiple_of(4);
            assert!(bytes[end..offset].iter().all(|&b| b == 0));
            let end = offset + header[6] as usize;
            assert_eq!(&bytes[offset..end], data);
            offset = end.next_multiple_of(4);
            assert!(bytes[end..offset].iter().all(|&b| b == 0));
        }
        assert_eq!(bytes.len(), offset.next_multiple_of(512));
        assert!(bytes[offset..].iter().all(|&b| b == 0));
    }

    #[test]
    fn cpio_lists_the_archive() {
        struct Guard(Child);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = match Command::new("cpio")
            .arg("-t")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
        {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!("skipping cpio -t: cpio is not installed");
                return;
            }
            other => Guard(other.unwrap()),
        };
        child.0.stdin.take().unwrap().write_all(&sample()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(Instant::now() < deadline, "cpio -t timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut names = String::new();
        child
            .0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut names)
            .unwrap();
        assert_eq!(names, "dev\ndev/console\ninit\n");
    }
}
