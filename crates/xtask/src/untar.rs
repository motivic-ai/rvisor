//! Unpacks a root filesystem tar as an unprivileged user.
//!
//! Reads ustar and pax archives. Every path it writes goes through directories it created itself, so
//! no member can land outside the destination. Ownership, setuid and setgid bits, extended attributes
//! and device nodes cannot be reproduced without root: they are left out and listed in the result.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const BLOCK: u64 = 512;

#[derive(Default)]
struct Pax {
    path: Option<String>,
    linkpath: Option<String>,
    xattrs: Vec<String>,
}

/// Unpacks `tar` into the new directory `dest` and returns one line per thing it left out.
pub fn unpack(mut tar: impl Read, dest: &Path) -> Result<Vec<String>, String> {
    fs::create_dir(dest).map_err(|e| format!("failed to create {}: {e}", dest.display()))?;
    let mut dirs = HashSet::from([PathBuf::new()]);
    let mut dir_meta = Vec::new();
    let mut dropped = Vec::new();
    let mut pax = Pax::default();
    let mut header = [0u8; BLOCK as usize];
    loop {
        tar.read_exact(&mut header)
            .map_err(|e| format!("truncated tar: {e}"))?;
        if header.iter().all(|&b| b == 0) {
            io::copy(&mut tar, &mut io::sink()).map_err(|e| format!("failed to read tar: {e}"))?;
            break;
        }
        let size = octal(&header[124..136])?;
        let kind = header[156];
        if kind == b'x' || kind == b'g' {
            let mut body = Vec::new();
            copy_exact(&mut tar, &mut body, size)?;
            skip(&mut tar, padding(size))?;
            if kind == b'x' {
                read_pax(&body, &mut pax)?;
            }
            continue;
        }
        let pax = std::mem::take(&mut pax);
        let name = match pax.path {
            Some(path) => path,
            None => header_name(&header)?,
        };
        let rel = safe_rel(&name)?;
        let path = dest.join(&rel);
        let fail = |e: io::Error| format!("failed to unpack {name}: {e}");
        let mode = (octal(&header[100..108])? & 0o7777) as u32;
        let (uid, gid) = (octal(&header[108..116])?, octal(&header[116..124])?);
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(octal(&header[136..148])?);

        let kept = match kind {
            b'0' | 0 => {
                ensure_parent(dest, &mut dirs, &rel)?;
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(fail)?;
                copy_exact(&mut tar, &mut file, size)?;
                skip(&mut tar, padding(size))?;
                file.set_permissions(Permissions::from_mode(mode & 0o777))
                    .and_then(|()| file.set_modified(mtime))
                    .map_err(fail)?;
                mode & 0o777
            }
            b'5' => {
                ensure_dir(dest, &mut dirs, &rel)?;
                let kept = mode & 0o1777 | 0o700;
                dir_meta.push((path, kept, mtime));
                kept
            }
            b'2' => {
                ensure_parent(dest, &mut dirs, &rel)?;
                let target = match pax.linkpath {
                    Some(target) => target,
                    None => text(&header[157..257])?,
                };
                symlink(target, &path).map_err(fail)?;
                mode
            }
            b'1' => {
                ensure_parent(dest, &mut dirs, &rel)?;
                let target = safe_rel(&match pax.linkpath {
                    Some(target) => target,
                    None => text(&header[157..257])?,
                })?;
                let inside = target.parent().is_some_and(|p| dirs.contains(p));
                let target = dest.join(target);
                if !inside || !fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) {
                    return Err(format!(
                        "refusing hard link {name}: target is not a file unpacked before it"
                    ));
                }
                fs::hard_link(target, &path).map_err(fail)?;
                continue;
            }
            b'3' | b'4' | b'6' => {
                skip(&mut tar, size + padding(size))?;
                dropped.push(format!("node type {} {name}", char::from(kind)));
                continue;
            }
            other => {
                return Err(format!(
                    "unsupported tar entry type {:?} for {name}",
                    char::from(other)
                ));
            }
        };
        if uid != 0 || gid != 0 {
            dropped.push(format!("owner {uid}:{gid} {name}"));
        }
        if kept != mode {
            dropped.push(format!("mode {mode:04o} unpacked as {kept:04o} {name}"));
        }
        for key in pax.xattrs {
            dropped.push(format!("xattr {key} {name}"));
        }
    }
    for (path, mode, mtime) in dir_meta {
        fs::set_permissions(&path, Permissions::from_mode(mode))
            .and_then(|()| File::open(&path)?.set_modified(mtime))
            .map_err(|e| format!("failed to finish {}: {e}", path.display()))?;
    }
    Ok(dropped)
}

fn ensure_parent(dest: &Path, dirs: &mut HashSet<PathBuf>, rel: &Path) -> Result<(), String> {
    match rel.parent() {
        Some(parent) => ensure_dir(dest, dirs, parent),
        None => Err("tar member names the destination itself".into()),
    }
}

/// `create_dir` fails on anything already there, so a member cannot be written through a symlink.
fn ensure_dir(dest: &Path, dirs: &mut HashSet<PathBuf>, rel: &Path) -> Result<(), String> {
    if dirs.contains(rel) {
        return Ok(());
    }
    ensure_parent(dest, dirs, rel)?;
    fs::create_dir(dest.join(rel))
        .map_err(|e| format!("refusing to unpack through {}: {e}", rel.display()))?;
    dirs.insert(rel.to_path_buf());
    Ok(())
}

fn safe_rel(name: &str) -> Result<PathBuf, String> {
    if name.starts_with('/') {
        return Err(format!("refusing absolute tar path {name}"));
    }
    let mut rel = PathBuf::new();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(format!("refusing tar path with `..`: {name}")),
            part => rel.push(part),
        }
    }
    Ok(rel)
}

fn header_name(header: &[u8]) -> Result<String, String> {
    let name = text(&header[..100])?;
    let prefix = text(&header[345..500])?;
    if &header[257..263] == b"ustar\0" && !prefix.is_empty() {
        return Ok(format!("{prefix}/{name}"));
    }
    Ok(name)
}

fn text(field: &[u8]) -> Result<String, String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8(field[..end].to_vec()).map_err(|_| "tar path is not UTF-8".to_owned())
}

fn octal(field: &[u8]) -> Result<u64, String> {
    let digits = text(field)?;
    let digits = digits.trim();
    if digits.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(digits, 8).map_err(|_| format!("bad tar number {digits:?}"))
}

fn read_pax(mut body: &[u8], pax: &mut Pax) -> Result<(), String> {
    while !body.is_empty() {
        let record = body
            .iter()
            .position(|&b| b == b' ')
            .and_then(|sp| {
                let len: usize = std::str::from_utf8(&body[..sp]).ok()?.parse().ok()?;
                Some((body.get(sp + 1..len.checked_sub(1)?)?, len))
            })
            .ok_or("bad pax record")?;
        let (record, len) = record;
        let eq = record
            .iter()
            .position(|&b| b == b'=')
            .ok_or("bad pax record")?;
        let (key, value) = (text(&record[..eq])?, &record[eq + 1..]);
        match key.as_str() {
            "path" => pax.path = Some(text(value)?),
            "linkpath" => pax.linkpath = Some(text(value)?),
            "size" => return Err("pax size records are not supported".into()),
            key if key.starts_with("GNU.sparse") => {
                return Err("sparse tar members are not supported".into());
            }
            key if key.contains("xattr.") => pax.xattrs.push(key.to_owned()),
            _ => {}
        }
        body = body.get(len..).ok_or("bad pax record")?;
    }
    Ok(())
}

fn padding(size: u64) -> u64 {
    (BLOCK - size % BLOCK) % BLOCK
}

fn skip(tar: &mut impl Read, len: u64) -> Result<(), String> {
    copy_exact(tar, &mut io::sink(), len)
}

fn copy_exact(tar: &mut impl Read, out: &mut impl io::Write, len: u64) -> Result<(), String> {
    match io::copy(&mut tar.take(len), out) {
        Ok(n) if n == len => Ok(()),
        Ok(_) => Err("truncated tar".into()),
        Err(e) => Err(format!("failed to read tar: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("xtask-untar-{}-{n}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn entry(name: &str, kind: u8, link: &str, mode: u32, uid: u32, body: &[u8]) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(format!("{mode:07o}").as_bytes());
        h[108..115].copy_from_slice(format!("{uid:07o}").as_bytes());
        h[116..123].copy_from_slice(b"0000000");
        h[124..135].copy_from_slice(format!("{:011o}", body.len()).as_bytes());
        h[136..147].copy_from_slice(format!("{:011o}", 1_700_000_000).as_bytes());
        h[156] = kind;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h.extend_from_slice(body);
        h.resize(h.len() + padding(body.len() as u64) as usize, 0);
        h
    }

    fn archive(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut tar = entries.concat();
        tar.resize(tar.len() + 1024, 0);
        tar
    }

    #[test]
    fn unpacks_a_tree_and_lists_what_it_left_out() {
        let tmp = TempDir::new();
        let root = tmp.0.join("root");
        let pax =
            b"30 mtime=1700000000.123456789\n21 path=usr/bin/long\n29 SCHILY.xattr.user.k=value\n";
        let tar = archive(&[
            entry("usr/", b'5', "", 0o755, 0, b""),
            entry("usr/bin/su", b'0', "", 0o4755, 0, b"su"),
            entry("bin", b'2', "usr/bin", 0o777, 0, b""),
            entry("usr/bin/su2", b'1', "usr/bin/su", 0o755, 0, b""),
            entry("etc/alternatives/awk", b'2', "/usr/bin/mawk", 0o777, 0, b""),
            entry("var/mail/", b'5', "", 0o2775, 8, b""),
            entry("tmp/", b'5', "", 0o1777, 0, b""),
            entry("dev/null", b'3', "", 0o666, 0, b""),
            entry("PaxHeaders/x", b'x', "", 0o644, 0, pax),
            entry("short", b'0', "", 0o600, 0, &[7u8; 600]),
        ]);

        let dropped = unpack(&tar[..], &root).unwrap();

        assert_eq!(fs::read(root.join("usr/bin/su")).unwrap(), b"su");
        assert_eq!(fs::read(root.join("bin/su2")).unwrap(), b"su");
        assert_eq!(fs::read(root.join("usr/bin/long")).unwrap(), [7u8; 600]);
        assert_eq!(
            fs::read_link(root.join("etc/alternatives/awk")).unwrap(),
            Path::new("/usr/bin/mawk")
        );
        let mode = |p: &str| fs::symlink_metadata(root.join(p)).unwrap().mode() & 0o7777;
        assert_eq!(mode("usr/bin/su"), 0o755);
        assert_eq!(mode("usr/bin/long"), 0o600);
        assert_eq!(mode("var/mail"), 0o775);
        assert_eq!(mode("tmp"), 0o1777);
        assert_eq!(mode("usr"), 0o755);
        for p in ["usr/bin/su", "var/mail", "usr"] {
            assert_eq!(fs::metadata(root.join(p)).unwrap().mtime(), 1_700_000_000);
        }
        assert!(!root.join("dev/null").exists());
        assert_eq!(
            dropped,
            [
                "mode 4755 unpacked as 0755 usr/bin/su",
                "owner 8:0 var/mail/",
                "mode 2775 unpacked as 0775 var/mail/",
                "node type 3 dev/null",
                "xattr SCHILY.xattr.user.k usr/bin/long",
            ]
        );
    }

    #[test]
    fn refuses_members_that_would_land_outside_the_destination() {
        let outside = TempDir::new();
        let target = outside.0.to_str().unwrap();
        fs::write(outside.0.join("secret"), "s").unwrap();
        let mut prefixed = entry("escape", b'0', "", 0o644, 0, b"x");
        prefixed[345..347].copy_from_slice(b"..");
        let cases: [&[Vec<u8>]; 10] = [
            &[
                entry("PaxHeaders/x", b'x', "", 0o644, 0, b"18 path=../escape\n"),
                entry("escape", b'0', "", 0o644, 0, b"x"),
            ],
            &[prefixed],
            &[
                entry("file", b'0', "", 0o644, 0, b"x"),
                entry("PaxHeaders/x", b'x', "", 0o644, 0, b"20 linkpath=../file\n"),
                entry("link", b'1', "file", 0o644, 0, b""),
            ],
            &[entry("../escape", b'0', "", 0o644, 0, b"x")],
            &[entry("a/../../escape", b'0', "", 0o644, 0, b"x")],
            &[entry("/escape", b'0', "", 0o644, 0, b"x")],
            &[
                entry("evil", b'2', target, 0o777, 0, b""),
                entry("evil/escape", b'0', "", 0o644, 0, b"x"),
            ],
            &[
                entry("evil", b'2', "..", 0o777, 0, b""),
                entry("evil/escape/", b'5', "", 0o755, 0, b""),
            ],
            &[
                entry("evil", b'2', target, 0o777, 0, b""),
                entry("link", b'1', "evil/secret", 0o644, 0, b""),
            ],
            &[
                entry("evil", b'2', target, 0o777, 0, b""),
                entry("evil", b'0', "", 0o644, 0, b"x"),
            ],
        ];
        for (i, entries) in cases.iter().enumerate() {
            let tmp = TempDir::new();
            let err = unpack(&archive(entries)[..], &tmp.0.join("root")).unwrap_err();
            assert!(
                err.contains("refusing") || err.contains("exists"),
                "{i}: {err}"
            );
            assert!(!tmp.0.join("escape").exists(), "case {i}");
        }
        let left: Vec<_> = fs::read_dir(&outside.0).unwrap().collect();
        assert_eq!(left.len(), 1);
        assert_eq!(fs::read(outside.0.join("secret")).unwrap(), b"s");
    }

    #[test]
    fn refuses_truncated_and_unsupported_archives() {
        let tmp = TempDir::new();
        let whole = archive(&[entry("file", b'0', "", 0o644, 0, &[1u8; 700])]);
        let err = unpack(&whole[..900], &tmp.0.join("a")).unwrap_err();
        assert!(err.contains("truncated"), "{err}");
        let err = unpack(&whole[..512 + 1024], &tmp.0.join("b")).unwrap_err();
        assert!(err.contains("truncated"), "{err}");
        let long = archive(&[entry("././@LongLink", b'L', "", 0o644, 0, b"name")]);
        let err = unpack(&long[..], &tmp.0.join("c")).unwrap_err();
        assert!(err.contains("unsupported"), "{err}");
    }
}
